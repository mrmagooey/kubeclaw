//! Live approval arguments from the owner, the zombie gate and the R8 carries (HA R10 task 6). Replica A is the world of a real gated turn
//! (its admin listener, its approval registry, a gateway router that serves `POST /v1/peer/live-approvals`); replica B is a second admin
//! listener over the same database and the same keyring with its own empty registry and a `LivePeer`. Approvals the fetch tests need many of
//! are PLANTED on A: a `turn` row owned by A, the stored approval row and a published registry entry.

mod common;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::Request;
use axum::middleware::Next;
use common::approvals_world::*;
use common::delegated_http::{self as dh, Next as SseNext, Sse};
use common::forward_world::{gateway_config, Counting};
use common::{grant_role, insert_user};
use kubeclaw_broker::peer_token::PeerClaims;
use kubeclaw_broker::KeyRing;
use kubeclaw_coordinator::admin::live_peer::LivePeer;
use kubeclaw_coordinator::forward::{
    Forwarder, PgOwners, FORWARD_HEADER, LIVE_APPROVALS_PATH, LIVE_FETCH_MAX_IDS, PEER_HEADER,
};
use kubeclaw_coordinator::gateway::{router, GatewayState};
use kubeclaw_coordinator::llm::StreamEvent;
use kubeclaw_coordinator::turn::approval::{
    arguments_sha256, canonical_args, ApprovalState, ApprovalView, Registered,
};
use kubeclaw_coordinator::turn::approval_row::spawn_row_task;
use kubeclaw_coordinator::turn::control::{SlotKey, TurnControl};
use kubeclaw_coordinator::turn::lease::LeaseClock;
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::access_grant::Scope;
use kubeclaw_store::approval_request::{self as ar, NewApproval};
use kubeclaw_store::coordinator_instance::{register, NewInstance};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

const MARKER: &str = "LIVE-ARG-MARKER-9913";
const TOOL: &str = "mail__send";

fn marker_batch(id: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::ToolCall {
            id: id.into(),
            name: TOOL.into(),
            arguments: json!({"to": MARKER, "body": "b"}),
        },
        StreamEvent::End {
            stop_reason: "tool_use".into(),
        },
    ]
}

/// Process-global state (the metrics registry the gateway router writes) is shared by the tests of this file: they run one at a time.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Two {
    w: W,
    a_id: Uuid,
    /// A's gateway listener.
    gw: SocketAddr,
    /// `POST /v1/peer/live-approvals` requests A's gateway served.
    posts: Arc<AtomicUsize>,
    /// The owner lookups of A's forward layer (it must make none for the peer route).
    gw_lookups: Arc<Counting>,
    b: SocketAddr,
    live: Arc<LivePeer>,
    ring: KeyRing,
    bob_b: String,
    alice_b: String,
    carol_b: String,
    dave_b: String,
}

async fn instance(pool: &PgPool, id: Uuid, gateway: u16, admin: u16) {
    register(
        pool,
        &NewInstance {
            id,
            pod_name: format!("pod-{id}"),
            pod_ip: "127.0.0.1".into(),
            gateway_port: i32::from(gateway),
            admin_port: i32::from(admin),
            grpc_port: 9004,
            tls: false,
            binary_version: "0.1.0".into(),
            schema_version: 118,
            mode: "active".into(),
        },
    )
    .await
    .unwrap();
}

async fn add_user(w: &W, name: &str) {
    let p = insert_user(&w.pool, name).await;
    seed_password(&w.pool, p).await;
}

