//! The gateway forward step (HA R10 task 3): turn-mode calls are served by the replica that owns the turn, owner admission answers 421,
//! and a bad token causes no lookup and no connect. Replicas, peers and the upstream are real servers on loopback over one database.
mod common;
#[path = "common/server_world.rs"]
mod server_world;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{any, get};
use axum::Router;
use common::forward_world::{messages_body, metric_value, new_turn_id, post_json, send, World};
use futures::StreamExt;
use kubeclaw_coordinator::forward::{
    Lookup, OwnerKey, OwnerSource, PeerAddr, PgOwners, FORWARD_HEADER,
};
use kubeclaw_coordinator::turn::lease::LeaseClock;
use kubeclaw_coordinator::turn::live::{LiveTurns, StopReason};
use uuid::Uuid;

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const FORWARDED: &str = "kubeclaw_gateway_forwarded_total";
const NOT_OWNER: &str = "kubeclaw_gateway_not_owner_total";

fn forwarded(result: &str) -> f64 {
    metric_value(&format!("{FORWARDED}{{result=\"{result}\"}}"))
}

fn not_owner_count(reason: &str) -> f64 {
    metric_value(&format!("{NOT_OWNER}{{reason=\"{reason}\"}}"))
}

fn requests(outcome: &str) -> f64 {
    metric_value(&format!(
        "kubeclaw_gateway_requests_total{{route=\"messages\",outcome=\"{outcome}\"}}"
    ))
}

fn in_flight(pool: &str) -> f64 {
    metric_value(&format!("kubeclaw_gateway_in_flight{{pool=\"{pool}\"}}"))
}

