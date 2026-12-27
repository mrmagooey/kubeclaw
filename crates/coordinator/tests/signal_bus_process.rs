//! The signal bus across REAL `kubeclaw-coordinator` binaries on one database (HA R6, Task 5): the LISTEN connection of each process,
//! its reconnect, a `kc_registry` notify reaching a peer's registry sync well before its 5 s poll, a `/mcp` cancel through one replica
//! ending a call in flight on the other (service scope and task scope), and an admin cancel through the replica that does NOT own a
//! running turn. Every wait polls a metric, a route or a row with a deadline; the one fixed bound (the registry notify within 2 s of
//! a pass, against a 5 s poll) is an assertion about latency, not a synchronisation.
//!
//! The `/mcp` tests use the shared keyring below (both replicas verify the same delegations, minted here) and a capability whose
//! endpoint is a stub MCP server in this process that holds every `tools/call`. A turn-scope call needs a live turn registered on the
//! replica serving it, which a stub cannot fake from outside; turn scope is covered in-process by `signal_registry_mcp.rs`.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHasher, SaltString};
use argon2::Argon2;
use common::admin_http::manifest;
use common::binary::Coordinator;
use common::llm_stub::LlmStub;
use common::process::{
    connect, insert_instance_and_user, replica_id, send_inbound, until, Adapter, START,
};
use common::{create_task_row, grant_role, http_login};
use kubeclaw_broker::{DelegationClaims, DelegationMode, KeyRing};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

const USER: &str = "admin";
const PASSWORD: &str = "admin password 123";
const CONNECTED: &str = "kubeclaw_signal_bus_connected";
const RECONNECTS: &str = "kubeclaw_signal_bus_reconnects_total";
const SYNC_OK: &str = "kubeclaw_loop_passes_total{loop=\"registry_sync\",result=\"ok\"}";
const CANCELLED: &str = "the caller cancelled the call";

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn env(stub: &LlmStub, keyring: Option<&std::path::Path>) -> Vec<(&'static str, String)> {
    let mut e = vec![
        ("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", stub.base_url()),
        ("KUBECLAW_COORDINATOR_SIGNAL_POLL_MS", "500".to_string()),
        ("KUBECLAW_COORDINATOR_LEADER_POLL_MS", "500".to_string()),
    ];
    if let Some(p) = keyring {
        e.push(("KUBECLAW_KEYRING_PATH", p.display().to_string()));
    }
    e
}

fn active(url: &str, env: &[(&'static str, String)]) -> Coordinator {
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    Coordinator::launch_active_with(url, &env)
}

fn logs(a: &Coordinator, b: &Coordinator) -> String {
    format!("A:\n{}\nB:\n{}", a.log(), b.log())
}

async fn seed_admin(pool: &PgPool) -> Uuid {
    let salt = SaltString::generate(&mut OsRng);
    let hash = Argon2::default()
        .hash_password(PASSWORD.as_bytes(), &salt)
        .unwrap()
        .to_string();
    let id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status, password_hash) VALUES ($1, 'active', $2) RETURNING id"#,
    )
    .bind(USER)
    .bind(&hash)
    .fetch_one(pool)
    .await
    .unwrap();
    for res in ["admin:capabilities", "admin:turns"] {
        grant_role(pool, "user", &id.to_string(), "admin", res).await;
    }
    id
}