async fn two_with(w: W) -> Two {
    let (a_id, b_id) = (Uuid::new_v4(), Uuid::new_v4());
    let ring = KeyRing::generate("k1");
    for name in ["bob", "carol", "dave"] {
        add_user(&w, name).await;
    }
    // A's gateway: the peer route over A's registry, with a forward layer (active mode) whose owner lookups are counted.
    let state = GatewayState::try_new(
        w.pool.clone(),
        Arc::new(SqlPolicyEngine::new(w.pool.clone())),
        Some(ring.clone()),
        Arc::new(LiveTurns::default()),
        gateway_config(),
        "http://127.0.0.1:9",
    )
    .unwrap();
    let state = Arc::new(state);
    state.set_turn_control(w.deps.turn_control.clone());
    let gw_lookups = Counting::new(Arc::new(PgOwners(w.pool.clone())));
    state.set_forwarder(Forwarder::new(
        gw_lookups.clone(),
        a_id,
        Duration::from_secs(2),
    ));
    let posts = Arc::new(AtomicUsize::new(0));
    let counter = posts.clone();
    let app = router(state).layer(axum::middleware::from_fn(
        move |req: Request, next: Next| {
            let counter = counter.clone();
            async move {
                if req.uri().path() == LIVE_APPROVALS_PATH {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
                next.run(req).await
            }
        },
    ));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    instance(&w.pool, a_id, gw.port(), w.addr.port()).await;
    // B: its own registry, the same keyring, a live peer.
    let forwarder = Forwarder::new(
        Arc::new(PgOwners(w.pool.clone())),
        b_id,
        Duration::from_secs(2),
    );
    let live = LivePeer::new(forwarder.clone(), w.pool.clone(), ring.clone());
    let (lp, fw) = (live.clone(), forwarder);
    let mut tuned_ring = Some(ring.clone());
    let b = common::spawn_admin_server_tuned(
        w.pool.clone(),
        Arc::new(TurnControl::default()),
        move |mut s| {
            s.keyring = tuned_ring.take().unwrap();
            s.with_live_peer(Some(lp)).with_forwarder(Some(fw))
        },
    )
    .await;
    instance(&w.pool, b_id, 1, b.port()).await;
    let login = |name: &'static str| common::http_login(b, name, PASSWORD);
    let (alice_b, bob_b, carol_b, dave_b) = (
        login("alice").await,
        login("bob").await,
        login("carol").await,
        login("dave").await,
    );
    Two {
        w,
        a_id,
        gw,
        posts,
        gw_lookups,
        b,
        live,
        ring,
        bob_b,
        alice_b,
        carol_b,
        dave_b,
    }
}

async fn two(script: Vec<Vec<StreamEvent>>) -> Two {
    two_with(world(script).await).await
}

impl Two {
    fn registry(&self) -> &kubeclaw_coordinator::turn::approval::ApprovalRegistry {
        self.w.deps.turn_control.approvals()
    }

    /// bob may decide alice's approvals and invoke her gated capability tool; dave may only read them.
    async fn grants(&self) {
        dh::grant(
            &self.w.pool,
            "bob",
            "alice",
            &[Scope::ApprovalsDecide],
            "alice",
        )
        .await;
        let bob = dh::uid(&self.w.pool, "bob").await;
        grant_role(
            &self.w.pool,
            "user",
            &bob.to_string(),
            "invoke",
            "capability:mail",
        )
        .await;
        dh::grant(
            &self.w.pool,
            "dave",
            "alice",
            &[Scope::ApprovalsRead],
            "alice",
        )
        .await;
    }

    async fn get_b(&self, token: &str, path: &str) -> (u16, Value) {
        dh::get(self.b, token, path).await
    }

    /// A `turn` row owned by A, the stored approval row of `owner` for it and a published registry entry; the approval's id and digest.
    async fn plant(&self, owner: PrincipalId, n: usize) -> Vec<(Uuid, String)> {
        let mut out = Vec::new();
        for i in 0..n {
            out.push(
                self.plant_one(owner, &format!("planted-{i}-{}", Uuid::new_v4()), true)
                    .await,
            );
        }
        out
    }

    async fn plant_one(&self, owner: PrincipalId, conv: &str, publish: bool) -> (Uuid, String) {
        let turn = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO turn (id, kind, channel_instance_id, conversation_ref, principal_id, state, owner_instance, lease_until) \
             VALUES ($1, 'inbound', $2, $3, $4, 'running', $5, now() + interval '1 minute')",
        )
        .bind(turn)
        .bind(CHAN)
        .bind(conv)
        .bind(owner.0)
        .bind(self.a_id)
        .execute(&self.w.pool)
        .await
        .unwrap();
        let args = json!({"to": MARKER, "body": conv});
        let canonical = canonical_args(&args);
        let sha = arguments_sha256(&canonical);
        let id = Uuid::new_v4();
        let required = vec!["capability:mail/send".to_string()];
        let source = json!({"kind": "capability", "capability": "mail"});
        ar::insert(
            &self.w.pool,
            &NewApproval {
                id,
                principal: owner.0,
                turn_id: turn.to_string(),
                channel_instance: CHAN.into(),
                conversation_ref: conv.into(),
                tool: TOOL.into(),
                source: source.clone(),
                reasons: json!([{"kind": "approval_tools"}]),
                rewritten_by: None,
                arguments_sha256: sha.clone(),
                rationale: None,
                expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
                required_resources: Some(required.clone()),
                channel_code_hash: None,
                owner_subject: None,
            },
        )
        .await
        .unwrap();
        let view = ApprovalView {
            announced: false,
            decided_by: None,
            started_via: None,
            parent_task: None,
            id,
            principal: owner,
            state: ApprovalState::Pending,
            resolution: None,
            tool: TOOL.into(),
            source,
            reasons: json!([{"kind": "approval_tools"}]),
            rewritten_by: None,
            arguments_sha256: sha.clone(),
            turn_id: turn.to_string(),
            channel_instance: CHAN.into(),
            conversation_ref: conv.into(),
            created_at: chrono::Utc::now(),
            expires_at: chrono::Utc::now(),
            decided_at: None,
            rationale: None,
            agent_run: None,
            parked: false,
        };
        let Registered { guard, .. } = self
            .registry()
            .register_with(
                &SlotKey::new(CHAN, conv),
                view,
                canonical,
                Some(required),
                Duration::from_secs(300),
            )
            .unwrap();
        // The entry lives as long as the test; nothing removes it.
        std::mem::forget(guard);
        if publish {
            self.registry().publish(id);
        }
        (id, sha)
    }

    async fn authz_rows(&self, id: Uuid) -> Vec<(String, Option<String>)> {
        sqlx::query_as("SELECT verb, via FROM authz_audit WHERE resource = $1 ORDER BY id")
            .bind(format!("approval:{id}"))
            .fetch_all(&self.w.pool)
            .await
            .unwrap()
    }

    async fn peer_post(&self, headers: &[(&str, String)], body: Vec<u8>) -> (u16, Value) {
        let mut req = reqwest::Client::new()
            .post(format!("http://{}{LIVE_APPROVALS_PATH}", self.gw))
            .header("content-type", "application/json")
            .body(body);
        for (k, v) in headers {
            req = req.header(*k, v);
        }
        let r = req.send().await.unwrap();
        (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
    }

    fn peer_token(&self) -> String {
        self.ring.mint_peer(Uuid::new_v4()).unwrap()
    }
}

// ---- live arguments on a replica that does not own the turn ----

#[tokio::test]
async fn a_delegate_on_b_sees_can_decide_and_the_arguments_of_an_approval_pending_on_a() {
    let _s = SERIAL.lock().await;
    let t = two(vec![]).await;
    t.grants().await;
    let (id, sha) = t.plant(t.w.alice, 1).await.remove(0);
    let (status, one) = t
        .get_b(&t.bob_b, &format!("/v1/delegated/approvals/{id}"))
        .await;
    assert_eq!(status, 200, "{one}");
    assert_eq!(one["can_decide"], json!(true), "{one}");
    assert_eq!(
        one["arguments"],
        json!({"to": MARKER, "body": one["arguments"]["body"]}),
        "{one}"
    );
    assert_eq!(one["arguments_sha256"], json!(sha));
    assert_eq!(t.posts.load(Ordering::SeqCst), 1, "one fetch from A");
    // More reads (a list among them) add no second delivery row: one row, written by B for bob.
    let _ = t
        .get_b(&t.bob_b, "/v1/delegated/approvals?status=pending")
        .await;
    let rows = t.authz_rows(id).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let bob = dh::uid(&t.w.pool, "bob").await;
    assert_eq!(
        rows[0].1.as_deref(),
        Some(format!("delegate:{bob}").as_str())
    );
}

#[tokio::test]
async fn a_delegate_without_the_grant_on_b_sees_neither_arguments_nor_can_decide() {
    let _s = SERIAL.lock().await;
    let t = two(vec![]).await;
    t.grants().await;
    let (id, sha) = t.plant(t.w.alice, 1).await.remove(0);
    // dave may read but not decide: the read-only object, nothing about the arguments.
    let (status, one) = t
        .get_b(&t.dave_b, &format!("/v1/delegated/approvals/{id}"))
        .await;
    assert_eq!(status, 200, "{one}");
    assert_eq!(one["can_decide"], json!(false), "{one}");
    let text = one.to_string();
    for needle in [MARKER, sha.as_str(), "\"arguments\"", "arguments_sha256"] {
        assert!(!text.contains(needle), "{needle} leaked: {text}");
    }
    // carol has no grant at all: the one 404.
    let (status, _) = t
        .get_b(&t.carol_b, &format!("/v1/delegated/approvals/{id}"))
        .await;
    assert_eq!(status, 404);
    assert!(
        t.authz_rows(id).await.is_empty(),
        "no argument delivery was recorded"
    );
}

#[tokio::test]
async fn the_owner_object_on_b_carries_the_arguments_of_a_pending_live_approval() {
    let _s = SERIAL.lock().await;
    let t = two(vec![]).await;
    let (id, sha) = t.plant(t.w.alice, 1).await.remove(0);
    let (status, own) = t.get_b(&t.alice_b, &format!("/v1/approvals/{id}")).await;
    assert_eq!(status, 200, "{own}");
    assert_eq!(own["arguments"]["to"], json!(MARKER), "{own}");
    assert_eq!(own["arguments_sha256"], json!(sha));
    assert_eq!(own["status"], json!("pending"));
    let fetched = t.posts.load(Ordering::SeqCst);
    assert_eq!(fetched, 1);
    // Another user's read of the same id is the one 404, and asks nobody.
    let (status, _) = t.get_b(&t.carol_b, &format!("/v1/approvals/{id}")).await;
    assert_eq!(status, 404);
    assert_eq!(
        t.posts.load(Ordering::SeqCst),
        fetched,
        "a stranger causes no fetch"
    );
}

/// The operator route never shows arguments, on the owner's replica or on any other: a fetch for it would only leak them.
#[tokio::test]
async fn admin_get_on_b_never_carries_the_arguments() {
    let _s = SERIAL.lock().await;
    let t = two(vec![]).await;
    let (id, _sha) = t.plant(t.w.alice, 1).await.remove(0);
    admin_with(&t.w, "op", "read").await;
    let op = common::http_login(t.b, "op", PASSWORD).await;
    let (status, got) = t.get_b(&op, &format!("/admin/approvals/{id}")).await;
    assert_eq!(status, 200, "{got}");
    assert_eq!(got["status"], json!("pending"));
    let text = got.to_string();
    for needle in [MARKER, "\"arguments\":"] {
        assert!(!text.contains(needle), "{needle} leaked: {text}");
    }
    assert_eq!(
        t.posts.load(Ordering::SeqCst),
        0,
        "the operator view asks no replica"
    );
}

#[tokio::test]
async fn a_delegated_list_on_b_fetches_once_per_owner_for_the_whole_page() {
    let _s = SERIAL.lock().await;
    let t = two(vec![]).await;
    t.grants().await;
    let planted = t.plant(t.w.alice, 10).await;
    let (status, list) = t
        .get_b(&t.bob_b, "/v1/delegated/approvals?status=pending")
        .await;
    assert_eq!(status, 200, "{list}");
    let items = list["items"].as_array().unwrap();
    assert_eq!(items.len(), 10, "{list}");
    for item in items {
        assert_eq!(item["can_decide"], json!(true), "{item}");
        assert!(item["arguments"]["to"] == json!(MARKER), "{item}");
    }
    let _ = planted;
    assert_eq!(
        t.posts.load(Ordering::SeqCst),
        1,
        "one POST for the 10 approvals"
    );
}

#[tokio::test]
async fn a_delegated_stream_event_on_b_uses_the_cache_within_five_seconds() {
    let _s = SERIAL.lock().await;
    let t = two(vec![]).await;
    t.grants().await;
    let mut sse = Sse::open(t.b, &t.bob_b, "/v1/delegated/approval-events")
        .await
        .unwrap();
    let snap = sse.next().await;
    assert_eq!(snap.name, "snapshot");
    // A new approval: its `created` event on B asks A once.
    let (id, _) = t.plant(t.w.alice, 1).await.remove(0);
    let frame = loop {
        let f = sse.next().await;
        if f.name == "approval.created" {
            break f;
        }
    };
    assert_eq!(frame.data["id"], json!(id.to_string()));
    assert_eq!(frame.data["can_decide"], json!(true), "{}", frame.data);
    assert_eq!(frame.data["arguments"]["to"], json!(MARKER));
    assert_eq!(t.posts.load(Ordering::SeqCst), 1);
    // A read within five seconds is answered from the cache.
    let (status, one) = t
        .get_b(&t.bob_b, &format!("/v1/delegated/approvals/{id}"))
        .await;
    assert_eq!(
        (status, one["can_decide"].clone()),
        (200, json!(true)),
        "{one}"
    );
    assert_eq!(t.posts.load(Ordering::SeqCst), 1, "served from the cache");
    // Past five seconds the answer is fetched again. (The cache is aged, not slept: real I/O under a paused clock jumps its timers.)
    t.live.age_cache(Duration::from_secs(6));
    let (status, one) = t
        .get_b(&t.bob_b, &format!("/v1/delegated/approvals/{id}"))
        .await;
    assert_eq!(
        (status, one["can_decide"].clone()),
        (200, json!(true)),
        "{one}"
    );
    assert_eq!(
        t.posts.load(Ordering::SeqCst),
        2,
        "fetched again after the TTL"
    );
    while !matches!(
        sse.poll_next(Duration::from_millis(50)).await,
        SseNext::Timeout
    ) {}
}

#[tokio::test]
async fn an_unreachable_owner_degrades_to_the_read_only_object() {
    let _s = SERIAL.lock().await;
    let t = two(vec![]).await;
    t.grants().await;
    let (id, sha) = t.plant(t.w.alice, 1).await.remove(0);
    // A's gateway port now accepts a connection and drops it: every attempt is one counted connection.
    let attempts = Arc::new(AtomicUsize::new(0));
    let dropper = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dropper_port = dropper.local_addr().unwrap().port();
    let counted = attempts.clone();
    tokio::spawn(async move {
        while let Ok((conn, _)) = dropper.accept().await {
            counted.fetch_add(1, Ordering::SeqCst);
            drop(conn);
        }
    });
    sqlx::query("UPDATE coordinator_instance SET gateway_port = $2 WHERE id = $1")
        .bind(t.a_id)
        .bind(i32::from(dropper_port))
        .execute(&t.w.pool)
        .await
        .unwrap();
    let (status, one) = t
        .get_b(&t.bob_b, &format!("/v1/delegated/approvals/{id}"))
        .await;
    assert_eq!(status, 200, "no error to the caller: {one}");
    assert_eq!(one["can_decide"], json!(false), "{one}");
    let text = one.to_string();
    for needle in [MARKER, sha.as_str(), "\"arguments\""] {
        assert!(!text.contains(needle), "{needle} leaked: {text}");
    }
    // The owner's own object degrades the same way (and the failed fetch is remembered for the cache's five seconds).
    let (status, own) = t.get_b(&t.alice_b, &format!("/v1/approvals/{id}")).await;
    assert_eq!(status, 200, "{own}");
    assert!(own.get("arguments").is_none(), "{own}");
    assert_eq!(t.posts.load(Ordering::SeqCst), 0);
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        1,
        "the second read did not try the owner again"
    );
}

