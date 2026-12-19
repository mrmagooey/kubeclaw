//! Peer identity (HA R11 task 8, HA-D24 decision 3): every forward names the instance it means in `x-kubeclaw-forward-to`; a receiver
//! that is another instance answers 421 `not_owner` (reason `wrong_instance`) before authentication, permits, audit or the body.
//! Replicas, peers and the upstream are real servers on loopback over one database.
mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::http::HeaderMap;
use axum::routing::any;
use axum::Router;
use common::approvals_world::{seed_password, PASSWORD};
use common::forward_world::{messages_body, metric_value, new_turn_id, post_json, World};
use kubeclaw_coordinator::forward::{
    Forwarder, Lookup, OwnerKey, OwnerSource, PeerAddr, PeerRequest, PgOwners, Port,
    FORWARD_HEADER, FORWARD_TO_HEADER, LIVE_APPROVALS_PATH, PEER_HEADER,
};
use kubeclaw_coordinator::turn::control::TurnControl;
use kubeclaw_store::PrincipalId;
use uuid::Uuid;

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const NOT_OWNER: &str = "kubeclaw_gateway_not_owner_total";

fn wrong_instance() -> f64 {
    metric_value(&format!("{NOT_OWNER}{{reason=\"wrong_instance\"}}"))
}

fn key(turn: &str) -> OwnerKey {
    OwnerKey {
        turn_id: turn.into(),
        agent_run: None,
    }
}

/// A stub peer that records the headers of every request it sees and answers 404 in the admin envelope (any listener may be asked).
fn recording(seen: Arc<Mutex<Vec<HeaderMap>>>) -> Router {
    Router::new().fallback(any(move |headers: HeaderMap| {
        let seen = seen.clone();
        async move {
            seen.lock().unwrap().push(headers);
            (
                axum::http::StatusCode::NOT_FOUND,
                axum::Json(serde_json::json!({"code": "not_found", "message": "no such turn"})),
            )
        }
    }))
}

/// The first answer is a scripted peer; every later one is the store's.
struct Scripted {
    first: Mutex<Option<PeerAddr>>,
    calls: AtomicUsize,
    store: PgOwners,
}

#[async_trait]
impl OwnerSource for Scripted {
    async fn lookup(&self, key: &OwnerKey) -> anyhow::Result<Lookup> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(peer) = self.first.lock().unwrap().take() {
            return Ok(Lookup::Peer(peer));
        }
        self.store.lookup(key).await
    }
    async fn is_alive(&self, instance: Uuid) -> anyhow::Result<bool> {
        self.store.is_alive(instance).await
    }
}

#[tokio::test]
async fn a_call_addressed_to_another_instance_answers_421_before_authentication() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let b = w.replica().await;
    let turn = new_turn_id();
    let _guard = w.own_turn(&b, &turn).await;
    let token = w.mint_turn_token(&turn, None);
    let other = Uuid::new_v4().to_string();
    let before = wrong_instance();
    let (audit, usage) = (w.audit_rows().await, w.usage_rows().await);
    // A garbage token would be 400 or 401: the 421 comes first. A good token for a turn B owns is refused the same way.
    for token in ["garbage", token.as_str()] {
        let r = post_json(
            b.addr,
            "/v1/messages",
            token,
            &[(FORWARD_TO_HEADER, other.as_str())],
            &messages_body(),
        )
        .await;
        assert_eq!(r.status, 421, "{}", r.text);
        assert_eq!(r.code(), "not_owner");
    }
    assert_eq!(wrong_instance() - before, 2.0);
    assert_eq!(w.audit_rows().await, audit, "no audit row");
    assert_eq!(w.usage_rows().await, usage);
    assert_eq!(w.upstream.calls(), 0, "the handler never ran");
    // Naming this very instance is served.
    let mine = b.id.to_string();
    let r = post_json(
        b.addr,
        "/v1/messages",
        &token,
        &[(FORWARD_TO_HEADER, mine.as_str())],
        &messages_body(),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(wrong_instance() - before, 2.0);
}