async fn wait_in_flight(pool: &str, n: f64) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while in_flight(pool) != n {
        assert!(
            tokio::time::Instant::now() < deadline,
            "in_flight{{pool={pool}}} is {} and never reached {n}",
            in_flight(pool)
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn key(turn: &str) -> OwnerKey {
    OwnerKey {
        turn_id: turn.into(),
        agent_run: None,
    }
}

/// A request to `addr`'s `/v1/messages` with `token`.
async fn messages(
    addr: std::net::SocketAddr,
    token: &str,
    headers: &[(&str, &str)],
) -> common::forward_world::Reply {
    post_json(addr, "/v1/messages", token, headers, &messages_body()).await
}

/// A peer answering every request with the status, recording what it saw.
#[derive(Clone, Default)]
struct Seen(Arc<Mutex<Vec<SeenRequest>>>);

/// Path, headers and body of one request.
type SeenRequest = (String, HeaderMap, Vec<u8>);

impl Seen {
    fn count(&self) -> usize {
        self.0.lock().unwrap().len()
    }
}

fn recording_peer(status: StatusCode, seen: Seen) -> Router {
    Router::new()
        .fallback(any(
            move |uri: axum::http::Uri, headers: HeaderMap, body: axum::body::Bytes| {
                let seen = seen.clone();
                async move {
                    seen.0
                        .lock()
                        .unwrap()
                        .push((uri.path().to_owned(), headers, body.to_vec()));
                    (status, "from the peer")
                }
            },
        ))
        .layer(axum::extract::DefaultBodyLimit::disable())
}

// ------------------------------------------------------------------------------------------------ token before lookup

#[tokio::test]
async fn a_bad_token_causes_no_lookup_and_no_connect() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let b = w.replica().await;
    let turn = new_turn_id();
    let (peer, accepted) = w.counting_peer().await;
    w.turn_row(peer, &turn).await;
    for token in ["garbage", ""] {
        let r = messages(b.addr, token, &[]).await;
        assert!(matches!(r.status, 400 | 401), "{} {}", r.status, r.text);
    }
    // A token signed by another key ring is a bad token too.
    let other = kubeclaw_broker::KeyRing::generate("k1");
    let forged = other
        .mint_delegation(
            &kubeclaw_broker::DelegationClaims {
                tree: None,
                cid: Some(kubeclaw_broker::DelegationClaims::test_turn_cid()),
                agent_run: None,
                guard_hops: None,
                sub: w.user.to_string(),
                via: "capability:rag".into(),
                mode: kubeclaw_broker::DelegationMode::Turn,
                turn_id: Some(turn.clone()),
                channel_instance: Some("chan".into()),
                conversation_ref: Some("conv".into()),
                depth: 1,
                epoch: None,
                task_id: None,
                scope: kubeclaw_broker::ScopeClaim::Unscoped,
            },
            Duration::from_secs(60),
        )
        .unwrap();
    assert_eq!(messages(b.addr, &forged, &[]).await.status, 401);
    assert_eq!(b.lookups.count(), 0, "no owner lookup");
    assert_eq!(accepted.load(Ordering::SeqCst), 0, "no connect");
    // Control: the same call with a valid token does look up and connect.
    let before = b.lookups.count();
    let _ = tokio::time::timeout(
        Duration::from_millis(500),
        messages(b.addr, &w.mint_turn_token(&turn, None), &[]),
    )
    .await;
    assert!(b.lookups.count() > before);
    assert_eq!(accepted.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_expired_wrong_mode_or_tampered_token_causes_no_lookup() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let b = w.replica().await;
    let (peer, accepted) = w.counting_peer().await;
    let turn = new_turn_id();
    w.turn_row(peer, &turn).await;
    let mut service = kubeclaw_broker::DelegationClaims {
        tree: None,
        cid: None,
        agent_run: None,
        guard_hops: None,
        sub: w.user.to_string(),
        via: "capability:rag".into(),
        mode: kubeclaw_broker::DelegationMode::Service,
        turn_id: None,
        channel_instance: None,
        conversation_ref: None,
        depth: 1,
        epoch: Some(0),
        task_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    };
    let r = messages(b.addr, &w.mint(&service), &[]).await;
    assert_ne!(r.status, 200);
    service.mode = kubeclaw_broker::DelegationMode::Task;
    service.task_id = Some(Uuid::new_v4().to_string());
    service.channel_instance = Some("chan".into());
    service.conversation_ref = Some("conv".into());
    service.epoch = Some(0);
    let r = messages(b.addr, &w.mint(&service), &[]).await;
    assert_ne!(r.status, 200);
    // An expired token: minted with a zero lifetime, then the clock moves past its second.
    let expired = w
        .ring
        .mint_delegation(
            &kubeclaw_broker::DelegationClaims {
                tree: None,
                cid: Some(kubeclaw_broker::DelegationClaims::test_turn_cid()),
                agent_run: None,
                guard_hops: None,
                sub: w.user.to_string(),
                via: "capability:rag".into(),
                mode: kubeclaw_broker::DelegationMode::Turn,
                turn_id: Some(turn.clone()),
                channel_instance: Some("chan".into()),
                conversation_ref: Some("conv".into()),
                depth: 1,
                epoch: None,
                task_id: None,
                scope: kubeclaw_broker::ScopeClaim::Unscoped,
            },
            Duration::ZERO,
        )
        .unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(messages(b.addr, &expired, &[]).await.status, 401);
    // A token whose signature was altered is no token.
    let mut tampered = w.mint_turn_token(&turn, None);
    tampered.push('x');
    assert_eq!(messages(b.addr, &tampered, &[]).await.status, 401);
    assert_eq!(b.lookups.count(), 0);
    assert_eq!(accepted.load(Ordering::SeqCst), 0);
}

// ------------------------------------------------------------------------------------------------ the receiving side

#[tokio::test]
async fn a_request_with_the_guard_header_is_never_forwarded() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let (a, b) = (w.replica().await, w.replica().await);
    let turn = new_turn_id();
    let _guard = w.own_turn(&a, &turn).await;
    let token = w.mint_turn_token(&turn, None);
    let before = not_owner_count("not_live");
    let r = messages(b.addr, &token, &[(FORWARD_HEADER, &a.id.to_string())]).await;
    assert_eq!(r.status, 421, "{}", r.text);
    assert_eq!(r.code(), "not_owner");
    assert_eq!(r.json()["type"], "error");
    assert_eq!(b.lookups.count(), 0, "the owner source is not queried");
    assert_eq!(w.upstream.calls(), 0, "A was not reached");
    assert_eq!(not_owner_count("not_live") - before, 1.0);
}

#[tokio::test]
async fn the_guard_header_set_by_a_caller_only_disables_forwarding() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let (a, b) = (w.replica().await, w.replica().await);
    let turn = new_turn_id();
    let _guard = w.own_turn(&a, &turn).await;
    let token = w.mint_turn_token(&turn, None);
    // Any value, even one that names nobody: B refuses and forwards nothing.
    let r = messages(b.addr, &token, &[(FORWARD_HEADER, "not-an-instance")]).await;
    assert_eq!((r.status, r.code().as_str()), (421, "not_owner"));
    assert_eq!(b.lookups.count(), 0);
    // The owner itself serves a guarded call for a turn it admits.
    let r = messages(a.addr, &token, &[(FORWARD_HEADER, "not-an-instance")]).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(w.upstream.calls(), 1);
}

