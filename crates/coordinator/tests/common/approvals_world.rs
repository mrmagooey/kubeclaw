//! A gated-turn world shared by the user and admin approvals API tests: alice on `chan-1` with capability `mail` whose `send`
//! is approval-gated, her sink recording `ApprovalRequest` frames, and the admin API served over the turns' own `TurnControl`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::{grant_both, insert_channel, insert_user, rich_deps, turn_ctx};
use kubeclaw_broker::shutdown::{Shutdown, Trigger};
use kubeclaw_coordinator::admin::AdminState;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::signal_bus::SignalBus;
use kubeclaw_coordinator::turn::approval::DEFAULT_APPROVAL_MAX_ARGS_BYTES;
use kubeclaw_coordinator::turn::approval_wait::ApprovalWaits;
use kubeclaw_coordinator::turn::control::{Admission, Entered, Owner, SlotKey, TurnControl};
use kubeclaw_coordinator::turn::{OutboundRich, TurnKind};
use kubeclaw_coordinator::{
    run_turn, CallResult, FakeCapability, McpTool, OutboundSink, RouteOutcome, TurnDeps,
};
use kubeclaw_proto::channel::{ApprovalRequest, ApprovalResolved};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

pub const HANG: Duration = Duration::from_secs(30);
pub const CHAN: &str = "chan-1";
pub const NATIVE: &str = "alice-native";
pub const PASSWORD: &str = "correct horse battery";

/// A sink for a session that declared `Features.approvals`: frames are recorded, text prompts never arrive.
#[derive(Default)]
pub struct Sink {
    pub requests: Mutex<Vec<ApprovalRequest>>,
}