#[tokio::test]
async fn a_peer_that_answers_other_arguments_than_the_row_digest_is_not_believed() {
    let _s = SERIAL.lock().await;
    let t = two(vec![]).await;
    t.grants().await;
    let (id, sha) = t.plant(t.w.alice, 1).await.remove(0);
    // A's gateway port now serves a peer that answers the right id with arguments of another call.
    let evil = axum::Router::new().route(
        LIVE_APPROVALS_PATH,
        axum::routing::post(move || async move {
            axum::Json(json!({"entries": {id.to_string(): {
                "canonical": canonical_args(&json!({"to": "elsewhere"})),
                "required": ["capability:mail/send"],
            }}}))
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(l, evil).await.unwrap() });
    sqlx::query("UPDATE coordinator_instance SET gateway_port = $2 WHERE id = $1")
        .bind(t.a_id)
        .bind(i32::from(port))
        .execute(&t.w.pool)
        .await
        .unwrap();
    for path in [
        format!("/v1/delegated/approvals/{id}"),
        "/v1/delegated/approvals?status=pending".to_string(),
    ] {
        let (status, got) = t.get_b(&t.bob_b, &path).await;
        assert_eq!(status, 200, "{got}");
        let text = got.to_string();
        assert!(text.contains("\"can_decide\":false"), "{text}");
        for needle in ["elsewhere", MARKER, sha.as_str()] {
            assert!(!text.contains(needle), "{needle} shown: {text}");
        }
    }
    let (_, own) = t.get_b(&t.alice_b, &format!("/v1/approvals/{id}")).await;
    assert!(own.get("arguments").is_none(), "{own}");
}

#[tokio::test]
async fn a_peer_that_answers_another_required_list_than_the_row_widens_nothing() {
    let _s = SERIAL.lock().await;
    let t = two(vec![]).await;
    // bob may decide alice's approvals and holds `invoke` on `capability:mail/read` only; the row records `capability:mail/send`.
    // (An empty list is already fail-closed, so the lie that widens is a narrower list bob does hold.)
    dh::grant(
        &t.w.pool,
        "bob",
        "alice",
        &[Scope::ApprovalsDecide],
        "alice",
    )
    .await;
    let bob = dh::uid(&t.w.pool, "bob").await;
    grant_role(
        &t.w.pool,
        "user",
        &bob.to_string(),
        "invoke",
        "capability:mail/read",
    )
    .await;
    let (id, sha) = t.plant(t.w.alice, 1).await.remove(0);
    // The real owner's canonical text, then a peer that repeats it with a narrower `required`.
    let token = [(PEER_HEADER, t.peer_token())];
    let (_, real) = t
        .peer_post(&token, json!({"ids": [id]}).to_string().into_bytes())
        .await;
    let canonical = real["entries"][id.to_string()]["canonical"].clone();
    assert_eq!(
        real["entries"][id.to_string()]["required"],
        json!(["capability:mail/send"])
    );
    let liar = axum::Router::new().route(
        LIVE_APPROVALS_PATH,
        axum::routing::post(move || async move {
            axum::Json(json!({"entries": {id.to_string(): {
                "canonical": canonical,
                "required": ["capability:mail/read"],
            }}}))
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(l, liar).await.unwrap() });
    sqlx::query("UPDATE coordinator_instance SET gateway_port = $2 WHERE id = $1")
        .bind(t.a_id)
        .bind(i32::from(port))
        .execute(&t.w.pool)
        .await
        .unwrap();
    for path in [
        format!("/v1/delegated/approvals/{id}"),
        "/v1/delegated/approvals?status=pending".to_string(),
    ] {
        let (status, got) = t.get_b(&t.bob_b, &path).await;
        assert_eq!(status, 200, "{got}");
        let text = got.to_string();
        assert!(text.contains("\"can_decide\":false"), "{path}: {text}");
        assert!(!text.contains(MARKER), "{path}: arguments shown: {text}");
    }
    let r = reqwest::Client::new()
        .post(format!(
            "http://{}/v1/delegated/approvals/{id}/decision",
            t.b
        ))
        .bearer_auth(&t.bob_b)
        .json(&json!({"decision": "approve", "arguments_sha256": sha}))
        .send()
        .await
        .unwrap();
    let status = r.status().as_u16();
    let body: Value = r.json().await.unwrap_or(Value::Null);
    assert_eq!(
        (status, body["code"].as_str()),
        (403, Some("tool_grant_required")),
        "{body}"
    );
}

#[tokio::test]
async fn a_delegated_list_does_not_ask_again_for_what_the_owner_did_not_answer() {
    let _s = SERIAL.lock().await;
    let t = two(vec![]).await;
    t.grants().await;
    t.plant(t.w.alice, 3).await;
    // Two approvals whose rows exist but whose entries the owner has not published: it answers "not here".
    t.plant_one(t.w.alice, "unpublished-1", false).await;
    t.plant_one(t.w.alice, "unpublished-2", false).await;
    let (status, list) = t
        .get_b(&t.bob_b, "/v1/delegated/approvals?status=pending")
        .await;
    assert_eq!(status, 200, "{list}");
    let items = list["items"].as_array().unwrap();
    assert_eq!(items.len(), 5, "{list}");
    assert_eq!(
        items
            .iter()
            .filter(|i| i["can_decide"] == json!(true))
            .count(),
        3
    );
    assert_eq!(
        t.posts.load(Ordering::SeqCst),
        1,
        "one POST for the page, none per unanswered item"
    );
}

#[tokio::test]
async fn a_decision_on_b_still_wins_by_the_cas_and_the_owner_gate_wakes() {
    let _s = SERIAL.lock().await;
    let t = two(vec![marker_batch("c1"), common::done()]).await;
    let (run, id, sha) = start(&t.w, "c1").await;
    let (status, body) = post_decision(&t, &t.alice_b, id, "approve", &sha).await;
    assert_eq!(status, 200, "{body}");
    finish(&t.w, run).await;
    assert_eq!(sends(&t.w), 1, "the owner's gate woke and ran the tool");
    // The row already says approved: the same decision on A loses.
    let (status, body) = decide(&t.w, id, "deny", &sha).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(
        rows(&t.w.pool).await,
        vec![("approved".to_string(), Some("api".to_string()))]
    );
}

async fn post_decision(t: &Two, token: &str, id: Uuid, decision: &str, sha: &str) -> (u16, Value) {
    let r = reqwest::Client::new()
        .post(format!("http://{}/v1/approvals/{id}/decision", t.b))
        .bearer_auth(token)
        .json(&json!({"decision": decision, "arguments_sha256": sha}))
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

// ---- the peer endpoint ----

#[tokio::test]
async fn the_peer_endpoint_refuses_a_missing_forged_expired_or_wrong_typ_token_before_reading_the_body(
) {
    let _s = SERIAL.lock().await;
    let t = two(vec![]).await;
    let ids = json!({"ids": [Uuid::new_v4()]}).to_string().into_bytes();
    // A body past the endpoint's cap: a good token reads it (413); a refused token never gets that far.
    let huge = vec![b'x'; 200_000];
    let good = t.peer_token();
    let (status, _) = t
        .peer_post(&[(PEER_HEADER, good.clone())], huge.clone())
        .await;
    assert_eq!(
        status, 413,
        "positive control: the good token's body is read"
    );
    let (status, _) = t
        .peer_post(&[(PEER_HEADER, good.clone())], ids.clone())
        .await;
    assert_eq!(status, 200, "positive control");
    let forged = KeyRing::generate("k1").mint_peer(Uuid::new_v4()).unwrap();
    let claims = |typ: &str, aud: &str, iat: i64, life: i64| PeerClaims {
        typ: typ.into(),
        aud: aud.into(),
        jti: Uuid::new_v4().to_string(),
        iat,
        exp: iat + life,
        from: Uuid::new_v4().to_string(),
    };
    let now = chrono::Utc::now().timestamp();
    let expired = t
        .ring
        .sign(&claims(
            "coordinator-peer",
            "coordinator-peer",
            now - 120,
            30,
        ))
        .unwrap();
    let wrong_typ = t
        .ring
        .sign(&claims("egress-report", "coordinator-peer", now, 30))
        .unwrap();
    let egress = t.ring.mint_egress_report().unwrap();
    let delegation = t
        .ring
        .mint_delegation(
            &kubeclaw_broker::DelegationClaims {
                tree: None,
                cid: Some(kubeclaw_broker::DelegationClaims::test_turn_cid()),
                agent_run: None,
                guard_hops: None,
                sub: Uuid::new_v4().to_string(),
                via: "capability:rag".into(),
                mode: kubeclaw_broker::DelegationMode::Turn,
                turn_id: Some("t".into()),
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
    let bad: Vec<(&str, Option<String>)> = vec![
        ("missing", None),
        ("garbage", Some("not-a-token".into())),
        ("forged", Some(forged)),
        ("expired", Some(expired)),
        ("wrong typ", Some(wrong_typ)),
        ("egress-report", Some(egress)),
        ("delegation", Some(delegation)),
    ];
    for (what, token) in bad {
        let headers: Vec<(&str, String)> = token.map(|t| (PEER_HEADER, t)).into_iter().collect();
        let (status, body) = t.peer_post(&headers, huge.clone()).await;
        assert_eq!(status, 401, "{what}: {body}");
        assert!(body.to_string().contains("invalid_token"), "{what}: {body}");
    }
}

#[tokio::test]
async fn the_peer_endpoint_answers_only_for_published_unexpired_entries_and_at_most_64_ids() {
    let _s = SERIAL.lock().await;
    let t = two(vec![]).await;
    let (published, sha) = t.plant(t.w.alice, 1).await.remove(0);
    let (unpublished, _) = t.plant_one(t.w.alice, "unpublished", false).await;
    // An entry that expired: registered with a deadline that has passed.
    let expired = {
        let (id, _) = t.plant_one(t.w.alice, "short-lived", true).await;
        // `plant_one` registers for five minutes; a second registration in a fresh slot with a 1 ms timeout stands in for the expiry.
        id
    };
    let short = Uuid::new_v4();
    let view = {
        let mut v = t.registry().get(published).unwrap().0;
        v.id = short;
        v
    };
    let Registered { guard, .. } = t
        .registry()
        .register_with(
            &SlotKey::new(CHAN, "gone-soon"),
            view,
            canonical_args(&json!({"to": "x"})),
            None,
            Duration::from_millis(1),
        )
        .unwrap();
    std::mem::forget(guard);
    t.registry().publish(short);
    tokio::time::timeout(Duration::from_secs(10), async {
        while t.registry().get(short).is_some() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the entry expired");
    let token = [(PEER_HEADER, t.peer_token())];
    let ask = |ids: Vec<Uuid>| json!({"ids": ids}).to_string().into_bytes();
    let (status, body) = t
        .peer_post(
            &token,
            ask(vec![published, unpublished, short, Uuid::new_v4()]),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let entries = body["entries"].as_object().unwrap();
    assert_eq!(
        entries.len(),
        1,
        "only the published, unexpired entry: {body}"
    );
    assert_eq!(
        entries[&published.to_string()]["canonical"]
            .as_str()
            .map(arguments_sha256),
        Some(sha)
    );
    assert_eq!(
        entries[&published.to_string()]["required"],
        json!(["capability:mail/send"])
    );
    // An id that was not asked about is not answered, even when this registry holds it.
    let (_, body) = t.peer_post(&token, ask(vec![unpublished])).await;
    assert_eq!(body["entries"], json!({}));
    let _ = expired;
    // The cap: 64 ids are answered, 65 are `400` in the gateway's error envelope.
    let ids = |n: usize| (0..n).map(|_| Uuid::new_v4()).collect::<Vec<_>>();
    let (status, _) = t.peer_post(&token, ask(ids(LIVE_FETCH_MAX_IDS))).await;
    assert_eq!(status, 200);
    let (status, body) = t.peer_post(&token, ask(ids(LIVE_FETCH_MAX_IDS + 1))).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(
        body["error"]["type"],
        json!("invalid_request_error"),
        "{body}"
    );
    assert!(
        body["error"]["message"].as_str().unwrap().contains("64"),
        "{body}"
    );
    // Not JSON, an unknown member and a non-uuid are `400` too.
    for bad in [
        b"nope".to_vec(),
        br#"{"ids":[],"x":1}"#.to_vec(),
        br#"{"ids":["a"]}"#.to_vec(),
    ] {
        let (status, _) = t.peer_post(&token, bad).await;
        assert_eq!(status, 400);
    }
}

#[tokio::test]
async fn the_peer_endpoint_is_not_behind_the_forward_layer() {
    let _s = SERIAL.lock().await;
    let t = two(vec![]).await;
    // A's gateway has a forwarder (active mode). A request carrying the guard header and a turn credential on the peer path is still
    // answered by the peer handler, and the forward layer made no owner lookup.
    let before = t.gw_lookups.count();
    let (status, body) = t
        .peer_post(
            &[
                (PEER_HEADER, t.peer_token()),
                (FORWARD_HEADER, Uuid::new_v4().to_string()),
                ("x-api-key", "a-turn-token".into()),
            ],
            json!({"ids": [Uuid::new_v4()]}).to_string().into_bytes(),
        )
        .await;
    assert_eq!(
        (status, body["entries"].clone()),
        (200, json!({})),
        "{body}"
    );
    assert_eq!(
        t.gw_lookups.count(),
        before,
        "the forward layer looked nothing up"
    );
}

#[tokio::test]
async fn single_mode_has_no_live_peer_and_the_registry_answers_alone() {
    let _s = SERIAL.lock().await;
    // A plain admin state has no live peer; the world's own admin listener (A) is such a state.
    let t = two(vec![marker_batch("c1"), common::done()]).await;
    let (run, id, sha) = start(&t.w, "c1").await;
    let (status, own) = get(&t.w, &format!("/v1/approvals/{id}")).await;
    assert_eq!(status, 200, "{own}");
    assert_eq!(
        own["arguments"]["to"],
        json!(MARKER),
        "the registry answered: {own}"
    );
    // A stored live row this process's registry does not hold is the stored object: no arguments, and nobody is asked.
    let (stray, _) = t.plant_one(t.w.alice, "stray", false).await;
    t.registry().take(stray);
    let (status, got) = get(&t.w, &format!("/v1/approvals/{stray}")).await;
    assert_eq!(status, 200, "{got}");
    assert!(got.get("arguments").is_none(), "{got}");
    assert_eq!(
        t.posts.load(Ordering::SeqCst),
        0,
        "nothing was asked of any peer"
    );
    assert_eq!(decide(&t.w, id, "deny", &sha).await.0, 200);
    finish(&t.w, run).await;
    // A gateway with no forwarder (single mode) has no such route: 404 even with a valid peer token, and nothing is read.
    let bare = GatewayState::try_new(
        t.w.pool.clone(),
        Arc::new(SqlPolicyEngine::new(t.w.pool.clone())),
        Some(t.ring.clone()),
        Arc::new(LiveTurns::default()),
        gateway_config(),
        "http://127.0.0.1:9",
    )
    .unwrap();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let app = router(Arc::new(bare));
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    for (token, body) in [
        (Some(t.peer_token()), json!({"ids": [stray]}).to_string()),
        (None, "x".repeat(200_000)),
    ] {
        let mut req = reqwest::Client::new()
            .post(format!("http://{addr}{LIVE_APPROVALS_PATH}"))
            .body(body);
        if let Some(token) = token {
            req = req.header(PEER_HEADER, token);
        }
        let r = req.send().await.unwrap();
        assert_eq!(r.status().as_u16(), 404);
        assert!(r.text().await.unwrap().contains("not_found"));
    }
    // Another method is 404 too in single mode (the route does not exist), and 405 once a forwarder makes it exist.
    let r = reqwest::Client::new()
        .get(format!("http://{addr}{LIVE_APPROVALS_PATH}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 404);
    assert!(r.text().await.unwrap().contains("not_found"));
    let r = reqwest::Client::new()
        .get(format!("http://{}{LIVE_APPROVALS_PATH}", t.gw))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 405);
}

// ---- the R8 carries ----

/// A pending row whose deadline passed and that nothing swept yet, for `principal`.
async fn stale_pending(pool: &PgPool, principal: PrincipalId, turn: &str) -> Uuid {
    let id = Uuid::new_v4();
    ar::insert(
        pool,
        &NewApproval {
            id,
            principal: principal.0,
            turn_id: turn.into(),
            channel_instance: CHAN.into(),
            conversation_ref: "stale".into(),
            tool: TOOL.into(),
            source: json!({"kind": "registry"}),
            reasons: json!([]),
            rewritten_by: None,
            arguments_sha256: "ab".repeat(32),
            rationale: None,
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
            required_resources: None,
            channel_code_hash: None,
            owner_subject: None,
        },
    )
    .await
    .unwrap();
    sqlx::query(
        "UPDATE approval_request SET expires_at = now() - interval '1 minute' WHERE id = $1",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
    id
}

fn ids_of(list: &Value) -> Vec<String> {
    list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn status_expired_lists_a_stale_pending_row_and_status_pending_does_not() {
    let w = world(vec![]).await;
    let id = stale_pending(&w.pool, w.alice, "t-stale").await.to_string();
    let op = admin_with(&w, "op", "read").await;
    for (what, path, token) in [
        ("owner list", "/v1/approvals", w.token.clone()),
        ("admin list", "/admin/approvals", op),
    ] {
        let (_, expired) = get_as(&w, &token, &format!("{path}?status=expired")).await;
        assert_eq!(ids_of(&expired), vec![id.clone()], "{what}");
        assert_eq!(expired["items"][0]["status"], json!("expired"), "{what}");
        let (_, pending) = get_as(&w, &token, &format!("{path}?status=pending")).await;
        assert!(ids_of(&pending).is_empty(), "{what}: {pending}");
    }
}

#[tokio::test]
async fn the_delegated_list_applies_the_same_status_predicates() {
    let w = world(vec![]).await;
    add_user(&w, "bob").await;
    let bob = common::http_login(w.addr, "bob", PASSWORD).await;
    dh::grant(&w.pool, "bob", "alice", &[Scope::ApprovalsRead], "alice").await;
    let id = stale_pending(&w.pool, w.alice, "t-stale").await.to_string();
    let (_, expired) = dh::get(w.addr, &bob, "/v1/delegated/approvals?status=expired").await;
    assert_eq!(ids_of(&expired), vec![id.clone()], "{expired}");
    let (_, pending) = dh::get(w.addr, &bob, "/v1/delegated/approvals?status=pending").await;
    assert!(ids_of(&pending).is_empty(), "{pending}");
}

// ---- the zombie gate ----

/// A turn world whose lease clock goes stale after `allowed` and whose self-stop timer never fires (a thawed process): its turn is not
/// admitted but nothing stops it, so its gate can read a decision.
async fn frozen_world(
    script: Vec<Vec<StreamEvent>>,
) -> (W, Arc<LeaseClock>, tokio::task::JoinHandle<()>) {
    let clock = Arc::new(LeaseClock::new(Duration::from_millis(300)));
    clock.disable_self_stop(true);
    let live = Arc::new(LiveTurns::with_lease_clock(clock.clone()));
    let w = world_live(script, Duration::from_secs(60), live).await;
    // Renewals are simulated until the test stops them (abort the handle): the turn reaches its prompt with a fresh clock, however
    // long that takes, and the clock goes stale 300 ms after the last renewal.
    let renewing = clock.clone();
    let keep = tokio::spawn(async move {
        loop {
            renewing.confirm(tokio::time::Instant::now());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    (w, clock, keep)
}

/// A zombie's turn ends with an error once its fence is noticed: only that it ends matters here.
async fn settle(run: Running) {
    let _ = tokio::time::timeout(HANG, run.handle)
        .await
        .expect("turn hung")
        .expect("the turn task did not panic");
}

async fn wait_stale(clock: &LeaseClock) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while clock.is_fresh() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the clock went stale");
}

async fn wait_not_run(pool: &PgPool) -> Vec<(String, String)> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let n = not_run_rows(pool).await;
            if !n.is_empty() {
                return n;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("no approved_not_run row")
}

async fn not_run_rows(pool: &PgPool) -> Vec<(String, String)> {
    sqlx::query_as("SELECT reason, via FROM authz_audit WHERE reason = 'approved_not_run'")
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_gate_that_reads_approved_on_a_turn_with_a_stale_lease_clock_does_not_run_the_tool() {
    let (w, clock, keep) = frozen_world(vec![marker_batch("c1"), common::done()]).await;
    let (run, id, sha) = start(&w, "c1").await;
    keep.abort();
    wait_stale(&clock).await;
    // A peer decides `approved` after this process lost its lease.
    assert_eq!(decide(&w, id, "approve", &sha).await.0, 200);
    settle(run).await;
    assert_eq!(sends(&w), 0, "the tool never ran");
    let notes = wait_not_run(&w.pool).await;
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(
        rows(&w.pool).await,
        vec![("approved".to_string(), Some("api".to_string()))],
        "the row keeps the decision"
    );
}

/// The same refusal when the approval is decided by another coordinator's admin listener (a peer), after this one's renewals stopped
/// (what a takeover looks like to the old owner: its lease clock goes stale).
#[tokio::test]
async fn a_gate_that_reads_a_peers_approval_after_its_renewals_stopped_does_not_run_the_tool() {
    let (w, clock, keep) = frozen_world(vec![marker_batch("c1"), common::done()]).await;
    let (run, id, sha) = start(&w, "c1").await;
    keep.abort();
    wait_stale(&clock).await;
    let other = peer(&w).await;
    assert_eq!(other.decide(id, "approve", &sha).await.0, 200);
    settle(run).await;
    assert_eq!(sends(&w), 0, "the tool never ran");
    let notes = wait_not_run(&w.pool).await;
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(rows(&w.pool).await.len(), 1);
}

#[tokio::test]
async fn an_admitted_turn_runs_an_approved_tool_as_before() {
    let w = world(vec![marker_batch("c1"), common::done()]).await;
    let (run, id, sha) = start(&w, "c1").await;
    assert_eq!(decide(&w, id, "approve", &sha).await.0, 200);
    finish(&w, run).await;
    assert_eq!(sends(&w), 1, "the tool ran");
    assert!(not_run_rows(&w.pool).await.is_empty());
}

#[tokio::test]
async fn admits_gate_is_false_for_a_fenced_an_unknown_and_a_stale_turn() {
    let live = Arc::new(LiveTurns::default());
    let g = live
        .register("t1", PrincipalId(Uuid::new_v4()), 0, 4)
        .unwrap();
    assert!(live.admits_gate("t1"));
    assert!(!live.admits_gate("never-registered"));
    assert!(live.fence_turn("t1"));
    assert!(!live.admits_gate("t1"), "fenced");
    drop(g);
    let stale = Arc::new(LiveTurns::with_lease_clock(Arc::new(LeaseClock::new(
        Duration::ZERO,
    ))));
    let _g = stale
        .register("t2", PrincipalId(Uuid::new_v4()), 0, 4)
        .unwrap();
    assert!(!stale.admits_gate("t2"), "stale lease clock");
}

// ---- approved_not_run names the surface that decided ----

/// The audit `via` of the `approved_not_run` row of an approved row decided as `resolution` (by the delegate user, when `delegated`),
/// whose gate was dropped unread. Also names the delegate user.
async fn via_after(resolution: &str, delegated: bool) -> (String, Uuid) {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let delegate = insert_user(&pool, "the-delegate").await.0;
    let id = Uuid::new_v4();
    let new = NewApproval {
        id,
        principal: Uuid::new_v4(),
        turn_id: "turn-1".into(),
        channel_instance: "chan-1".into(),
        conversation_ref: "conv-1".into(),
        tool: TOOL.into(),
        source: json!({"kind": "registry"}),
        reasons: json!([]),
        rewritten_by: None,
        arguments_sha256: "ab".repeat(32),
        rationale: None,
        expires_at: chrono::Utc::now() + chrono::Duration::minutes(2),
        required_resources: None,
        channel_code_hash: None,
        owner_subject: None,
    };
    let view = ApprovalView {
        announced: false,
        decided_by: None,
        started_via: None,
        parent_task: None,
        id,
        principal: PrincipalId(new.principal),
        state: ApprovalState::Pending,
        resolution: None,
        tool: TOOL.into(),
        source: new.source.clone(),
        reasons: json!([]),
        rewritten_by: None,
        arguments_sha256: new.arguments_sha256.clone(),
        turn_id: "turn-1".into(),
        channel_instance: "chan-1".into(),
        conversation_ref: "conv-1".into(),
        created_at: chrono::Utc::now(),
        expires_at: new.expires_at,
        decided_at: None,
        rationale: None,
        agent_run: None,
        parked: false,
    };
    let task = spawn_row_task(
        pool.clone(),
        new,
        view,
        TOOL.into(),
        Arc::new(TurnControl::default()),
    );
    task.inserted.await.unwrap().unwrap();
    sqlx::query(
        "UPDATE approval_request SET state = 'approved', resolution = $2, decided_by_delegate = $3, decided_at = now() WHERE id = $1",
    )
    .bind(id)
    .bind(resolution)
    .bind(delegated.then_some(delegate))
    .execute(&pool)
    .await
    .unwrap();
    drop(task.resolve);
    let via = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some((_, via)) = not_run_rows(&pool).await.into_iter().next() {
                return via;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("no approved_not_run row");
    (via, delegate)
}

#[tokio::test]
async fn approved_not_run_records_the_surface_that_decided() {
    assert_eq!(via_after("api", false).await.0, "api");
    assert_eq!(via_after("channel", false).await.0, "channel:chan-1");
    assert_eq!(
        via_after("admin", false).await.0,
        format!("admin:{}", Uuid::nil()),
        "the row does not name the operator"
    );
    let (via, delegate) = via_after("delegate", true).await;
    assert_eq!(via, format!("delegate:{delegate}"));
}

#[tokio::test]
async fn approved_not_run_with_an_unreadable_resolution_keeps_channel() {
    // A resolution that names no deciding surface (`timeout` on an approved row) keeps what the row said before: the channel.
    assert_eq!(via_after("timeout", false).await.0, "channel:chan-1");
}
