//! HA R10 task 4: a turn-scope `/mcp` cancel travels with the forward step to the turn's owner (and never broadcasts on `kc_mcp_cancel`),
//! task and service scope keep the R6 broadcast, and the R9 origin semantics hold for a forwarded or claimed turn: the owner writes the
//! frames on the session the turn arrived on, the forwarder keeps no stream state, a claimer streams no chunks and its End carries the
//! whole reply. Replicas are real gateways over one database; every wait is on an event or a deadline, never a bare sleep.
mod common;
#[path = "common/outbound_world.rs"]
mod outbound_world;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use common::forward_world::{new_turn_id, Replica, World};
use kubeclaw_broker::{DelegationClaims, DelegationMode, KeyRing};
use kubeclaw_coordinator::capability::{CallResult, CapabilityClient, McpTool};
use kubeclaw_coordinator::channel::outbound_route::StreamTarget;
use kubeclaw_coordinator::fake_sync::Gate;
use kubeclaw_coordinator::forward::{Forwarder, PgOwners};
use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::output_rules::OutputRules;
use kubeclaw_coordinator::turn::control::{Admission, Entered, Owner, TurnControl};
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_coordinator::turn::{OutboundRich, OutboundSink};
use kubeclaw_coordinator::{run_turn, FakeCapability};
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_proto::channel::coordinator_msg::Payload;
use kubeclaw_proto::channel::Features;
use kubeclaw_store::PrincipalId;
use outbound_world::{until, Attached, REF};
use serde_json::{json, Value};
use sqlx::postgres::PgListener;
use sqlx::PgPool;
use uuid::Uuid;

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const CANCELLED: &str = "the caller cancelled the call";
const LONG: Duration = Duration::from_secs(600);
const HANG: Duration = Duration::from_secs(30);

// ------------------------------------------------------------------------------------------------ cancel

/// A callee whose `tools/call` never answers; `dropped` flips when the call's future is dropped (it was cancelled).
#[derive(Default)]
struct Blocker {
    dialled: AtomicUsize,
    dropped: Arc<AtomicBool>,
}

struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl CapabilityClient for Blocker {
    async fn list_tools(&self, _endpoint: &str, _token: &str) -> anyhow::Result<Vec<McpTool>> {
        Ok(vec![McpTool {
            name: "lookup".into(),
            description: "lookup tool".into(),
            input_schema: json!({"type": "object"}),
            title: None,
            output_schema: None,
            annotations: None,
        }])
    }

    async fn call_tool(
        &self,
        _endpoint: &str,
        _token: &str,
        _tool: &str,
        _args: Value,
        _delegation: Option<&str>,
        _call: &kubeclaw_coordinator::CallContext,
    ) -> anyhow::Result<CallResult> {
        self.dialled.fetch_add(1, Ordering::SeqCst);
        let _flag = DropFlag(self.dropped.clone());
        std::future::pending::<()>().await;
        unreachable!()
    }
}

/// A replica of `w` whose gateway calls `callee`; `broadcast` is the active-mode cancel setting, `forward` builds the forwarder.
async fn replica(w: &World, callee: &Arc<Blocker>, broadcast: bool, forward: bool) -> Replica {
    let callee = callee.clone();
    w.replica_tuned(
        Uuid::new_v4(),
        Arc::new(LiveTurns::default()),
        None,
        None,
        forward,
        move |state| {
            let state = state
                .with_capabilities(callee)
                .with_mcp_deadline(Duration::from_secs(20))
                .with_cancel_broadcast(broadcast);
            state.set_output_rules(OutputRules::empty());
            state
        },
    )
    .await
}

/// A world where the user may call `rag` through `summarise`, plus a service principal and a task row for the other two scopes.
struct Scopes {
    w: World,
    service: Uuid,
    task: String,
}