#[tokio::test]
async fn a_reassigned_address_is_refused_by_the_wrong_coordinator_and_the_forwarder_relooks_up_once(
) {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let c = w.replica().await;
    let owner = w.replica().await;
    let turn = new_turn_id();
    let _guard = w.own_turn(&owner, &turn).await;
    // The row of instance `x` still names the address that C now has.
    let x = Uuid::new_v4();
    let source = Arc::new(Scripted {
        first: Mutex::new(Some(PeerAddr {
            instance: x,
            ip: "127.0.0.1".into(),
            gateway_port: c.addr.port(),
            admin_port: c.addr.port(),
        })),
        calls: AtomicUsize::new(0),
        store: PgOwners(w.pool.clone()),
    });
    let a = w.replica_with(Some(source.clone()), None, true).await;
    let before = wrong_instance();
    let (audit, usage) = (w.audit_rows().await, w.usage_rows().await);
    let r = post_json(
        a.addr,
        "/v1/messages",
        &w.mint_turn_token(&turn, None),
        &[],
        &messages_body(),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(source.calls.load(Ordering::SeqCst), 2, "one re-lookup");
    assert_eq!(wrong_instance() - before, 1.0, "C refused once");
    assert_eq!(w.upstream.calls(), 1, "the owner served it, C did not");
    assert_eq!(w.usage_rows().await - usage, 1);
    assert_eq!(
        w.audit_rows().await - audit,
        1,
        "the owner's one row, none from C"
    );
}

#[tokio::test]
async fn an_admin_forward_to_a_reassigned_address_gets_421_and_relooks_up_once() {
    // HA R11 fix wave T8m4: the admin side of the reassigned-address case. The row of instance `x` names an address where coordinator C
    // now listens; C refuses the forward (it is not `x`), and the forwarder's one re-lookup finds the real owner.
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    seed_password(&w.pool, PrincipalId(w.user)).await;
    let admin_with = |me: Uuid| {
        let fwd = Forwarder::new(
            Arc::new(PgOwners(w.pool.clone())),
            me,
            std::time::Duration::from_secs(2),
        );
        common::spawn_admin_server_tuned(
            w.pool.clone(),
            Arc::new(TurnControl::default()),
            move |s| s.with_forwarder(Some(fwd)),
        )
    };
    let c = admin_with(Uuid::new_v4()).await;
    let a = admin_with(Uuid::new_v4()).await;
    let token = common::http_login(a, "u", PASSWORD).await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let owner = w.stub_peer(recording(seen.clone())).await;
    let turn = new_turn_id();
    // `x`'s address reaches C through a relay that, once C has answered, moves the turn to its real owner (the re-lookup's answer).
    let relayed = Arc::new(Mutex::new(Vec::new()));
    let (pool, relay_turn, log) = (w.pool.clone(), turn.clone(), relayed.clone());
    let relay = Router::new().fallback(any(move |uri: axum::http::Uri, headers: HeaderMap| {
        let (pool, turn, log) = (pool.clone(), relay_turn.clone(), log.clone());
        async move {
            let r = reqwest::Client::new()
                .get(format!("http://{c}{uri}"))
                .headers(headers)
                .send()
                .await
                .unwrap();
            let status = r.status();
            let body = r.bytes().await.unwrap();
            log.lock().unwrap().push(status.as_u16());
            sqlx::query("UPDATE turn SET owner_instance = $2 WHERE id = $1::uuid")
                .bind(&turn)
                .bind(owner)
                .execute(&pool)
                .await
                .unwrap();
            (status, body)
        }
    }));
    let x = w.stub_peer(relay).await;
    w.turn_row(x, &turn).await;
    let r = reqwest::Client::new()
        .get(format!("http://{a}/v1/activity/turns/{turn}"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404, "the real owner's own answer");
    assert_eq!(*relayed.lock().unwrap(), vec![421], "C refused once");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "one retry, to the re-looked-up owner");
    assert_eq!(seen[0].get(FORWARD_TO_HEADER).unwrap(), &owner.to_string());
}

#[tokio::test]
async fn a_caller_set_forward_to_header_only_yields_a_421() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let b = w.replica().await;
    let turn = new_turn_id();
    let _guard = w.own_turn(&b, &turn).await;
    let token = w.mint_turn_token(&turn, None);
    let before = wrong_instance();
    for value in [Uuid::new_v4().to_string(), "not-a-uuid".to_owned()] {
        let r = post_json(
            b.addr,
            "/v1/messages",
            &token,
            &[(FORWARD_TO_HEADER, value.as_str())],
            &messages_body(),
        )
        .await;
        assert_eq!(r.status, 421, "{value}: {}", r.text);
    }
    assert_eq!(wrong_instance() - before, 2.0);
    assert_eq!(w.upstream.calls(), 0);
    // Through a forwarder a caller's value is replaced by the instance it really sends to.
    let seen = Arc::new(Mutex::new(Vec::new()));
    let peer = w.stub_peer(recording(seen.clone())).await;
    let turn2 = new_turn_id();
    w.turn_row(peer, &turn2).await;
    let Lookup::Peer(target) = PgOwners(w.pool.clone()).lookup(&key(&turn2)).await.unwrap() else {
        panic!("the stub peer owns the turn");
    };
    let fwd = Forwarder::new(
        Arc::new(PgOwners(w.pool.clone())),
        Uuid::new_v4(),
        std::time::Duration::from_secs(2),
    );
    let mut headers = HeaderMap::new();
    headers.insert(FORWARD_TO_HEADER, "caller-value".parse().unwrap());
    let req = PeerRequest {
        method: axum::http::Method::POST,
        path_and_query: "/v1/messages".into(),
        headers,
        body: bytes::Bytes::new(),
    };
    fwd.send(&target, Port::Gateway, req).await.unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].get_all(FORWARD_TO_HEADER).iter().count(), 1);
    assert_eq!(seen[0].get(FORWARD_TO_HEADER).unwrap(), &peer.to_string());
}