/// The backend pid of every signal-bus LISTEN connection on this test's database. (The database sits behind a port forward on this
/// host, so a backend's `client_port` does not match any socket of the coordinator process: processes are told apart by which
/// reconnects after a `pg_terminate_backend`, not by port.)
async fn listen_backends(pool: &PgPool) -> Vec<i32> {
    sqlx::query_scalar(
        "SELECT pid FROM pg_stat_activity \
         WHERE application_name = 'kubeclaw-signal-bus' AND datname = current_database() ORDER BY pid",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Waits until the metric equals `want`.
async fn metric_eq(c: &Coordinator, name: &str, want: f64) {
    until(&format!("{name} == {want}"), || async {
        (c.metric(name) == Some(want)).then_some(())
    })
    .await;
}

fn ready_status(c: &Coordinator) -> Option<u16> {
    common::binary::http_get(&c.blob, "/readyz").map(|(s, _)| s)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn signal_bus_runs_and_is_connected_in_single_mode() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = PgPool::connect(&url).await.unwrap();
    let stub = LlmStub::start().await;
    let mut c = Coordinator::launch(
        &url,
        &[("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", &stub.base_url())],
    );
    c.wait_ready(START);
    metric_eq(&c, CONNECTED, 1.0).await;
    assert_eq!(c.metric(RECONNECTS), Some(0.0), "{}", c.log());
    for l in ["signal_bus", "turn_cancel_poll"] {
        let m = format!("kubeclaw_loop_running{{loop=\"{l}\"}}");
        metric_eq(&c, &m, 1.0).await;
    }
    assert_eq!(listen_backends(&pool).await.len(), 1, "{}", c.log());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_active_process_holds_one_listen_connection() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = PgPool::connect(&url).await.unwrap();
    let stub = LlmStub::start().await;
    let e = env(&stub, None);
    let (mut a, mut b) = (active(&url, &e), active(&url, &e));
    a.wait_ready(START);
    b.wait_ready(START);
    metric_eq(&a, CONNECTED, 1.0).await;
    metric_eq(&b, CONNECTED, 1.0).await;
    let ctx = logs(&a, &b);
    assert_eq!(listen_backends(&pool).await.len(), 2, "{ctx}");
    // Both backends terminated at once: a process with no listener of its own would not reconnect, so each reconnecting exactly
    // once shows one connection per process (and, with two backends in all, none from a pool).
    for pid in listen_backends(&pool).await {
        let _: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1)")
            .bind(pid)
            .fetch_one(&pool)
            .await
            .unwrap();
    }
    metric_eq(&a, RECONNECTS, 1.0).await;
    metric_eq(&b, RECONNECTS, 1.0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_killed_listen_connection_reconnects_and_the_process_keeps_serving() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = PgPool::connect(&url).await.unwrap();
    let stub = LlmStub::start().await;
    let e = env(&stub, None);
    let (mut a, mut b) = (active(&url, &e), active(&url, &e));
    a.wait_ready(START);
    b.wait_ready(START);
    metric_eq(&a, CONNECTED, 1.0).await;
    metric_eq(&b, CONNECTED, 1.0).await;
    let victims = listen_backends(&pool).await;
    assert_eq!(victims.len(), 2, "{}", logs(&a, &b));
    let killed: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1)")
        .bind(victims[0])
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(killed);
    // Exactly one process lost its connection: it reconnects, the other is unaffected.
    until("one process reconnects", || async {
        let n = a.metric(RECONNECTS)? + b.metric(RECONNECTS)?;
        (n == 1.0).then_some(())
    })
    .await;
    let (hit, other) = if a.metric(RECONNECTS) == Some(1.0) {
        (&a, &b)
    } else {
        (&b, &a)
    };
    metric_eq(hit, CONNECTED, 1.0).await;
    let ctx = logs(&a, &b);
    until("a new LISTEN backend replaces the killed one", || async {
        let now = listen_backends(&pool).await;
        (now.len() == 2 && !now.contains(&victims[0])).then_some(())
    })
    .await;
    assert_eq!(other.metric(RECONNECTS), Some(0.0), "{ctx}");
    assert_eq!(other.metric(CONNECTED), Some(1.0), "{ctx}");
    assert_eq!(ready_status(&a), Some(200), "{ctx}");
    assert_eq!(ready_status(&b), Some(200), "{ctx}");
    assert!(a.exited().is_none() && b.exited().is_none(), "{ctx}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_registry_write_through_a_reaches_b_without_waiting_for_a_poll() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = PgPool::connect(&url).await.unwrap();
    seed_admin(&pool).await;
    let stub = LlmStub::start().await;
    let e = env(&stub, None);
    let (mut a, mut b) = (active(&url, &e), active(&url, &e));
    a.wait_ready(START);
    b.wait_ready(START);
    metric_eq(&b, CONNECTED, 1.0).await;
    let admin_a: std::net::SocketAddr = a.admin.parse().unwrap();
    let token = http_login(admin_a, USER, PASSWORD).await;
    let http = reqwest::Client::new();
    let put = |endpoint: &'static str| {
        let mut m = manifest("docs", None);
        m["endpoint"] = Value::String(endpoint.to_string());
        let req = http
            .put(format!(
                "http://{}/admin/registry/capabilities/docs",
                a.admin
            ))
            .bearer_auth(&token)
            .json(&m);
        async move { req.send().await.unwrap().status().as_u16() }
    };
    // The first write is applied by whatever pass comes first; it only creates the row.
    let created = put("http://docs.test:8080/mcp").await;
    assert!(created == 200 || created == 201, "{created}\n{}", a.log());
    // Wait until B has just run a pass: its next POLL pass is then 5 s away, so a pass within 2 s of the next write can only be the
    // notify. (A pass on a notify restarts B's period as well; either way the poll cannot fall inside this window.)
    let mut seen = b.metric(SYNC_OK).unwrap_or(0.0);
    for round in 0..3 {
        let base = seen;
        until("a pass of B's registry sync", || async {
            (b.metric(SYNC_OK).unwrap_or(0.0) > base).then_some(())
        })
        .await;
        let base = b.metric(SYNC_OK).unwrap();
        let t0 = Instant::now();
        let endpoint = [
            "http://docs-v2.test:8080/mcp",
            "http://docs-v3.test:8080/mcp",
            "http://docs-v4.test:8080/mcp",
        ][round];
        assert_eq!(put(endpoint).await, 200, "{}", a.log());
        let deadline = t0 + Duration::from_secs(2);
        loop {
            let passes = b.metric(SYNC_OK).unwrap_or(0.0);
            let resp = http
                .get(format!(
                    "http://{}/admin/registry/capabilities/docs",
                    b.admin
                ))
                .bearer_auth(&token_for(&b).await)
                .send()
                .await
                .unwrap();
            let body: Value = resp.json().await.unwrap_or(Value::Null);
            if passes > base && body["endpoint"] == endpoint {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "round {round}: B's registry sync did not run within 2 s of the write (passes {passes}, base {base}, {body})\n{}",
                logs(&a, &b)
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        seen = b.metric(SYNC_OK).unwrap_or(base);
    }
}

/// A fresh login on `c`. Not cached: ephemeral ports are reused across rigs, so a token keyed by address could be stale.
async fn token_for(c: &Coordinator) -> String {
    http_login(c.admin.parse().unwrap(), USER, PASSWORD).await
}

/// Two replicas, an admin, the stub model and a chat channel; the turn is started through A's adapter session.
struct Rig {
    pool: PgPool,
    stub: LlmStub,
    a: Coordinator,
    b: Coordinator,
    http: reqwest::Client,
    admin: Uuid,
    _g: kubeclaw_test_support::Guard,
}

async fn rig() -> Rig {
    let (url, g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = PgPool::connect(&url).await.unwrap();
    let admin = seed_admin(&pool).await;
    insert_instance_and_user(&pool, "chan-t").await;
    let stub = LlmStub::start().await;
    let e = env(&stub, None);
    let (mut a, mut b) = (active(&url, &e), active(&url, &e));
    a.wait_ready(START);
    b.wait_ready(START);
    metric_eq(&a, CONNECTED, 1.0).await;
    metric_eq(&b, CONNECTED, 1.0).await;
    Rig {
        pool,
        stub,
        a,
        b,
        http: reqwest::Client::new(),
        admin,
        _g: g,
    }
}

/// `(turn id, owner instance)` of the one running turn, started through `entry`'s adapter session (held in the stub model).
async fn running_turn(r: &Rig, entry: &Coordinator) -> (Adapter, Uuid, Uuid) {
    let adapter = connect(&entry.grpc, "chan-t").await;
    send_inbound(&adapter, "conv-1", "k-1").await;
    r.stub.wait_calls(1).await;
    let (turn, owner) = until("the running turn row", || async {
        sqlx::query_as::<_, (Uuid, Uuid)>(
            "SELECT id, owner_instance FROM turn WHERE state = 'running' ORDER BY created_at LIMIT 1",
        )
        .fetch_optional(&r.pool)
        .await
        .unwrap()
    })
    .await;
    (adapter, turn, owner)
}

/// The replica that owns `owner` and the one that does not.
async fn split(r: &Rig, owner: Uuid) -> (&Coordinator, &Coordinator) {
    if replica_id(&r.pool, &r.a.grpc).await == owner {
        (&r.a, &r.b)
    } else {
        (&r.b, &r.a)
    }
}

async fn cancel_via(r: &Rig, via: &Coordinator, turn: Uuid) -> u16 {
    let resp = r
        .http
        .post(format!("http://{}/admin/turns/{turn}/cancel", via.admin))
        .bearer_auth(token_for(via).await)
        .send()
        .await
        .unwrap();
    resp.status().as_u16()
}

async fn the_row(pool: &PgPool, turn: Uuid) -> (String, Option<String>, bool, Option<Uuid>) {
    sqlx::query_as(
        "SELECT state, end_reason, cancel_requested_at IS NOT NULL, cancel_requested_by FROM turn WHERE id = $1",
    )
    .bind(turn)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn audit_rows(pool: &PgPool, turn: Uuid, admin: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM authz_audit WHERE resource = $1 AND verb = 'admin' AND principal = $2",
    )
    .bind(format!("turn:{turn}"))
    .bind(admin)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The turn's cancel audit row, which the owner writes AFTER it has sent the End (and the End is now a database write plus a drain), so
/// it can trail the row's `ended` state by a few milliseconds.
async fn audited_once(pool: &PgPool, turn: Uuid, admin: Uuid) {
    until("the cancel audit row", || async {
        (audit_rows(pool, turn, admin).await == 1).then_some(())
    })
    .await;
}

async fn ended_cancelled(pool: &PgPool, turn: Uuid) {
    until("the turn ends cancelled", || async {
        let (state, reason, _, _) = the_row(pool, turn).await;
        (state == "ended").then(|| assert_eq!(reason.as_deref(), Some("cancelled")))
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_through_b_ends_a_turn_running_on_a() {
    let _s = SERIAL.lock().await;
    let r = rig().await;
    let (_adapter, turn, owner) = running_turn(&r, &r.a).await;
    let (owner_proc, other) = split(&r, owner).await;
    assert_eq!(owner_proc.grpc, r.a.grpc, "the turn was started through A");
    // The owner is read from the row; the cancel goes through the replica that does not own it (it holds no such turn in memory).
    assert_eq!(
        cancel_via(&r, other, turn).await,
        202,
        "{}",
        logs(&r.a, &r.b)
    );
    ended_cancelled(&r.pool, turn).await;
    let (_, _, flagged, by) = the_row(&r.pool, turn).await;
    let ctx = logs(&r.a, &r.b);
    assert!(flagged, "{ctx}");
    assert_eq!(by, Some(r.admin), "{ctx}");
    audited_once(&r.pool, turn, r.admin).await;
    assert_eq!(audit_rows(&r.pool, turn, r.admin).await, 1, "{ctx}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_flag_survives_the_owner_being_killed() {
    let _s = SERIAL.lock().await;
    let mut r = rig().await;
    let (_adapter, turn, owner) = running_turn(&r, &r.a).await;
    assert_eq!(owner, replica_id(&r.pool, &r.a.grpc).await);
    // A is frozen first, so it cannot act on the flag before it is killed (no timing involved).
    r.a.sigstop();
    assert_eq!(
        cancel_via(&r, &r.b, turn).await,
        202,
        "{}",
        logs(&r.a, &r.b)
    );
    r.a.kill9();
    // The flag is the input of R7's resume gate; R6 asserts only that it is on the row, naming the admin, and nothing ended it.
    let (state, reason, flagged, by) = the_row(&r.pool, turn).await;
    let ctx = logs(&r.a, &r.b);
    assert!(flagged, "{ctx}");
    assert_eq!(by, Some(r.admin), "{ctx}");
    assert_ne!(state, "ended", "no one ended the turn: {reason:?}\n{ctx}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_frozen_listener_costs_latency_not_correctness() {
    let _s = SERIAL.lock().await;
    let r = rig().await;
    let (_adapter, turn, owner) = running_turn(&r, &r.b).await;
    let (owner_proc, other) = split(&r, owner).await;
    assert_eq!(owner_proc.grpc, r.b.grpc);
    r.b.sigstop();
    assert_eq!(
        cancel_via(&r, other, turn).await,
        202,
        "{}",
        logs(&r.a, &r.b)
    );
    let (state, _, flagged, _) = the_row(&r.pool, turn).await;
    assert!(
        flagged && state != "ended",
        "B is frozen: nothing may end the turn yet"
    );
    r.b.sigcont();
    let thawed = Instant::now();
    ended_cancelled(&r.pool, turn).await;
    // One signal-poll period (500 ms) plus the thaw; generous for a loaded host, far below any other mechanism.
    assert!(
        thawed.elapsed() < Duration::from_secs(10),
        "took {:?}\n{}",
        thawed.elapsed(),
        logs(&r.a, &r.b)
    );
    audited_once(&r.pool, turn, r.admin).await;
    assert_eq!(
        audit_rows(&r.pool, turn, r.admin).await,
        1,
        "{}",
        logs(&r.a, &r.b)
    );
}

/// A stub MCP server: `tools/call` is held forever and counted; every other method is answered.
#[derive(Default)]
struct HoldingMcp {
    calls: AtomicUsize,
}

async fn mcp_handler(
    axum::extract::State(s): axum::extract::State<Arc<HoldingMcp>>,
    axum::Json(body): axum::Json<Value>,
) -> axum::response::Response {
    use axum::http::{header, StatusCode};
    use axum::response::IntoResponse;
    let id = body.get("id").cloned().unwrap_or(Value::Null);
    let json =
        |v: Value| ([(header::CONTENT_TYPE, "application/json")], v.to_string()).into_response();
    match body["method"].as_str().unwrap_or("") {
        "initialize" => json(
            json!({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "stub", "version": "1"}}}),
        ),
        m if m.starts_with("notifications/") => StatusCode::ACCEPTED.into_response(),
        "tools/list" => json(
            json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [{"name": "lookup", "description": "d", "inputSchema": {"type": "object"}}]}}),
        ),
        "tools/call" => {
            s.calls.fetch_add(1, Ordering::SeqCst);
            std::future::pending::<()>().await;
            unreachable!()
        }
        _ => StatusCode::BAD_REQUEST.into_response(),
    }
}

struct McpRig {
    pool: PgPool,
    mcp: Arc<HoldingMcp>,
    ring: KeyRing,
    a: Coordinator,
    b: Coordinator,
    svc: Uuid,
    user: Uuid,
    _dir: tempfile::TempDir,
    _server: tokio::task::JoinHandle<()>,
    _stub: LlmStub,
    _g: kubeclaw_test_support::Guard,
}

async fn insert_user(pool: &PgPool, name: &str, kind: &str) -> Uuid {
    sqlx::query_scalar(
        r#"INSERT INTO "user" (username, kind, status) VALUES ($1, $2, 'active') RETURNING id"#,
    )
    .bind(name)
    .bind(kind)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn grant_invoke(pool: &PgPool, kind: &str, id: &str) {
    grant_role(pool, kind, id, "invoke", "capability:rag").await;
}

/// `summarise` (declares `rag` and tasks) and `rag` (endpoint: the holding stub), a service principal for `summarise`, a human on channel
/// `chan`, both replicas on one shared keyring.
async fn mcp_rig() -> McpRig {
    let (url, g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = PgPool::connect(&url).await.unwrap();
    let mcp = Arc::new(HoldingMcp::default());
    let app = axum::Router::new()
        .fallback(axum::routing::post(mcp_handler))
        .with_state(mcp.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/mcp", l.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });
    for (name, uses, ep) in [
        (
            "summarise",
            // `tasks: true`: the task sweep cancels a running task of a capability that does not declare tasks, which would end
            // the task row of the task-scope test (and refuse its call) at the first sweep tick after the row is created.
            json!({"capabilities": ["rag"], "tasks": true}),
            "http://summarise:8080/mcp",
        ),
        ("rag", json!({}), endpoint.as_str()),
    ] {
        sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses) VALUES ($1, $2, $3, '{}', '{}', $4)")
            .bind(name)
            .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
            .bind(ep)
            .bind(&uses)
            .execute(&pool)
            .await
            .unwrap();
    }
    sqlx::query("INSERT INTO channel_manifest (type, image, credential_mode, verification, features) VALUES ('chan-type', $1, 'brokered', 'oidc_jwt', '{}'::jsonb)")
        .bind(format!("registry.example/c@sha256:{}", "0".repeat(64)))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ('chan', 'chan-type', '{}'::jsonb, NULL)")
        .execute(&pool)
        .await
        .unwrap();
    let svc = insert_user(&pool, "svc:summarise", "service").await;
    grant_invoke(&pool, "user", &svc.to_string()).await;
    let user = insert_user(&pool, "ursula", "human").await;
    grant_invoke(&pool, "user", &user.to_string()).await;
    grant_invoke(&pool, "channel_instance", "chan").await;
    let ring = KeyRing::generate("k1");
    let dir = tempfile::tempdir().unwrap();
    let ring_path = dir.path().join("keyring.json");
    std::fs::write(&ring_path, ring.to_json().unwrap()).unwrap();
    std::fs::set_permissions(
        &ring_path,
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .unwrap();
    let stub = LlmStub::start().await;
    let e = env(&stub, Some(&ring_path));
    let (mut a, mut b) = (active(&url, &e), active(&url, &e));
    a.wait_ready(START);
    b.wait_ready(START);
    metric_eq(&a, CONNECTED, 1.0).await;
    metric_eq(&b, CONNECTED, 1.0).await;
    McpRig {
        pool,
        mcp,
        ring,
        a,
        b,
        svc,
        user,
        _dir: dir,
        _server: server,
        _stub: stub,
        _g: g,
    }
}

fn claims(sub: Uuid, mode: DelegationMode, task: Option<Uuid>) -> DelegationClaims {
    let service = matches!(mode, DelegationMode::Service);
    DelegationClaims {
        tree: None,
        cid: (mode == DelegationMode::Turn).then(DelegationClaims::test_turn_cid),
        agent_run: None,
        guard_hops: None,
        sub: sub.to_string(),
        via: "capability:summarise".into(),
        mode,
        turn_id: None,
        channel_instance: (!service).then(|| "chan".to_string()),
        conversation_ref: (!service).then(|| "conv".to_string()),
        depth: 1,
        epoch: Some(0),
        task_id: task.map(|t| t.to_string()),
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    }
}

async fn mcp_post(gateway: &str, token: &str, body: Value) -> (u16, Value) {
    let resp = reqwest::Client::new()
        .post(format!("http://{gateway}/mcp"))
        .header("x-kubeclaw-delegation", token)
        .json(&body)
        .send()
        .await
        .unwrap();
    (
        resp.status().as_u16(),
        resp.json().await.unwrap_or(Value::Null),
    )
}

/// A `tools/call` of `rag__lookup` in flight on B, cancelled through A: B answers it cancelled and the stub's call count shows it was
/// really dialled. Needs the `kc_mcp_cancel` listener wired in `server/loops.rs` and the notify sent by A's `/mcp`.
async fn cross_replica_mcp_cancel(r: &McpRig, token: &str) {
    let call = mcp_post(
        &r.b.gateway,
        token,
        json!({"jsonrpc": "2.0", "id": 41, "method": "tools/call", "params": {"name": "rag__lookup", "arguments": {}}}),
    );
    let driver = async {
        until("B dials the capability", || async {
            (r.mcp.calls.load(Ordering::SeqCst) == 1).then_some(())
        })
        .await;
        let (s, _) = mcp_post(
            &r.a.gateway,
            token,
            json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 41}}),
        )
        .await;
        assert_eq!(s, 202);
    };
    let (answer, _) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(call, driver)
    })
    .await
    .unwrap_or_else(|_| panic!("the call was never cancelled\n{}", logs(&r.a, &r.b)));
    let (s, v) = answer;
    let ctx = logs(&r.a, &r.b);
    assert_eq!(s, 200, "{v}\n{ctx}");
    assert_eq!(v["result"]["isError"], json!(true), "{v}\n{ctx}");
    assert_eq!(
        v["result"]["content"][0]["text"],
        json!(CANCELLED),
        "{v}\n{ctx}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_mcp_cancel_through_a_ends_a_service_scope_call_in_flight_on_b() {
    let _s = SERIAL.lock().await;
    let r = mcp_rig().await;
    let token = r
        .ring
        .mint_delegation(
            &claims(r.svc, DelegationMode::Service, None),
            Duration::from_secs(120),
        )
        .unwrap();
    cross_replica_mcp_cancel(&r, &token).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_mcp_cancel_through_a_ends_a_task_scope_call_in_flight_on_b() {
    let _s = SERIAL.lock().await;
    let r = mcp_rig().await;
    let task = create_task_row(
        &r.pool,
        PrincipalId(r.user),
        "chan",
        "conv",
        "summarise",
        "ext-1",
        None,
    )
    .await;
    let token = r
        .ring
        .mint_delegation(
            &claims(r.user, DelegationMode::Task, Some(task.id.0)),
            Duration::from_secs(120),
        )
        .unwrap();
    cross_replica_mcp_cancel(&r, &token).await;
}

/// The probe is wired by `serve` in both modes: a single-mode binary measures a LISTEN round trip soon after it is ready (the first
/// probe runs as soon as the connection is up) and has counted no miss.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn single_mode_runs_the_probe_too() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let stub = LlmStub::start().await;
    let mut c = Coordinator::launch(
        &url,
        &[("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", &stub.base_url())],
    );
    c.wait_ready(START);
    until("a probe round trip is measured", || async {
        (c.metric("kubeclaw_signal_bus_probe_roundtrip_seconds")? > 0.0).then_some(())
    })
    .await;
    assert_eq!(
        c.metric("kubeclaw_signal_bus_probe_failures_total"),
        Some(0.0),
        "{}",
        c.log()
    );
}