#[tokio::test]
async fn a_fenced_turn_with_the_guard_header_answers_421_and_stops_the_turn() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    // A frozen process: its lease clock is stale and its self-stop timer does not fire; only a fence stops the turn.
    let clock = Arc::new(LeaseClock::new(Duration::ZERO));
    clock.disable_self_stop(true);
    let live = Arc::new(LiveTurns::with_lease_clock(clock));
    let a = w.replica_as(Uuid::new_v4(), live, None, None, true).await;
    let turn = new_turn_id();
    let mut guard = w.own_turn(&a, &turn).await;
    let token = w.mint_turn_token(&turn, None);
    let before = not_owner_count("fenced");
    let r = messages(
        a.addr,
        &token,
        &[(FORWARD_HEADER, &Uuid::new_v4().to_string())],
    )
    .await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (421, "not_owner"),
        "{}",
        r.text
    );
    assert_eq!(not_owner_count("fenced") - before, 1.0);
    let why = tokio::time::timeout(Duration::from_secs(10), guard.stopped())
        .await
        .expect("the turn was stopped");
    assert_eq!(why, StopReason::Fenced);
    assert_eq!(w.upstream.calls(), 0);
}

#[tokio::test]
async fn a_stale_lease_confirmation_answers_421() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let live = Arc::new(LiveTurns::with_lease_clock(Arc::new(LeaseClock::new(
        Duration::ZERO,
    ))));
    let a = w.replica_as(Uuid::new_v4(), live, None, None, true).await;
    let turn = new_turn_id();
    let _guard = w.own_turn(&a, &turn).await;
    let r = messages(
        a.addr,
        &w.mint_turn_token(&turn, None),
        &[(FORWARD_HEADER, &Uuid::new_v4().to_string())],
    )
    .await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (421, "not_owner"),
        "{}",
        r.text
    );
    assert_eq!(w.upstream.calls(), 0, "nothing reached the upstream");
}

#[tokio::test]
async fn a_421_leaves_no_audit_row_and_no_budget_use() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let (a, b) = (w.replica().await, w.replica().await);
    let turn = new_turn_id();
    let _guard = w.own_turn(&a, &turn).await;
    let token = w.mint_turn_token(&turn, None);
    let guard_header = [(FORWARD_HEADER, "x")];
    // NotLive on B; and a fenced turn on A.
    a.live.fence_turn(&turn);
    let (audit, usage) = (w.audit_rows().await, w.usage_rows().await);
    let calls = a.live.nested_calls(&turn);
    for addr in [b.addr, a.addr] {
        let r = messages(addr, &token, &guard_header).await;
        assert_eq!(r.status, 421, "{}", r.text);
    }
    assert_eq!(w.audit_rows().await, audit, "no audit row");
    assert_eq!(w.usage_rows().await, usage, "no usage row");
    assert_eq!(a.live.nested_calls(&turn), calls, "no budget charged");
    assert_eq!(w.upstream.calls(), 0);
}

// ------------------------------------------------------------------------------------------------ forwarding

#[tokio::test]
async fn a_gateway_call_for_a_turn_owned_by_a_sent_to_b_succeeds_and_counts_against_as_budget() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let (a, b) = (w.replica().await, w.replica().await);
    let turn = new_turn_id();
    let _guard = w.own_turn(&a, &turn).await;
    // A control call straight to A shows what one served call writes.
    let control = new_turn_id();
    let _cg = w.own_turn(&a, &control).await;
    let before = w.audit_rows().await;
    assert_eq!(
        messages(a.addr, &w.mint_turn_token(&control, None), &[])
            .await
            .status,
        200
    );
    let one_call_rows = w.audit_rows().await - before;
    assert!(one_call_rows >= 1);

    let (ok, audit) = (forwarded("ok"), w.audit_rows().await);
    let (hop, served) = (requests("forwarded"), requests("ok"));
    let calls = w.upstream.calls();
    let r = messages(b.addr, &w.mint_turn_token(&turn, None), &[]).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(
        a.live.nested_calls(&turn),
        Some(1),
        "counted against A's budget"
    );
    assert_eq!(b.live.nested_calls(&turn), None, "B has no live turn");
    assert_eq!(w.upstream.calls() - calls, 1);
    assert_eq!(
        w.audit_rows().await - audit,
        one_call_rows,
        "written once, by A"
    );
    assert_eq!(forwarded("ok") - ok, 1.0);
    // The forwarding replica counts the hop as `forwarded`; the owner counts the call under its own outcome (one `ok`, not two).
    assert_eq!(requests("forwarded") - hop, 1.0);
    assert_eq!(requests("ok") - served, 1.0);
}