#[async_trait::async_trait]
impl OutboundSink for Sink {
    fn bind_turn(&self, _t: &str, _i: &str) {}
    async fn send_start(&self, _t: &str, _c: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_chunk(&self, _t: &str, _d: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_end(
        &self,
        _t: &str,
        _text: &str,
        _e: Option<String>,
        _r: OutboundRich,
    ) -> anyhow::Result<RouteOutcome> {
        Ok(RouteOutcome::Delivered)
    }
    async fn send_ephemeral_reply(
        &self,
        _running: &str,
        _fresh: &str,
        _conv: &str,
        _text: &str,
    ) -> RouteOutcome {
        RouteOutcome::Delivered
    }
    fn approvals_enabled(&self, _running: &str) -> bool {
        true
    }
    async fn send_approval_request(
        &self,
        _running: &str,
        _fresh: &str,
        msg: ApprovalRequest,
    ) -> RouteOutcome {
        self.requests.lock().unwrap().push(msg);
        RouteOutcome::Delivered
    }
    async fn send_approval_resolved(&self, _running: &str, _msg: ApprovalResolved) {}
}

/// How the owner's control is wired: the poll of its approval waiters and whether it listens on the database's `kc_approval` channel
/// through a signal bus (as the process does) or runs on its poll alone (every notification dropped).
#[derive(Clone, Copy)]
pub struct Wiring {
    pub poll: Duration,
    pub bus: bool,
}

/// What [`world_wired`] built next to the world; dropping it stops the bus.
pub struct Wired {
    pub waits: Arc<ApprovalWaits>,
    pub bus: Option<Arc<SignalBus>>,
    _trigger: Trigger,
}

pub struct W {
    pub wired: Option<Wired>,
    pub pool: PgPool,
    pub _g: kubeclaw_test_support::Guard,
    pub alice: PrincipalId,
    pub sink: Arc<Sink>,
    pub cap: Arc<FakeCapability>,
    pub llm: Arc<FakeLlm>,
    pub deps: Arc<TurnDeps>,
    pub addr: std::net::SocketAddr,
    pub http: reqwest::Client,
    /// Alice's session token.
    pub token: String,
}

pub fn send_args() -> Value {
    json!({"to": "a", "body": "é"})
}

pub fn call(id: &str) -> StreamEvent {
    StreamEvent::ToolCall {
        id: id.into(),
        name: "mail__send".into(),
        arguments: send_args(),
    }
}

pub fn batch(id: &str) -> Vec<StreamEvent> {
    vec![
        call(id),
        StreamEvent::End {
            stop_reason: "tool_use".into(),
        },
    ]
}

/// `call`, carrying the model's `kubeclaw_rationale` beside the real arguments.
pub fn call_why(id: &str, why: &str) -> StreamEvent {
    let mut args = send_args();
    args["kubeclaw_rationale"] = json!(why);
    StreamEvent::ToolCall {
        id: id.into(),
        name: "mail__send".into(),
        arguments: args,
    }
}

pub fn batch_why(id: &str, why: &str) -> Vec<StreamEvent> {
    vec![
        call_why(id, why),
        StreamEvent::End {
            stop_reason: "tool_use".into(),
        },
    ]
}

pub async fn seed_password(pool: &PgPool, user: PrincipalId) {
    use argon2::password_hash::rand_core::OsRng;
    use argon2::password_hash::{PasswordHasher, SaltString};
    let salt = SaltString::generate(&mut OsRng);
    let hash = argon2::Argon2::default()
        .hash_password(PASSWORD.as_bytes(), &salt)
        .unwrap()
        .to_string();
    sqlx::query(r#"UPDATE "user" SET password_hash = $1 WHERE id = $2"#)
        .bind(hash)
        .bind(user.0)
        .execute(pool)
        .await
        .unwrap();
}

/// alice on `chan-1` with capability `mail` whose `send` is approval-gated; the admin API served over the turns' own
/// `TurnControl`.
pub async fn world_with(
    script: Vec<Vec<StreamEvent>>,
    timeout: Duration,
    tune: impl FnOnce(AdminState) -> AdminState,
) -> W {
    build(script, timeout, tune, None, None, None).await
}

/// Makes the turn's outbound sink from the world's database (its pool and url), in place of the recording [`Sink`] (which `W::sink` then
/// still names but nothing calls).
pub type OutboundHook = Box<
    dyn FnOnce(
        PgPool,
        String,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Arc<dyn OutboundSink>>>>,
>;

/// [`world`] whose turns deliver through the sink `hook` builds.
pub async fn world_outbound(
    script: Vec<Vec<StreamEvent>>,
    timeout: Duration,
    hook: OutboundHook,
) -> W {
    build(script, timeout, |s| s, None, Some(hook), None).await
}

/// [`world_with`] whose control is wired like a process's: its approval waiters have `wiring.poll` and, with `wiring.bus`, a signal bus
/// on the database's LISTEN connection.
pub async fn world_wired(script: Vec<Vec<StreamEvent>>, timeout: Duration, wiring: Wiring) -> W {
    build(script, timeout, |s| s, Some(wiring), None, None).await
}

/// [`world`] whose turns are registered in `live` (a lease clock a test controls, a second replica's registry).
pub async fn world_live(
    script: Vec<Vec<StreamEvent>>,
    timeout: Duration,
    live: Arc<kubeclaw_coordinator::turn::live::LiveTurns>,
) -> W {
    build(script, timeout, |s| s, None, None, Some(live)).await
}

async fn build(
    script: Vec<Vec<StreamEvent>>,
    timeout: Duration,
    tune: impl FnOnce(AdminState) -> AdminState,
    wiring: Option<Wiring>,
    hook: Option<OutboundHook>,
    live: Option<Arc<kubeclaw_coordinator::turn::live::LiveTurns>>,
) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    seed_password(&pool, alice).await;
    insert_channel(&pool, CHAN).await;
    super::seed_capability(&pool, "mail", "http://mail.test/mcp", &[]).await;
    sqlx::query(
        "UPDATE capability_manifest SET approval_tools = '[\"send\"]'::jsonb WHERE name = 'mail'",
    )
    .execute(&pool)
    .await
    .unwrap();
    grant_both(&pool, &alice, CHAN, "capability:mail").await;
    let mut results = HashMap::new();
    results.insert(
        "send".to_string(),
        CallResult {
            content: json!([{"type": "text", "text": "mail-sent"}]),
            is_error: false,
            structured_content: None,
        },
    );
    let send = McpTool {
        name: "send".into(),
        description: "d".into(),
        input_schema: json!({"type": "object", "required": ["to"], "properties": {"to": {"type": "string"}}}),
        title: None,
        output_schema: None,
        annotations: None,
    };
    let cap = Arc::new(FakeCapability::new(vec![send], results));
    let sink = Arc::new(Sink::default());
    let llm = Arc::new(FakeLlm::scripted(script));
    let outbound: Arc<dyn OutboundSink> = match hook {
        Some(hook) => hook(pool.clone(), g.url().to_string()).await,
        None => sink.clone(),
    };
    let mut d = rich_deps(pool.clone(), llm.clone(), cap.clone(), outbound);
    if let Some(live) = live {
        d.live_turns = live;
    }
    let mut control = TurnControl::default()
        .with_approval_timeout(timeout)
        .with_approval_max_args_bytes(DEFAULT_APPROVAL_MAX_ARGS_BYTES);
    let wired = match wiring {
        Some(wiring) => {
            let (trigger, shutdown) = Shutdown::channel();
            let bus = wiring.bus.then(|| {
                let bus = SignalBus::new();
                bus.spawn(g.url().to_string(), shutdown.clone());
                bus
            });
            if let Some(bus) = &bus {
                tokio::time::timeout(HANG, async {
                    while !bus.connected() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("the bus connects");
            }
            let waits = match &bus {
                Some(bus) => ApprovalWaits::new(pool.clone(), bus, wiring.poll, shutdown),
                None => ApprovalWaits::poll_only(pool.clone(), wiring.poll),
            };
            control = control.with_approval_waits(waits.clone());
            Some(Wired {
                waits,
                bus,
                _trigger: trigger,
            })
        }
        None => None,
    };
    let turns = Arc::new(control);
    d.turn_control = turns.clone();
    let addr = super::spawn_admin_server_tuned(pool.clone(), turns, tune).await;
    let token = super::http_login(addr, "alice", PASSWORD).await;
    W {
        wired,
        pool,
        _g: g,
        alice,
        sink,
        cap,
        llm,
        deps: Arc::new(d),
        addr,
        http: reqwest::Client::new(),
        token,
    }
}

pub async fn world(script: Vec<Vec<StreamEvent>>) -> W {
    world_with(script, Duration::from_secs(60), |s| s).await
}

pub fn key(conv: &str) -> SlotKey {
    SlotKey::new(CHAN, conv)
}

pub struct Running {
    pub handle: tokio::task::JoinHandle<anyhow::Result<RouteOutcome>>,
    pub conv: String,
}

/// Admits and spawns one inbound turn in conversation `conv`.
pub async fn spawn_turn(w: &W, conv: &str) -> Running {
    let mut ctx = turn_ctx(&w.pool, w.alice, CHAN, conv).await;
    ctx.kind = TurnKind::Inbound;
    ctx.native_identity = Some(NATIVE.to_string());
    let slot = match w.deps.turn_control.enter(
        key(conv),
        Admission {
            turn_id: ctx.turn_id.0.clone(),
            owner: Owner::new(w.alice, NATIVE),
            idempotency_key: None,
        },
    ) {
        Entered::Running(g) => g,
        _ => panic!("the conversation was expected to be idle"),
    };
    let deps = w.deps.clone();
    let handle = tokio::spawn(async move {
        let _slot = slot;
        run_turn(&deps, ctx, Some("go".into()), Vec::new()).await
    });
    Running {
        handle,
        conv: conv.to_string(),
    }
}

pub async fn finish(w: &W, r: Running) {
    tokio::time::timeout(HANG, r.handle)
        .await
        .expect("turn hung")
        .unwrap()
        .expect("run_turn");
    assert!(
        !w.deps.turn_control.approvals().pending(&key(&r.conv)),
        "no pending approval may outlive its turn"
    );
}

/// A pending approval of `w`'s next turn: `(turn, id, arguments_sha256)`, once published to the API.
pub async fn start(w: &W, conv: &str) -> (Running, Uuid, String) {
    let n = w.sink.requests.lock().unwrap().len();
    let r = spawn_turn(w, conv).await;
    let req = tokio::time::timeout(HANG, async {
        loop {
            if let Some(r) = w.sink.requests.lock().unwrap().get(n) {
                return r.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("approval frame never arrived");
    let approval = req.approval.unwrap();
    let id = Uuid::parse_str(&approval.id).unwrap();
    tokio::time::timeout(HANG, async {
        while w.deps.turn_control.approvals().get(id).is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the approval was never published");
    (r, id, approval.arguments_sha256)
}

pub fn url(w: &W, path: &str) -> String {
    format!("http://{}{}", w.addr, path)
}

/// `GET path` with `bearer` on the admin listener at `addr` (for worlds that are not an approvals [`W`]).
pub async fn get_as_addr(
    http: &reqwest::Client,
    addr: std::net::SocketAddr,
    bearer: &str,
    path: &str,
) -> (u16, Value) {
    let r = http
        .get(format!("http://{addr}{path}"))
        .bearer_auth(bearer)
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

pub async fn get_as(w: &W, bearer: &str, path: &str) -> (u16, Value) {
    get_as_addr(&w.http, w.addr, bearer, path).await
}

pub async fn get(w: &W, path: &str) -> (u16, Value) {
    get_as(w, &w.token, path).await
}

/// `POST /v1/approvals/:id/decision` with `bearer` on the admin listener at `addr`.
pub async fn decide_as_addr(
    http: &reqwest::Client,
    addr: std::net::SocketAddr,
    bearer: &str,
    id: impl std::fmt::Display,
    decision: &str,
    sha: &str,
) -> (u16, Value) {
    let r = http
        .post(format!("http://{addr}/v1/approvals/{id}/decision"))
        .bearer_auth(bearer)
        .json(&json!({"decision": decision, "arguments_sha256": sha}))
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

pub async fn decide_as(
    w: &W,
    bearer: &str,
    id: impl std::fmt::Display,
    decision: &str,
    sha: &str,
) -> (u16, Value) {
    decide_as_addr(&w.http, w.addr, bearer, id, decision, sha).await
}

pub async fn decide(w: &W, id: Uuid, decision: &str, sha: &str) -> (u16, Value) {
    decide_as(w, &w.token, id, decision, sha).await
}

pub fn sends(w: &W) -> usize {
    w.cap.calls().iter().filter(|(_, _, t)| t == "send").count()
}

pub async fn rows(pool: &PgPool) -> Vec<(String, Option<String>)> {
    sqlx::query_as("SELECT state, resolution FROM approval_request ORDER BY created_at")
        .fetch_all(pool)
        .await
        .unwrap()
}

pub async fn audit(pool: &PgPool) -> Vec<(String, Option<String>)> {
    sqlx::query_as(
        "SELECT reason, via FROM authz_audit WHERE resource LIKE 'approval:%' ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Waits (bounded) until the first stored approval has left `pending`.
pub async fn settled_rows(pool: &PgPool) -> Vec<(String, Option<String>)> {
    tokio::time::timeout(HANG, async {
        loop {
            let r = rows(pool).await;
            if !r.is_empty() && r.iter().all(|(s, _)| s != "pending") {
                return r;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the approval row stayed pending")
}

/// Creates an API key for alice through her session; `(id, plaintext)`.
pub async fn mint_key(w: &W, name: &str, approvals: bool) -> (String, String) {
    let r = w
        .http
        .post(url(w, "/v1/api-keys"))
        .bearer_auth(&w.token)
        .json(&json!({"name": name, "approvals": approvals}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["approvals"], approvals);
    (
        v["id"].as_str().unwrap().into(),
        v["key"].as_str().unwrap().into(),
    )
}

/// A user with a password and one grant on `admin:approvals`; returns a session token.
pub async fn admin_with(w: &W, name: &str, verb: &str) -> String {
    admin_with_addr(&w.pool, w.addr, name, verb).await
}

/// [`admin_with`] for a world that is not an approvals [`W`]: a pool and the admin listener's address.
pub async fn admin_with_addr(
    pool: &PgPool,
    addr: std::net::SocketAddr,
    name: &str,
    verb: &str,
) -> String {
    let user = super::insert_user(pool, name).await;
    seed_password(pool, user).await;
    if !verb.is_empty() {
        super::grant_role(pool, "user", &user.0.to_string(), verb, "admin:approvals").await;
    }
    super::http_login(addr, name, PASSWORD).await
}

/// A second coordinator process on `w`'s database: its own `TurnControl` (its registry holds nothing of `w`'s turns), its own admin
/// listener, and a session of alice. A decision made through it reaches `w`'s gate only through the database.
#[derive(Clone)]
pub struct Peer {
    pub turns: Arc<TurnControl>,
    pub addr: std::net::SocketAddr,
    pub token: String,
    pub http: reqwest::Client,
}

pub async fn peer(w: &W) -> Peer {
    let turns = Arc::new(TurnControl::default());
    let addr = super::spawn_admin_server_tuned(w.pool.clone(), turns.clone(), |s| s).await;
    let token = super::http_login(addr, "alice", PASSWORD).await;
    Peer {
        turns,
        addr,
        token,
        http: reqwest::Client::new(),
    }
}

impl Peer {
    /// `POST /v1/approvals/:id/decision` as alice.
    pub async fn decide(
        &self,
        id: impl std::fmt::Display,
        decision: &str,
        sha: &str,
    ) -> (u16, Value) {
        self.post(
            &self.token,
            &format!("/v1/approvals/{id}/decision"),
            json!({"decision": decision, "arguments_sha256": sha}),
        )
        .await
    }

    /// `POST /admin/approvals/:id/deny` with `bearer`.
    pub async fn admin_deny(&self, bearer: &str, id: impl std::fmt::Display) -> (u16, Value) {
        self.post(bearer, &format!("/admin/approvals/{id}/deny"), Value::Null)
            .await
    }

    async fn post(&self, bearer: &str, path: &str, body: Value) -> (u16, Value) {
        let mut req = self
            .http
            .post(format!("http://{}{path}", self.addr))
            .bearer_auth(bearer);
        if !body.is_null() {
            req = req.json(&body);
        }
        let r = req.send().await.unwrap();
        (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
    }
}

/// The count of backends of THIS database waiting on a lock (a decider or a gate blocked on a held row). Every test of a binary has its
/// own database on one shared server, so `pg_locks` alone would also count a lock wait of a test running alongside.
pub async fn blocked(pool: &PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock'",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Polls until `n` backends are blocked on a lock.
pub async fn wait_blocked(pool: &PgPool, n: i64) {
    tokio::time::timeout(HANG, async {
        while blocked(pool).await < n {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{n} backends never blocked on the held row"));
}

/// `(kind, state)` of every event of approval `id`, oldest first.
pub async fn events_of(pool: &PgPool, id: Uuid) -> Vec<(String, Option<String>)> {
    sqlx::query_as(
        "SELECT kind, payload->>'state' FROM approval_event WHERE approval_id = $1 ORDER BY id",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap()
}