async fn scopes() -> Scopes {
    use kubeclaw_test_support::fixtures::grant_role;
    let w = World::new().await;
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses) VALUES ('summarise', $1, 'http://summarise:8080/mcp', '{}', '{}', '{\"capabilities\": [\"rag\"]}'::jsonb)")
        .bind(format!("registry.example/summarise@sha256:{}", "0".repeat(64)))
        .execute(&w.pool)
        .await
        .unwrap();
    let user = w.user.to_string();
    grant_role(&w.pool, "user", &user, "capability:rag").await;
    grant_role(&w.pool, "channel_instance", "chan", "capability:rag").await;
    let service: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, kind) VALUES ('svc:summarise', 'service') RETURNING id"#,
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    grant_role(&w.pool, "user", &service.to_string(), "capability:rag").await;
    let task = common::create_task_row(
        &w.pool,
        PrincipalId(w.user),
        "chan",
        "conv",
        "summarise",
        "ext-1",
        None,
    )
    .await
    .id
    .0
    .to_string();
    Scopes { w, service, task }
}

impl Scopes {
    fn claims(&self, mode: DelegationMode, turn: Option<&str>) -> DelegationClaims {
        let (sub, turn_scoped) = match mode {
            DelegationMode::Service => (self.service, false),
            _ => (self.w.user, true),
        };
        DelegationClaims {
            tree: None,
            cid: (mode == DelegationMode::Turn).then(DelegationClaims::test_turn_cid),
            agent_run: None,
            guard_hops: None,
            sub: sub.to_string(),
            via: "capability:summarise".into(),
            mode,
            turn_id: turn.map(str::to_owned),
            channel_instance: turn_scoped.then(|| "chan".to_string()),
            conversation_ref: turn_scoped.then(|| "conv".to_string()),
            depth: 1,
            epoch: (mode != DelegationMode::Turn).then_some(0),
            task_id: (mode == DelegationMode::Task).then(|| self.task.clone()),
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
        }
    }

    fn turn_token(&self, turn: &str) -> String {
        let mut claims = self.claims(DelegationMode::Turn, Some(turn));
        claims.cid = Some(self.w.open_call_on_owner(turn));
        self.w.mint(&claims)
    }

    fn task_token(&self) -> String {
        self.w.mint(&self.claims(DelegationMode::Task, None))
    }

    fn service_token(&self) -> String {
        self.w.mint(&self.claims(DelegationMode::Service, None))
    }
}

async fn mcp_post(addr: std::net::SocketAddr, token: &str, body: Value) -> (u16, Value) {
    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/mcp"))
        .header("x-kubeclaw-delegation", token)
        .json(&body)
        .send()
        .await
        .unwrap();
    (
        resp.status().as_u16(),
        resp.json::<Value>().await.unwrap_or(Value::Null),
    )
}

async fn call(addr: std::net::SocketAddr, token: &str, id: i64) -> (u16, Value) {
    let body = json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": "rag__lookup", "arguments": {"q": 1}}});
    mcp_post(addr, token, body).await
}

async fn cancel(addr: std::net::SocketAddr, token: &str, id: i64) -> u16 {
    let body =
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": id}});
    mcp_post(addr, token, body).await.0
}