#[tokio::test]
async fn a_finished_foreground_runs_token_does_not_end_its_running_parent_on_a_non_owner() {
    // HA R11 fix wave I1: a foreground run shares its parent's turn id, so its `Ended` must not be cached for the parent.
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let (a, b) = (w.replica().await, w.replica().await);
    let turn = new_turn_id();
    let _guard = w.own_turn(&a, &turn).await;
    let run =
        common::runs_world::insert_run(&w.pool, "u", common::runs_world::RunKind::Agent, None)
            .await;
    sqlx::query("UPDATE agent_run SET status = 'completed', owner_instance = $2, started_at = now(), ended_at = now() WHERE id = $1")
        .bind(run)
        .bind(a.id)
        .execute(&w.pool)
        .await
        .unwrap();
    let r = messages(b.addr, &w.mint_turn_token(&turn, Some(run)), &[]).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (401, "turn_ended"),
        "{}",
        r.text
    );
    let ok = forwarded("ok");
    let r = messages(b.addr, &w.mint_turn_token(&turn, None), &[]).await;
    assert_eq!(
        r.status, 200,
        "the parent turn is still forwarded: {}",
        r.text
    );
    assert_eq!(a.live.nested_calls(&turn), Some(1), "served by A");
    assert_eq!(forwarded("ok") - ok, 1.0);
}

#[tokio::test]
async fn a_large_response_streams_through_the_forwarder_without_buffering() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let b = w.replica().await;
    let (go_tx, go_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let go = Arc::new(tokio::sync::Mutex::new(go_rx));
    const CHUNK: usize = 64 * 1024;
    const TOTAL: usize = 24 * 1024 * 1024;
    let peer = Router::new().fallback(any(move || {
        let go = go.clone();
        async move {
            let stream = futures::stream::unfold(0usize, move |sent| {
                let go = go.clone();
                async move {
                    if sent >= TOTAL {
                        return None;
                    }
                    if sent == CHUNK {
                        // Blocks after the first chunk until the client has read it.
                        go.lock().await.recv().await;
                    }
                    Some((
                        Ok::<_, std::io::Error>(bytes::Bytes::from(vec![7u8; CHUNK])),
                        sent + CHUNK,
                    ))
                }
            });
            Body::from_stream(stream)
        }
    }));
    let owner = w.stub_peer(peer).await;
    let turn = new_turn_id();
    w.turn_row(owner, &turn).await;
    let token = w.mint_turn_token(&turn, None);
    let mut resp = reqwest::Client::new()
        .post(format!("http://{}/v1/messages", b.addr))
        .header("x-api-key", token)
        .header("content-type", "application/json")
        .body(serde_json::to_vec(&messages_body()).unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    // The first byte arrives while the upstream is still blocked (it waits for `go`).
    let first = resp.chunk().await.unwrap().expect("a first chunk");
    assert!(!first.is_empty());
    let mut total = first.len();
    go_tx.send(()).unwrap();
    while let Some(c) = resp.chunk().await.unwrap() {
        total += c.len();
    }
    assert_eq!(total, TOTAL);
}

struct DropFlag(Arc<tokio::sync::Notify>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

#[tokio::test]
async fn a_client_that_disconnects_ends_the_upstream_request() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let b = w.replica().await;
    let dropped = Arc::new(tokio::sync::Notify::new());
    let d = dropped.clone();
    let peer = Router::new().fallback(any(move || {
        let flag = DropFlag(d.clone());
        async move {
            // One chunk, then the stream parks; the flag lives in the stream and fires when the stream is dropped.
            let stream = futures::stream::iter(vec![Ok::<_, std::io::Error>(
                bytes::Bytes::from_static(b"head"),
            )])
            .chain(futures::stream::pending())
            .map(move |item| {
                let _keep = &flag;
                item
            });
            Body::from_stream(stream)
        }
    }));
    let owner = w.stub_peer(peer).await;
    let turn = new_turn_id();
    w.turn_row(owner, &turn).await;
    let mut resp = reqwest::Client::new()
        .post(format!("http://{}/v1/messages", b.addr))
        .header("x-api-key", w.mint_turn_token(&turn, None))
        .header("content-type", "application/json")
        .body(serde_json::to_vec(&messages_body()).unwrap())
        .send()
        .await
        .unwrap();
    assert!(!resp.chunk().await.unwrap().unwrap().is_empty());
    drop(resp);
    tokio::time::timeout(Duration::from_secs(10), dropped.notified())
        .await
        .expect("the upstream request ended");
}

#[tokio::test]
async fn an_owner_that_died_answers_turn_ended_only_when_no_live_owner_exists() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let b = w.replica().await;
    // The owner row is stopped: no live owner, 401 turn_ended, no audit row.
    let gone = Uuid::new_v4();
    w.register_instance(gone, 1).await;
    kubeclaw_store::coordinator_instance::mark_stopped(&w.pool, gone)
        .await
        .unwrap();
    let turn = new_turn_id();
    w.turn_row(gone, &turn).await;
    let (audit, no_owner) = (w.audit_rows().await, forwarded("no_owner"));
    let r = messages(b.addr, &w.mint_turn_token(&turn, None), &[]).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (401, "turn_ended"),
        "{}",
        r.text
    );
    assert_eq!(w.audit_rows().await, audit, "no audit row");
    assert_eq!(forwarded("no_owner") - no_owner, 1.0);
    // Alive, but its port is closed: 503 owner_unavailable, never turn_ended.
    let dead_port = w.dead_port_peer().await;
    let turn = new_turn_id();
    w.turn_row(dead_port, &turn).await;
    let unreachable = forwarded("unreachable");
    let r = messages(b.addr, &w.mint_turn_token(&turn, None), &[]).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (503, "owner_unavailable"),
        "{}",
        r.text
    );
    assert_eq!(forwarded("unreachable") - unreachable, 1.0);
}