#[tokio::test]
async fn the_admin_forward_and_the_live_peer_fetch_carry_the_header() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    seed_password(&w.pool, PrincipalId(w.user)).await;
    let a_id = Uuid::new_v4();
    let fwd = Forwarder::new(
        Arc::new(PgOwners(w.pool.clone())),
        a_id,
        std::time::Duration::from_secs(2),
    );
    let admin = common::spawn_admin_server_tuned(
        w.pool.clone(),
        Arc::new(TurnControl::default()),
        move |s| s.with_forwarder(Some(fwd)),
    )
    .await;
    let token = common::http_login(admin, "u", PASSWORD).await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let peer = w.stub_peer(recording(seen.clone())).await;
    let turn = new_turn_id();
    w.turn_row(peer, &turn).await;
    // The admin activity forward.
    let r = reqwest::Client::new()
        .get(format!("http://{admin}/v1/activity/turns/{turn}"))
        .bearer_auth(&token)
        .header(FORWARD_TO_HEADER, "caller-value")
        .send()
        .await
        .unwrap();
    // The caller's own header is a 421 on the admin listener (it is not this instance) ...
    assert_eq!(r.status(), 421);
    assert!(seen.lock().unwrap().is_empty());
    let r = reqwest::Client::new()
        .get(format!("http://{admin}/v1/activity/turns/{turn}"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404, "the peer's own answer");
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].get(FORWARD_TO_HEADER).unwrap(), &peer.to_string());
        assert_eq!(seen[0].get(FORWARD_HEADER).unwrap(), &a_id.to_string());
    }
    // The live-approval fetch: a peer call is sent through the same `send`.
    seen.lock().unwrap().clear();
    let fwd = Forwarder::new(
        Arc::new(PgOwners(w.pool.clone())),
        a_id,
        std::time::Duration::from_secs(2),
    );
    let Lookup::Peer(target) = PgOwners(w.pool.clone()).lookup(&key(&turn)).await.unwrap() else {
        panic!("the stub peer owns the turn");
    };
    let mut headers = HeaderMap::new();
    headers.insert(PEER_HEADER, "t".parse().unwrap());
    let req = PeerRequest {
        method: axum::http::Method::POST,
        path_and_query: LIVE_APPROVALS_PATH.to_owned(),
        headers,
        body: bytes::Bytes::from_static(b"{}"),
    };
    let _ = fwd.send(&target, Port::Gateway, req).await.unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0].get(FORWARD_TO_HEADER).unwrap(), &peer.to_string());
}