/// The `kc_mcp_cancel` payload of a call: the hex SHA-256 of its length-prefixed key fields (`gateway/inflight.rs::key_hash`).
fn hash_of(claims: &DelegationClaims, scope: &str, rpc_id: i64) -> String {
    use sha2::{Digest, Sha256};
    let depth = claims.depth.to_string();
    let rpc_id = rpc_id.to_string();
    let fields = [&claims.sub, &claims.via, scope, &depth, &rpc_id];
    let joined = fields
        .iter()
        .map(|f| format!("{}:{f}", f.len()))
        .collect::<Vec<_>>()
        .join("\x1f");
    Sha256::digest(joined.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

async fn cancel_listener(pool: &PgPool) -> PgListener {
    let mut l = PgListener::connect_with(pool).await.unwrap();
    l.listen("kc_mcp_cancel").await.unwrap();
    l
}

async fn next_payload(l: &mut PgListener) -> String {
    tokio::time::timeout(HANG, l.recv())
        .await
        .expect("a notify arrives")
        .unwrap()
        .payload()
        .to_owned()
}

/// Sends `control` on the cancel channel and returns what arrived before it: the control is committed after every notify the earlier
/// cancels had already sent, so it is the barrier that closes the observation.
async fn payloads_until_control(pool: &PgPool, l: &mut PgListener) -> Vec<String> {
    kubeclaw_store::signal::notify_pool(
        pool,
        kubeclaw_store::signal::Channel::McpCancel,
        "control",
    )
    .await;
    let mut seen = Vec::new();
    loop {
        let p = next_payload(l).await;
        if p == "control" {
            return seen;
        }
        seen.push(p);
    }
}

#[tokio::test]
async fn a_turn_scope_cancel_sent_to_b_cancels_the_call_running_on_a() {
    let _s = SERIAL.lock().await;
    let s = scopes().await;
    let (ca, cb) = (Arc::new(Blocker::default()), Arc::new(Blocker::default()));
    let a = replica(&s.w, &ca, true, true).await;
    let b = replica(&s.w, &cb, true, true).await;
    let turn = new_turn_id();
    let _live = s.w.own_turn(&a, &turn).await;
    let token = s.turn_token(&turn);
    // The call goes to B and is forwarded to A, where it parks in the capability stub.
    let call_via_b = tokio::spawn({
        let token = token.clone();
        async move { call(b.addr, &token, 41).await }
    });
    until("A dials the capability", || async {
        ca.dialled.load(Ordering::SeqCst) == 1
    })
    .await;
    // The cancel is posted to B too: the forward step carries it to A, which holds the call.
    assert_eq!(cancel(b.addr, &token, 41).await, 202);
    let (status, v) = call_via_b.await.unwrap();
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["result"]["isError"], json!(true), "{v}");
    assert_eq!(v["result"]["content"][0]["text"], json!(CANCELLED), "{v}");
    assert!(
        ca.dropped.load(Ordering::SeqCst),
        "A's call future was dropped"
    );
    assert_eq!(cb.dialled.load(Ordering::SeqCst), 0, "B never dialled");
}

#[tokio::test]
async fn a_turn_scope_cancel_that_misses_never_broadcasts() {
    let _s = SERIAL.lock().await;
    let s = scopes().await;
    let a = replica(&s.w, &Arc::new(Blocker::default()), true, true).await;
    let turn = new_turn_id();
    let _live = s.w.own_turn(&a, &turn).await;
    let mut l = cancel_listener(&s.w.pool).await;
    assert_eq!(cancel(a.addr, &s.turn_token(&turn), 9).await, 202);
    // A positive control on the same channel: a service-scope miss does broadcast, and its notify is the only one before the barrier.
    assert_eq!(cancel(a.addr, &s.service_token(), 9).await, 202);
    // The turn's cancel was handled first, so a notify of it would be the first one the listener hears.
    let service = hash_of(&s.claims(DelegationMode::Service, None), "service", 9);
    assert_eq!(next_payload(&mut l).await, service);
    assert!(
        payloads_until_control(&s.w.pool, &mut l).await.is_empty(),
        "the turn-scope miss sent nothing"
    );
}

#[tokio::test]
async fn a_task_scope_cancel_that_misses_still_broadcasts_once() {
    let _s = SERIAL.lock().await;
    let s = scopes().await;
    let a = replica(&s.w, &Arc::new(Blocker::default()), true, true).await;
    let mut l = cancel_listener(&s.w.pool).await;
    assert_eq!(cancel(a.addr, &s.task_token(), 9).await, 202);
    let scope = format!("task:{}", s.task);
    let expected = hash_of(&s.claims(DelegationMode::Task, None), &scope, 9);
    assert_eq!(next_payload(&mut l).await, expected);
    assert!(
        payloads_until_control(&s.w.pool, &mut l).await.is_empty(),
        "exactly one notify"
    );
}

#[tokio::test]
async fn a_service_scope_cancel_that_misses_still_broadcasts_once() {
    let _s = SERIAL.lock().await;
    let s = scopes().await;
    let a = replica(&s.w, &Arc::new(Blocker::default()), true, true).await;
    let mut l = cancel_listener(&s.w.pool).await;
    assert_eq!(cancel(a.addr, &s.service_token(), 9).await, 202);
    let expected = hash_of(&s.claims(DelegationMode::Service, None), "service", 9);
    assert_eq!(next_payload(&mut l).await, expected);
    assert!(
        payloads_until_control(&s.w.pool, &mut l).await.is_empty(),
        "exactly one notify"
    );
}

#[tokio::test]
async fn a_single_mode_cancel_is_unchanged() {
    let _s = SERIAL.lock().await;
    let s = scopes().await;
    // Single mode: no cancel broadcast and no forwarder.
    let callee = Arc::new(Blocker::default());
    let a = replica(&s.w, &callee, false, false).await;
    let turn = new_turn_id();
    let _live = s.w.own_turn(&a, &turn).await;
    let token = s.turn_token(&turn);
    // A turn-scope cancel still ends a local call.
    let local = tokio::spawn({
        let token = token.clone();
        async move { call(a.addr, &token, 3).await }
    });
    until("the call is dialled", || async {
        callee.dialled.load(Ordering::SeqCst) == 1
    })
    .await;
    assert_eq!(cancel(a.addr, &token, 3).await, 202);
    let (status, v) = local.await.unwrap();
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["result"]["content"][0]["text"], json!(CANCELLED), "{v}");
    // A miss of any scope sends nothing.
    let mut l = cancel_listener(&s.w.pool).await;
    for token in [token, s.task_token(), s.service_token()] {
        assert_eq!(cancel(a.addr, &token, 9).await, 202);
    }
    assert!(
        payloads_until_control(&s.w.pool, &mut l).await.is_empty(),
        "no notify for any scope"
    );
}