#[tokio::test]
async fn ownership_change_between_lookup_and_arrival_retries_once_to_the_new_owner() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let (a, b, c) = (w.replica().await, w.replica().await, w.replica().await);
    let turn = new_turn_id();
    w.turn_row(a.id, &turn).await;
    // B's cache names A ...
    let fwd = b.state.forwarder().unwrap().clone();
    assert!(matches!(
        fwd.resolve(&key(&turn), false).await.unwrap(),
        kubeclaw_coordinator::forward::Owner::Peer(p) if p.instance == a.id
    ));
    // ... the turn is taken over by C (row and live registration); A answers 421; B looks up afresh and C serves.
    w.move_turn(&turn, c.id).await;
    let _guard = w.register_live(&c, &turn);
    let retried = forwarded("retried_ok");
    let r = messages(b.addr, &w.mint_turn_token(&turn, None), &[]).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(c.live.nested_calls(&turn), Some(1));
    assert_eq!(forwarded("retried_ok") - retried, 1.0);
}

#[tokio::test]
async fn a_second_421_gives_turn_ended() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let b = w.replica().await;
    let seen = Seen::default();
    let owner = w
        .stub_peer(recording_peer(
            StatusCode::MISDIRECTED_REQUEST,
            seen.clone(),
        ))
        .await;
    let turn = new_turn_id();
    w.turn_row(owner, &turn).await;
    let r = messages(b.addr, &w.mint_turn_token(&turn, None), &[]).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (401, "turn_ended"),
        "{}",
        r.text
    );
    assert_eq!(seen.count(), 2, "exactly two sends");
}

#[tokio::test]
async fn a_connect_failure_invalidates_the_cache_and_retries_once_against_the_re_looked_up_owner() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let (a, b) = (w.replica().await, w.replica().await);
    let dead = w.dead_port_peer().await;
    let turn = new_turn_id();
    w.turn_row(dead, &turn).await;
    let fwd = b.state.forwarder().unwrap().clone();
    fwd.resolve(&key(&turn), false).await.unwrap(); // the cache names the dead port
    w.move_turn(&turn, a.id).await;
    let _guard = w.register_live(&a, &turn);
    let retried = forwarded("retried_ok");
    let r = messages(b.addr, &w.mint_turn_token(&turn, None), &[]).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(forwarded("retried_ok") - retried, 1.0);
}

type Guards = Arc<Mutex<Vec<kubeclaw_coordinator::turn::live::LiveTurnGuard>>>;

/// Names a dead peer first, then (after a side effect that registers the turn live on this replica) the store's answer.
struct Takeover {
    first: PeerAddr,
    inner: PgOwners,
    n: AtomicUsize,
    then: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

#[async_trait]
impl OwnerSource for Takeover {
    async fn lookup(&self, key: &OwnerKey) -> anyhow::Result<Lookup> {
        if self.n.fetch_add(1, Ordering::SeqCst) == 0 {
            return Ok(Lookup::Peer(self.first.clone()));
        }
        if let Some(f) = self.then.lock().unwrap().take() {
            f();
        }
        self.inner.lookup(key).await
    }
    async fn is_alive(&self, instance: Uuid) -> anyhow::Result<bool> {
        self.inner.is_alive(instance).await
    }
}

#[tokio::test]
async fn a_relookup_naming_the_forwarder_serves_locally_and_drops_the_forwarders_route_permit_first(
) {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let dead = w.dead_port_peer().await;
    let guards: Guards = Arc::default();
    let live = Arc::new(LiveTurns::default());
    let turn = new_turn_id();
    let (id, l, g, u) = (Uuid::new_v4(), live.clone(), guards.clone(), w.user);
    let t = turn.clone();
    let source = Arc::new(Takeover {
        first: PeerAddr {
            instance: dead,
            ip: "127.0.0.1".into(),
            gateway_port: 1,
            admin_port: 1,
        },
        inner: PgOwners(w.pool.clone()),
        n: AtomicUsize::new(0),
        then: Mutex::new(Some(Box::new(move || {
            g.lock().unwrap().push(
                l.register(&t, kubeclaw_store::PrincipalId(u), 0, 4)
                    .unwrap(),
            );
        }))),
    });
    // A pool of one per route pool: the local handler can only get its permit when the forwarder's was dropped.
    let b = w.replica_as(id, live, Some(source), Some(1), true).await;
    w.turn_row(b.id, &turn).await;
    let changed = forwarded("owner_changed");
    // The turn only becomes live on B during the request, so this token's call was never in B's set: the request is served by B itself
    // (it took the pool's one permit, which the forwarder dropped first) and refused as a dead call.
    let r = messages(b.addr, &w.mint_turn_token(&turn, None), &[]).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (401, "call_ended"),
        "{}",
        r.text
    );
    assert_eq!(forwarded("owner_changed") - changed, 1.0);
    // A delegation of a call opened on B's live turn is served by B itself.
    let r = messages(b.addr, &w.mint_turn_token(&turn, None), &[]).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(b.live.nested_calls(&turn), Some(1), "served by B itself");
}