#[tokio::test]
async fn the_live_peer_route_answers_421_before_reading_the_body() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let b = w.replica().await;
    let before = wrong_instance();
    let token = w.ring.mint_peer(Uuid::new_v4()).unwrap();
    let r = reqwest::Client::new()
        .post(format!("http://{}{LIVE_APPROVALS_PATH}", b.addr))
        .header(PEER_HEADER, &token)
        .header(FORWARD_TO_HEADER, Uuid::new_v4().to_string())
        .header("content-type", "application/json")
        .body(vec![b'x'; 1 << 20])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 421);
    assert_eq!(wrong_instance() - before, 1.0);
    // Naming this instance goes on to the route's own checks.
    let r = reqwest::Client::new()
        .post(format!("http://{}{LIVE_APPROVALS_PATH}", b.addr))
        .header(PEER_HEADER, &token)
        .header(FORWARD_TO_HEADER, b.id.to_string())
        .header("content-type", "application/json")
        .body(serde_json::json!({"ids": []}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
}

#[tokio::test]
async fn single_mode_ignores_a_forward_to_header() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let single = w.replica_with(None, None, false).await;
    let turn = new_turn_id();
    let token = w.mint_turn_token(&turn, None);
    let before = wrong_instance();
    let r = post_json(
        single.addr,
        "/v1/messages",
        &token,
        &[(FORWARD_TO_HEADER, Uuid::new_v4().to_string().as_str())],
        &messages_body(),
    )
    .await;
    assert_ne!(r.status, 421, "{}", r.text);
    assert_eq!(wrong_instance() - before, 0.0);
    // The admin listener without a forwarder ignores it too.
    seed_password(&w.pool, PrincipalId(w.user)).await;
    let admin =
        common::spawn_admin_server_tuned(w.pool.clone(), Arc::new(TurnControl::default()), |s| s)
            .await;
    let session = common::http_login(admin, "u", PASSWORD).await;
    let r = reqwest::Client::new()
        .get(format!("http://{admin}/v1/activity/turns/{turn}"))
        .bearer_auth(&session)
        .header(FORWARD_TO_HEADER, Uuid::new_v4().to_string())
        .send()
        .await
        .unwrap();
    assert_ne!(r.status(), 421);
}

#[tokio::test]
async fn a_queued_turn_promoted_to_running_is_never_cached_as_ended() {
    use kubeclaw_coordinator::forward::Owner;
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let b = w.replica().await;
    let admitter = w.replica().await;
    let turn = new_turn_id();
    // Queued under an admitter that has since stopped: not ended, no live owner. Not cached.
    sqlx::query(
        "INSERT INTO turn (id, kind, channel_instance_id, conversation_ref, principal_id, state, owner_instance, lease_until) \
         VALUES ($1::uuid, 'inbound', 'chan', $3, $2, 'queued', $4, now() + interval '1 minute')",
    )
    .bind(&turn)
    .bind(w.user)
    .bind(format!("room-{turn}"))
    .bind(admitter.id)
    .execute(&w.pool)
    .await
    .unwrap();
    kubeclaw_store::coordinator_instance::mark_stopped(&w.pool, admitter.id)
        .await
        .unwrap();
    let store = PgOwners(w.pool.clone());
    assert_eq!(
        store.lookup(&key(&turn)).await.unwrap(),
        Lookup::NoLiveOwner
    );
    let f = Forwarder::new(
        Arc::new(PgOwners(w.pool.clone())),
        Uuid::new_v4(),
        std::time::Duration::from_secs(2),
    );
    assert_eq!(f.resolve(&key(&turn), false).await.unwrap(), Owner::Gone);
    // Promoted to running under B: the very next, cached-allowed resolve finds B.
    sqlx::query("UPDATE turn SET state = 'running', owner_instance = $2, lease_until = now() + interval '1 minute' WHERE id = $1::uuid")
        .bind(&turn)
        .bind(b.id)
        .execute(&w.pool)
        .await
        .unwrap();
    match f.resolve(&key(&turn), false).await.unwrap() {
        Owner::Peer(p) => assert_eq!(p.instance, b.id),
        other => panic!("{other:?}"),
    }
    // Ended is terminal and told apart from "no live owner".
    sqlx::query("UPDATE turn SET state = 'ended', ended_at = now(), end_reason = 'completed' WHERE id = $1::uuid")
        .bind(&turn)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(store.lookup(&key(&turn)).await.unwrap(), Lookup::Ended);
}