// ------------------------------------------------------------------------------------------------ frames

/// Two replicas with real outboxes and gateways over one database, alice's inbound turn running on A (blocked inside `outer__run`),
/// a session S1 on A that the turn arrived on and a newer session S2 on B.
struct Frames {
    w: outbound_world::World,
    gw_b: std::net::SocketAddr,
    ring: KeyRing,
    alice: PrincipalId,
    turn: String,
    s1: Attached,
    s2: Attached,
    gate: Arc<Gate>,
    /// The live turns of replica A, where the turn runs.
    live: Arc<LiveTurns>,
    handle: tokio::task::JoinHandle<anyhow::Result<kubeclaw_coordinator::RouteOutcome>>,
    _keep: Vec<Arc<dyn std::any::Any + Send + Sync>>,
}

fn approvals() -> Features {
    Features {
        streaming: true,
        approvals: true,
        ..Features::default()
    }
}

fn streaming() -> Features {
    Features {
        streaming: true,
        ..Features::default()
    }
}

fn gateway_state(pool: &PgPool, ring: &KeyRing, live: Arc<LiveTurns>) -> GatewayState {
    GatewayState::try_new(
        pool.clone(),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        Some(ring.clone()),
        live,
        GatewayConfig::from_lookup(|_| None).unwrap(),
        "http://127.0.0.1:1",
    )
    .unwrap()
}

/// Serves `state` on loopback and points the replica's registry row at it.
async fn serve(pool: &PgPool, id: Uuid, state: GatewayState) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    sqlx::query(
        "UPDATE coordinator_instance SET pod_ip = '127.0.0.1', gateway_port = $2, admin_port = $2 WHERE id = $1",
    )
    .bind(id)
    .bind(i32::from(addr.port()))
    .execute(pool)
    .await
    .unwrap();
    let app = router(Arc::new(state));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