#[tokio::test]
async fn a_forwarded_call_holds_a_permit_on_both_replicas_for_the_stream() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let (a, b) = (w.replica().await, w.replica().await);
    let turn = new_turn_id();
    let _guard = w.own_turn(&a, &turn).await;
    let token = w.mint_turn_token(&turn, None);
    let base = in_flight("llm");
    w.upstream.hold();
    let addr = b.addr;
    let call = tokio::spawn(async move { messages(addr, &token, &[]).await });
    w.upstream.arrived().await;
    // B holds one (forwarding), A holds one (serving): the gauge is process-wide.
    assert_eq!(in_flight("llm") - base, 2.0);
    w.upstream.release();
    assert_eq!(call.await.unwrap().status, 200);
    wait_in_flight("llm", base).await;
}

async fn running_run(w: &World, owner: Uuid) -> Uuid {
    let run =
        common::runs_world::insert_run(&w.pool, "u", common::runs_world::RunKind::Agent, None)
            .await;
    sqlx::query("UPDATE agent_run SET status = 'running', owner_instance = $2, started_at = now(), lease_until = now() + interval '1 minute' WHERE id = $1")
        .bind(run)
        .bind(owner)
        .execute(&w.pool)
        .await
        .unwrap();
    run
}

#[tokio::test]
async fn an_agent_run_token_resolves_through_the_run_row() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let b = w.replica().await;
    let seen = Seen::default();
    let owner = w
        .stub_peer(recording_peer(StatusCode::OK, seen.clone()))
        .await;
    let run = running_run(&w, owner).await;
    // A background run's turn id is a fresh one that no `turn` row holds.
    let token = w.mint_turn_token(&new_turn_id(), Some(run));
    let r = post_json(
        b.addr,
        "/v1/agent-runs",
        &token,
        &[],
        &serde_json::json!({"x": 1}),
    )
    .await;
    assert_eq!((r.status, r.text.as_str()), (200, "from the peer"));
    let seen = seen.0.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "/v1/agent-runs");
    assert!(seen[0].1.get(FORWARD_HEADER).is_some());
    assert_eq!(seen[0].2, br#"{"x":1}"#);
}

#[tokio::test]
async fn a_forwarded_agent_run_leaves_the_other_pool_unchanged() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let b = w.replica().await;
    let arrived = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let (ar, re) = (arrived.clone(), release.clone());
    let peer = Router::new().fallback(any(move || {
        let (ar, re) = (ar.clone(), re.clone());
        async move {
            ar.notify_one();
            re.acquire().await.unwrap().forget();
            "done"
        }
    }));
    let owner = w.stub_peer(peer).await;
    let run = running_run(&w, owner).await;
    let token = w.mint_turn_token(&new_turn_id(), Some(run));
    let base = in_flight("other");
    let addr = b.addr;
    let call = tokio::spawn(async move {
        post_json(addr, "/v1/agent-runs", &token, &[], &serde_json::json!({})).await
    });
    tokio::time::timeout(Duration::from_secs(10), arrived.notified())
        .await
        .expect("the owner was reached");
    assert_eq!(
        in_flight("other"),
        base,
        "agent runs do not take an Other permit"
    );
    release.add_permits(1);
    assert_eq!(call.await.unwrap().status, 200);
}

#[tokio::test]
async fn a_forwarded_agent_run_holds_the_run_permits_on_the_forwarding_replica() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let id = Uuid::new_v4();
    let b = w
        .replica_tuned(id, Arc::new(LiveTurns::default()), None, None, true, |s| {
            s.with_agent_run_permits(1, 1)
        })
        .await;
    let arrived = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let (ar, re) = (arrived.clone(), release.clone());
    let peer = Router::new().fallback(any(move || {
        let (ar, re) = (ar.clone(), re.clone());
        async move {
            ar.notify_one();
            re.acquire().await.unwrap().forget();
            "done"
        }
    }));
    let owner = w.stub_peer(peer).await;
    let run = running_run(&w, owner).await;
    let token = w.mint_turn_token(&new_turn_id(), Some(run));
    let addr = b.addr;
    let first = {
        let token = token.clone();
        tokio::spawn(async move {
            post_json(addr, "/v1/agent-runs", &token, &[], &serde_json::json!({})).await
        })
    };
    tokio::time::timeout(Duration::from_secs(10), arrived.notified())
        .await
        .expect("the owner was reached");
    // The first forwarded run holds the only permit: the second is refused here, and never reaches the owner.
    let second = post_json(addr, "/v1/agent-runs", &token, &[], &serde_json::json!({})).await;
    assert_eq!(second.status, 429, "{}", second.text);
    release.add_permits(1);
    assert_eq!(first.await.unwrap().status, 200);
    // The permits came back with the stream's end.
    release.add_permits(1);
    let third = post_json(addr, "/v1/agent-runs", &token, &[], &serde_json::json!({})).await;
    assert_eq!(third.status, 200, "{}", third.text);
}

#[tokio::test]
async fn attachments_get_for_a_pending_attachment_is_served_by_the_owner() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let b = w.replica().await;
    let peer = Router::new().route(
        "/v1/attachments/:handle",
        get(
            |axum::extract::Path(h): axum::extract::Path<String>, headers: HeaderMap| async move {
                assert!(headers.get(FORWARD_HEADER).is_some());
                (
                    [("content-type", "application/octet-stream")],
                    format!("bytes of {h}"),
                )
            },
        ),
    );
    let owner = w.stub_peer(peer).await;
    let turn = new_turn_id();
    w.turn_row(owner, &turn).await;
    let r = send(
        b.addr,
        reqwest::Method::GET,
        "/v1/attachments/h1",
        &w.mint_turn_token(&turn, None),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!((r.status, r.text.as_str()), (200, "bytes of h1"));
    assert_eq!(r.headers["content-type"], "application/octet-stream");
}

#[tokio::test]
async fn mcp_tools_list_is_forwarded_like_any_turn_mode_call() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let b = w.replica().await;
    let seen = Seen::default();
    let owner = w
        .stub_peer(recording_peer(StatusCode::OK, seen.clone()))
        .await;
    let turn = new_turn_id();
    w.turn_row(owner, &turn).await;
    let body = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}});
    let r = post_json(b.addr, "/mcp", &w.mint_turn_token(&turn, None), &[], &body).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let seen = seen.0.lock().unwrap();
    assert_eq!(seen[0].0, "/mcp");
    assert_eq!(seen[0].2, serde_json::to_vec(&body).unwrap());
}

#[tokio::test]
async fn the_request_body_is_read_up_to_the_routes_cap_and_a_larger_one_is_refused_like_the_handler_would(
) {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let b = w.replica().await;
    let seen = Seen::default();
    let owner = w
        .stub_peer(recording_peer(StatusCode::OK, seen.clone()))
        .await;
    let turn = new_turn_id();
    w.turn_row(owner, &turn).await;
    let token = w.mint_turn_token(&turn, None);
    let post = |path: &'static str, n: usize| {
        let token = token.clone();
        async move {
            send(
                b.addr,
                reqwest::Method::POST,
                path,
                &token,
                &[],
                vec![b' '; n],
            )
            .await
        }
    };
    let r = post("/v1/messages", 4 * 1024 * 1024 + 1).await;
    assert_eq!(r.code(), "request_too_large", "{} {}", r.status, r.text);
    let r = post("/v1/agent-runs", 64 * 1024 + 1).await;
    assert_eq!(r.code(), "request_too_large", "{} {}", r.status, r.text);
    assert_eq!(seen.count(), 0, "nothing was forwarded");
    // At the cap the call goes through.
    assert_eq!(post("/v1/messages", 4 * 1024 * 1024).await.status, 200);
    assert_eq!(seen.count(), 1);
}

#[tokio::test]
async fn a_forwarded_calls_error_shape_follows_its_route() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let (a, b) = (w.replica().await, w.replica().await);
    let turn = new_turn_id();
    let _guard = w.own_turn(&a, &turn).await;
    let token = w.mint_turn_token(&turn, None);
    let guarded = [(FORWARD_HEADER, "x")];
    let chat = post_json(
        b.addr,
        "/v1/chat/completions",
        &token,
        &guarded,
        &serde_json::json!({}),
    )
    .await;
    assert_eq!(chat.status, 421);
    assert_eq!(chat.json()["error"]["code"], "not_owner");
    assert_eq!(chat.json()["error"]["type"], "invalid_request_error");
    let msgs = messages(b.addr, &token, &guarded).await;
    assert_eq!(msgs.json()["type"], "error");
    assert_eq!(msgs.json()["error"]["type"], "invalid_request_error");
    // 503 in the OpenAI shape.
    let dead = w.dead_port_peer().await;
    let turn = new_turn_id();
    w.turn_row(dead, &turn).await;
    let r = post_json(
        b.addr,
        "/v1/chat/completions",
        &w.mint_turn_token(&turn, None),
        &[],
        &serde_json::json!({}),
    )
    .await;
    assert_eq!(r.status, 503);
    assert_eq!(r.json()["error"]["code"], "owner_unavailable");
    assert_eq!(r.json()["error"]["type"], "server_error");
}