async fn frames() -> Frames {
    use common::{grant_both, insert_user, seed_capability, seed_capability_with_uses, tool};
    let w = outbound_world::world(2, LONG).await;
    let (a, b) = (&w.replicas[0], &w.replicas[1]);
    let pool = w.pool.clone();
    // A verified channel: an unverified one has a ceiling that refuses the tools.
    sqlx::query("UPDATE channel_manifest SET verification = 'oidc_jwt' WHERE type = 'c1-type'")
        .execute(&pool)
        .await
        .unwrap();
    let alice = insert_user(&pool, "alice").await;
    seed_capability(&pool, "mail", "http://mail.test/mcp", &[]).await;
    sqlx::query(
        "UPDATE capability_manifest SET approval_tools = '[\"send\"]'::jsonb WHERE name = 'mail'",
    )
    .execute(&pool)
    .await
    .unwrap();
    seed_capability_with_uses(
        &pool,
        "outer",
        "http://outer.test/mcp",
        json!({"capabilities": ["mail"]}),
    )
    .await;
    for cap in ["capability:outer", "capability:mail"] {
        grant_both(&pool, &alice, "c1", cap).await;
    }
    let text = |t: &str| CallResult {
        content: json!([{"type": "text", "text": t}]),
        is_error: false,
        structured_content: None,
    };
    let gate = Arc::new(Gate::new());
    let cap = Arc::new(
        FakeCapability::new(
            vec![tool("send"), tool("run")],
            [
                ("send".to_string(), text("sent")),
                ("run".to_string(), text("done")),
            ]
            .into(),
        )
        .with_wait_for("run", gate.clone()),
    );
    let llm = Arc::new(FakeLlm::scripted(vec![
        vec![
            StreamEvent::ToolCall {
                id: "c1".into(),
                name: "outer__run".into(),
                arguments: json!({}),
            },
            StreamEvent::End {
                stop_reason: "tool_use".into(),
            },
        ],
        common::done(),
    ]));
    let sink: Arc<dyn OutboundSink> = a.sink.clone();
    let mut deps = common::rich_deps(pool.clone(), llm, cap.clone(), sink);
    let turns = Arc::new(
        TurnControl::default()
            .with_approval_timeout(Duration::from_secs(60))
            .with_approval_max_args_bytes(
                kubeclaw_coordinator::turn::approval::DEFAULT_APPROVAL_MAX_ARGS_BYTES,
            ),
    );
    deps.turn_control = turns.clone();
    // The turn row names A as its owner, so the turn's writes carry A's id as their fence.
    deps.background = Arc::new(
        kubeclaw_coordinator::task::background::BackgroundJobs::new(
            kubeclaw_coordinator::config::BackgroundConfig::default(),
        )
        .with_instance_id(a.id),
    );
    let deps = Arc::new(deps);
    let ring = deps.keyring.clone().expect("rich deps carry a key ring");
    // A's gateway: the nested approver is the turn's own gate. B's gateway only forwards.
    let state_a =
        gateway_state(&pool, &ring, deps.live_turns.clone()).with_capabilities(cap.clone());
    state_a.set_activity(turns.activity().clone());
    state_a.set_output_rules(OutputRules::empty());
    let launcher = common::wire_approver(&state_a, deps.clone());
    let owners = Arc::new(PgOwners(pool.clone()));
    state_a.set_forwarder(Forwarder::new(owners.clone(), a.id, Duration::from_secs(2)));
    serve(&pool, a.id, state_a).await;
    let state_b = gateway_state(&pool, &ring, Arc::new(LiveTurns::default()));
    state_b.set_output_rules(OutputRules::empty());
    state_b.set_forwarder(Forwarder::new(owners, b.id, Duration::from_secs(2)));
    let gw_b = serve(&pool, b.id, state_b).await;
    // S1 (approvals) is on A where the message arrived; S2, newer, is B's and the instance's current session.
    let s1 = a.attach("c1", approvals()).await;
    let s2 = b.attach("c1", streaming()).await;
    let mut ctx = common::turn_ctx(&pool, alice, "c1", REF).await;
    ctx.native_identity = Some("alice-native".to_string());
    let turn = ctx.turn_id.0.clone();
    sqlx::query(
        "INSERT INTO turn (id, kind, channel_instance_id, conversation_ref, principal_id, state, owner_instance, lease_until) \
         VALUES ($1::uuid, 'inbound', 'c1', $2, $3, 'running', $4, now() + interval '1 minute')",
    )
    .bind(&turn)
    .bind(REF)
    .bind(alice.0)
    .bind(a.id)
    .execute(&pool)
    .await
    .unwrap();
    a.sink.bind_turn(&turn, "c1");
    a.sink.pin_turn(&turn, s1.local);
    let slot = match deps.turn_control.enter(
        aw_key(),
        Admission {
            turn_id: turn.clone(),
            owner: Owner::new(alice, "alice-native"),
            idempotency_key: None,
        },
    ) {
        Entered::Running(g) => g,
        _ => panic!("the conversation was expected to be idle"),
    };
    let run_deps = deps.clone();
    let mut handle = tokio::spawn(async move {
        let _slot = slot;
        run_turn(&run_deps, ctx, Some("go".into()), Vec::new()).await
    });
    tokio::time::timeout(HANG, async {
        while !cap.calls().iter().any(|(_, _, t)| t == "run") {
            if handle.is_finished() {
                let ended = (&mut handle).await;
                panic!("the turn ended before calling outer__run: {ended:?}");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the turn never called outer__run");
    Frames {
        w,
        gw_b,
        ring,
        alice,
        turn,
        s1,
        s2,
        gate,
        live: deps.live_turns.clone(),
        handle,
        _keep: vec![launcher, deps],
    }
}

fn aw_key() -> kubeclaw_coordinator::turn::control::SlotKey {
    kubeclaw_coordinator::turn::control::SlotKey::new("c1", REF)
}

impl Frames {
    fn token(&self) -> String {
        let mut claims = DelegationClaims {
            tree: None,
            cid: Some(DelegationClaims::test_turn_cid()),
            agent_run: None,
            guard_hops: None,
            sub: self.alice.0.to_string(),
            via: "capability:outer".into(),
            mode: DelegationMode::Turn,
            turn_id: Some(self.turn.clone()),
            channel_instance: Some("c1".into()),
            conversation_ref: Some(REF.into()),
            depth: 1,
            epoch: None,
            task_id: None,
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
        };
        common::bind_call(&self.live, &mut claims);
        self.ring
            .mint_delegation(&claims, Duration::from_secs(120))
            .unwrap()
    }

    /// Ends the turn: the capability call returns and the model's script finishes.
    async fn finish(self) {
        self.gate.open();
        tokio::time::timeout(HANG, self.handle)
            .await
            .expect("turn hung")
            .unwrap()
            .expect("run_turn");
    }
}

/// What `session` has received so far, as messages.
fn messages(session: &mut Attached) -> Vec<kubeclaw_proto::channel::CoordinatorMsg> {
    let mut out = Vec::new();
    while let Ok(m) = session.rx.try_recv() {
        out.push(m.expect("no stream error"));
    }
    out
}

fn labels(msgs: &[kubeclaw_proto::channel::CoordinatorMsg]) -> Vec<String> {
    msgs.iter().map(outbound_world::label).collect()
}

async fn outbox_rows(pool: &PgPool, turn: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM channel_outbound WHERE turn_id = $1")
        .bind(turn)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_forwarded_calls_frames_are_emitted_by_the_owner_on_the_turns_origin_session() {
    let _s = SERIAL.lock().await;
    let mut f = frames().await;
    let (a, b) = (&f.w.replicas[0], &f.w.replicas[1]);
    // A nested gated call arrives at B and is forwarded to A, the turn's owner; its approval prompt is A's frame.
    let token = f.token();
    let gw_b = f.gw_b;
    let nested = tokio::spawn(async move {
        let body = json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "mail__send", "arguments": {"to": "x"}}});
        mcp_post(gw_b, &token, body).await
    });
    let mut at_s1 = Vec::new();
    until("S1 receives the approval request", || {
        at_s1.extend(labels(&messages(&mut f.s1)));
        let seen = at_s1.iter().any(|l| l == "approval_request");
        async move { seen }
    })
    .await;
    // The row carries the origin session of the turn's Start (migration 0118), written once and by the owner.
    let origins: Vec<Option<Uuid>> = sqlx::query_scalar(
        "SELECT origin_session FROM channel_outbound WHERE kind = 'approval_request' ORDER BY id",
    )
    .fetch_all(&f.w.pool)
    .await
    .unwrap();
    assert_eq!(origins, vec![a.active.origin_of(Some(f.s1.local))]);
    assert!(origins[0].is_some());
    // B drains too: nothing of this turn is for the newer session on B.
    assert_eq!(b.active.drain("c1").await.sent, 0);
    assert!(
        !labels(&messages(&mut f.s2))
            .iter()
            .any(|l| l == "approval_request"),
        "S2 never saw the prompt"
    );
    nested.abort();
    let _ = nested.await;
    f.finish().await;
}

#[tokio::test]
async fn forwarding_creates_no_stream_state_on_the_forwarder() {
    let _s = SERIAL.lock().await;
    let mut f = frames().await;
    let (a, b) = (&f.w.replicas[0], &f.w.replicas[1]);
    // The turn's Start went out on S1 from A's drain; A streams.
    until("A's Start reached S1", || {
        let seen = labels(&messages(&mut f.s1)).contains(&format!("start:{}", f.turn));
        async move { seen }
    })
    .await;
    assert_eq!(
        a.active.streams.target(&f.turn),
        StreamTarget::Route(Some(f.s1.local))
    );
    let rows_before = outbox_rows(&f.w.pool, &f.turn).await;
    // A forwarded call completes through B.
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}});
    let (status, v) = mcp_post(f.gw_b, &f.token(), body).await;
    assert_eq!(status, 200, "{v}");
    assert!(v["result"]["tools"].is_array(), "{v}");
    // B kept nothing for the turn: its stream state is Drop and it wrote no row.
    assert_eq!(b.active.streams.target(&f.turn), StreamTarget::Drop);
    assert_eq!(
        outbox_rows(&f.w.pool, &f.turn).await,
        rows_before,
        "the forwarded call wrote no outbox row"
    );
    // Chunks for the turn are sent by A alone, on the session its Start went to.
    a.sink.send_chunk(&f.turn, "hello").await.unwrap();
    b.sink.send_chunk(&f.turn, "ignored").await.unwrap();
    assert_eq!(
        labels(&messages(&mut f.s1)),
        vec![format!("chunk:{}", f.turn)]
    );
    assert_eq!(b.active.drain("c1").await.sent, 0);
    assert!(messages(&mut f.s2).is_empty());
    f.finish().await;
}