#[tokio::test]
async fn single_mode_builds_no_forwarder_and_the_gateway_has_no_forward_layer() {
    use kubeclaw_broker::Catalog;
    use kubeclaw_coordinator::gateway::token_review::FakeTokenReviewer;
    let _s = SERIAL.lock().await;
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let w = server_world::wiring(
        pool.clone(),
        server_world::config(),
        Catalog::default(),
        FakeTokenReviewer::trusting(),
    )
    .await
    .unwrap();
    assert!(w.gateway_state.forwarder().is_none());
    use kubeclaw_test_support::fixtures::{grant_role, insert_channel, insert_user};
    insert_channel(&pool, "chan", "oidc_jwt").await;
    let user = insert_user(&pool, "u", None, "active").await;
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses) VALUES ('rag', $1, 'http://rag:8080/mcp', '{}', '{}', '{\"llm\": true}'::jsonb)")
        .bind(format!("registry.example/rag@sha256:{}", "0".repeat(64)))
        .execute(&pool)
        .await
        .unwrap();
    grant_role(&pool, "user", &user.to_string(), "llm:messages").await;
    grant_role(&pool, "channel_instance", "chan", "llm:messages").await;
    let addr = server_world::serve_gateway_http(&w).await;
    let ring = w.deps.keyring.clone().unwrap();
    let token = ring
        .mint_delegation(
            &kubeclaw_broker::DelegationClaims {
                tree: None,
                cid: Some(kubeclaw_broker::DelegationClaims::test_turn_cid()),
                agent_run: None,
                guard_hops: None,
                sub: user.to_string(),
                via: "capability:rag".into(),
                mode: kubeclaw_broker::DelegationMode::Turn,
                turn_id: Some(new_turn_id()),
                channel_instance: Some("chan".into()),
                conversation_ref: Some("conv".into()),
                depth: 1,
                epoch: None,
                task_id: None,
                scope: kubeclaw_broker::ScopeClaim::Unscoped,
            },
            Duration::from_secs(60),
        )
        .unwrap();
    let before = [
        "ok",
        "retried_ok",
        "owner_changed",
        "no_owner",
        "unreachable",
    ]
    .map(forwarded);
    let body = serde_json::json!({"model": w.deps.model, "max_tokens": 10, "messages": [{"role": "user", "content": "hi"}]});
    let r = post_json(addr, "/v1/messages", &token, &[], &body).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (401, "turn_ended"),
        "{}",
        r.text
    );
    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE principal = $1 AND reason LIKE 'turn_ended%'",
    )
    .bind(user)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(rows, 1, "the audit row exactly as before");
    let after = [
        "ok",
        "retried_ok",
        "owner_changed",
        "no_owner",
        "unreachable",
    ]
    .map(forwarded);
    assert_eq!(before, after);
    // A fenced turn in single mode still answers turn_ended (not 421), the audit row as before.
    let turn = new_turn_id();
    let _live = w
        .deps
        .live_turns
        .register(&turn, kubeclaw_store::PrincipalId(user), 0, 4)
        .unwrap();
    w.deps.live_turns.fence_turn(&turn);
    let fenced_token = ring
        .mint_delegation(
            &kubeclaw_broker::DelegationClaims {
                tree: None,
                cid: Some(kubeclaw_broker::DelegationClaims::test_turn_cid()),
                agent_run: None,
                guard_hops: None,
                sub: user.to_string(),
                via: "capability:rag".into(),
                mode: kubeclaw_broker::DelegationMode::Turn,
                turn_id: Some(turn),
                channel_instance: Some("chan".into()),
                conversation_ref: Some("conv".into()),
                depth: 1,
                epoch: None,
                task_id: None,
                scope: kubeclaw_broker::ScopeClaim::Unscoped,
            },
            Duration::from_secs(60),
        )
        .unwrap();
    for headers in [&[][..], &[(FORWARD_HEADER, "x")][..]] {
        let r = post_json(addr, "/v1/messages", &fenced_token, headers, &body).await;
        assert_eq!(
            (r.status, r.code().as_str()),
            (401, "turn_ended"),
            "{}",
            r.text
        );
    }
    // A guarded call is not special in single mode either: the layer never runs, the handler answers.
    let r = post_json(
        addr,
        "/v1/messages",
        &token,
        &[(FORWARD_HEADER, "x")],
        &body,
    )
    .await;
    assert_eq!(r.code(), "turn_ended");
}