#[tokio::test]
async fn a_claimer_turn_streams_no_chunks_and_its_end_carries_the_full_text() {
    let _s = SERIAL.lock().await;
    let w = outbound_world::world(2, LONG).await;
    let (a, b) = (&w.replicas[0], &w.replicas[1]);
    let mut s2 = b.attach("c1", streaming()).await;
    // The first owner (A) wrote the turn's Start and is gone; B claims the turn and runs it: B never sent this Start.
    let turn = new_turn_id();
    a.sink.bind_turn(&turn, "c1");
    a.sink.send_start(&turn, REF).await.unwrap();
    b.sink.bind_turn(&turn, "c1");
    assert_eq!(
        b.active.drain("c1").await.sent,
        1,
        "the Start reaches S2 from B's drain"
    );
    // That drain is not a Start B sent for its own registered turn: B streams nothing.
    assert_eq!(b.active.streams.target(&turn), StreamTarget::Drop);
    b.sink.send_chunk(&turn, "par").await.unwrap();
    b.sink.send_chunk(&turn, "tial").await.unwrap();
    let full = "the whole reply";
    b.sink
        .send_end(&turn, full, None, OutboundRich::default())
        .await
        .unwrap();
    b.active.drain("c1").await;
    let got = messages(&mut s2);
    assert_eq!(
        labels(&got),
        vec![format!("start:{turn}"), format!("end:{turn}")]
    );
    let Some(Payload::OutboundEnd(end)) = got[1].payload.clone() else {
        panic!("the second frame is the End");
    };
    assert_eq!(end.text, full, "the End carries the whole reply");
    let ends: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM channel_outbound WHERE turn_id = $1 AND kind = 'end'",
    )
    .bind(&turn)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert!(ends <= 1, "at most one End row, never one per chunk");
}
