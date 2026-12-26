#![allow(dead_code)]
//! Shared log-capture fixture for coordinator integration tests.

use kubeclaw_broker::{Catalog, KeyRing};
use kubeclaw_coordinator::ids::TurnId;
use kubeclaw_coordinator::jobs::FakeJobRunner;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::secrets::writer::SecretWriter;
use kubeclaw_coordinator::secrets::SecretsConfig;
use kubeclaw_coordinator::turn::{OutboundRich, OutboundSink, TurnContext, TurnDeps};
use kubeclaw_coordinator::{admin_router, AdminState, ConnectionRegistry, LocalAuthenticator};
use kubeclaw_policy::{PolicyEngine, SqlPolicyEngine};
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::schedule::create_schedule;
use kubeclaw_store::PrincipalId;
use sqlx::PgPool;
use std::collections::HashMap;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::Arc;
use uuid::Uuid;

pub mod activity_world;
pub mod admin_http;
pub mod approvals_world;
pub mod binary;
pub mod cbr_world;
pub mod delegated_http;
pub mod forward_world;
pub mod llm_stub;
pub mod mcp_stub;
pub mod process;
pub mod runs_world;
pub mod upstream_stub;

/// A `tracing_subscriber::fmt::MakeWriter` that captures formatted log
/// lines into a shared buffer instead of stdout -- copied from
/// `tests/admin_channel_instances.rs`'s `CapturingWriter`/`shared_log_buf`,
/// same reason: every test here drives the same `tracing::info!` call
/// sites in `role_routes.rs`, and `tracing-core`'s per-call-site `Interest`
/// caching makes a per-test scoped subscriber flaky under parallel tests.
#[derive(Clone, Default)]
pub struct CapturingWriter(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for CapturingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturingWriter {
    type Writer = CapturingWriter;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

pub fn shared_log_buf() -> Arc<std::sync::Mutex<Vec<u8>>> {
    static LOG_BUF: std::sync::OnceLock<Arc<std::sync::Mutex<Vec<u8>>>> =
        std::sync::OnceLock::new();
    LOG_BUF
        .get_or_init(|| {
            let buf = Arc::new(std::sync::Mutex::new(Vec::new()));
            let subscriber = tracing_subscriber::fmt()
                .with_writer(CapturingWriter(buf.clone()))
                .with_ansi(false)
                .finish();
            let _ = tracing::subscriber::set_global_default(subscriber);
            buf
        })
        .clone()
}

pub async fn insert_user(pool: &PgPool, username: &str) -> PrincipalId {
    let id = Uuid::new_v4();
    sqlx::query(
        r#"INSERT INTO "user" (id, username, email, status) VALUES ($1, $2, $3, 'active')"#,
    )
    .bind(id)
    .bind(username)
    .bind(format!("{username}@example.com"))
    .execute(pool)
    .await
    .expect("insert user");
    PrincipalId(id)
}

/// Registers a channel type and instance in one call -- every test in this
/// file needs a real `channel_instance` row (`channel_instance.type` FKs to
/// `channel_manifest.type`; see crates/store/tests/migrations.rs for the
/// same two-step insert).
pub async fn insert_channel(pool: &PgPool, instance_id: &str) {
    sqlx::query(
        r#"INSERT INTO channel_manifest (type, image, credential_mode, verification)
           VALUES ('test-channel',
                   'ghcr.io/kubeclaw/test-channel@sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc',
                   'brokered', 'oidc_jwt')
           ON CONFLICT (type) DO NOTHING"#,
    )
    .execute(pool)
    .await
    .expect("insert channel_manifest");
    sqlx::query(
        "INSERT INTO channel_instance (id, type, config) VALUES ($1, 'test-channel', '{}'::jsonb)",
    )
    .bind(instance_id)
    .execute(pool)
    .await
    .expect("insert channel_instance");
}

/// A no-op `OutboundSink`. None of the fire-time tests below inspect what
/// was sent to a channel -- they assert on `FireOutcome` and on database
/// state (`authz_audit`, `schedule.failed_reason`) -- so this only needs to
/// satisfy `TurnDeps`'s field, not record anything. `bind_turn` is
/// deliberately also a no-op: `send_end` below always answers
/// `UnknownInstance`, the honest answer for a sink that never tracked any
/// binding, matching a channel this test fixture never claims is
/// connected.
#[derive(Default)]
pub struct NoopSink;

#[async_trait::async_trait]
impl OutboundSink for NoopSink {
    fn bind_turn(&self, _turn_id: &str, _instance_id: &str) {}
    async fn send_start(&self, _turn_id: &str, _conversation_ref: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_chunk(&self, _turn_id: &str, _text_delta: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_end(
        &self,
        _turn_id: &str,
        _text: &str,
        _error: Option<String>,
        _rich: OutboundRich,
    ) -> anyhow::Result<kubeclaw_coordinator::RouteOutcome> {
        Ok(kubeclaw_coordinator::RouteOutcome::UnknownInstance)
    }
}

pub async fn grant_role(
    pool: &PgPool,
    subject_kind: &str,
    subject_id: &str,
    verb: &str,
    resource: &str,
) {
    let role_id = Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
        .bind(role_id)
        .bind(format!("test-role-{role_id}"))
        .execute(pool)
        .await
        .expect("insert role");
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, $2, $3)")
        .bind(role_id)
        .bind(verb)
        .bind(resource)
        .execute(pool)
        .await
        .expect("insert role_permission");
    sqlx::query("INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, $2, $3)")
        .bind(role_id)
        .bind(subject_kind)
        .bind(subject_id)
        .execute(pool)
        .await
        .expect("insert role_binding");
}

/// A `TurnDeps` wired for these tests: a real `SqlPolicyEngine` against the
/// same test database (fire-time authorization must be real, per M2a §6.2),
/// a `FakeLlm` scripted to answer exactly one turn, and a `FakeJobRunner`
/// that need not run any tools for these tests.
///
/// Deviates from the brief's sample in two ways forced by the real,
/// already-committed types (standing instruction: a real constraint
/// outranks a fixture sample when they disagree):
/// - `FakeJobRunner` has no `Default` impl (`crates/coordinator/src/jobs/fake.rs`
///   only exposes `new(HashMap<String, JobResult>)`); `new(HashMap::new())`
///   is the equivalent empty runner.
/// - `TurnDeps` (`crates/coordinator/src/turn/mod.rs`) has four more fields
///   than the brief's sample constructs -- `outbound`, `builtins`, `model`,
///   `context_window_tokens` -- because `run_turn` needs all of them.
///   `outbound` gets the `NoopSink` above; `builtins` is empty (these tests
///   never call `schedule_turn` mid-turn); `model`/`context_window_tokens`
///   are arbitrary but valid.
pub fn test_deps(pool: PgPool) -> TurnDeps {
    TurnDeps {
        services: Default::default(),
        usage: Default::default(),
        egress_tag_grace: Default::default(),
        background: std::sync::Arc::new(
            kubeclaw_coordinator::task::background::BackgroundJobs::new(
                kubeclaw_coordinator::config::BackgroundConfig::default(),
            ),
        ),
        policy: Arc::new(SqlPolicyEngine::new(pool.clone())),
        llm: Arc::new(FakeLlm::scripted(vec![vec![
            StreamEvent::TextDelta("the fare is unchanged".to_string()),
            StreamEvent::End {
                stop_reason: "end_turn".to_string(),
            },
        ]])),
        jobs: Arc::new(FakeJobRunner::new(HashMap::new())),
        outbound: Arc::new(NoopSink),
        builtins: vec![],
        capabilities: Arc::new(kubeclaw_coordinator::FakeCapability::new(
            vec![],
            HashMap::new(),
        )),
        keyring: None,
        capability_token_ttl: std::time::Duration::from_secs(60),
        identity_token_max_bytes:
            kubeclaw_coordinator::principal_claims::DEFAULT_IDENTITY_TOKEN_MAX_BYTES,
        model: "test-model".to_string(),
        context_window_tokens: 200_000,
        max_output_tokens: 4096,
        thinking_budget: None,
        large_attachment_max_bytes: 5_242_880,
        pending_attachments: Default::default(),
        default_system_prompt: None,
        live_turns: Default::default(),
        turn_control: Default::default(),
        oidc: None,
        admin_oidc_audience: None,
        reserved_oidc_issuers: Vec::new(),
        matrix: None,
        signed_webhook: None,
        health: kubeclaw_coordinator::capability::health::CapabilityHealth::disabled(),
        pool,
    }
}

/// The resource string every fire-time `authorize()` call in `fire_one`
/// checks. Exposed here so tests can grant/withhold exactly that resource.
pub fn schedule_resource(id: kubeclaw_store::schedule::ScheduleId) -> String {
    format!("schedule:{}", id.0)
}

/// The conversation_ref `due_schedule_fixture_with` creates its schedule in.
pub const WATCH_CONV: &str = "watch-conv";

/// Baseline fixture shared by every fire-time test: an active principal
/// holding `invoke` on the schedule's own resource, a channel instance whose
/// ceiling also permits it, a conversation the schedule points at, and the
/// schedule itself, due now. Returns everything a test needs to then break
/// exactly one property.
pub async fn due_schedule_fixture(
    pool: &PgPool,
) -> (PrincipalId, String, kubeclaw_store::schedule::ScheduleId) {
    due_schedule_fixture_with(
        pool,
        kubeclaw_store::schedule::Trigger::OneShot(chrono::Utc::now()),
    )
    .await
}

/// `due_schedule_fixture` with the trigger chosen by the caller.
///
/// Exists for the two tests that must fire the same schedule TWICE. A
/// one-shot cannot do that and must not be made to: `advance_next_fire_at`
/// retires it to `infinity` the moment it fires, which is the correct
/// behaviour and the point of one half of Task 10's fix. Those tests are
/// about `pending_delivery` across consecutive firings, not about trigger
/// kinds, so they take a cron trigger -- the only trigger for which a
/// second occurrence exists at all.
pub async fn due_schedule_fixture_with(
    pool: &PgPool,
    trigger: kubeclaw_store::schedule::Trigger,
) -> (PrincipalId, String, kubeclaw_store::schedule::ScheduleId) {
    let principal = insert_user(pool, &format!("user-{}", Uuid::new_v4())).await;
    let channel = format!("channel-{}", Uuid::new_v4());
    insert_channel(pool, &channel).await;
    load_or_create_conversation(pool, &channel, WATCH_CONV)
        .await
        .expect("load_or_create_conversation");

    let schedule_id = create_schedule(
        pool,
        principal,
        &channel,
        WATCH_CONV,
        "check the fare",
        trigger,
    )
    .await
    .expect("create_schedule");

    let resource = schedule_resource(schedule_id);
    grant_role(pool, "user", &principal.0.to_string(), "invoke", &resource).await;
    grant_role(pool, "channel_instance", &channel, "invoke", &resource).await;

    (principal, channel, schedule_id)
}
/// The pinned context of a turn in `(channel, conversation_ref)` for `principal`.
pub async fn turn_ctx(
    pool: &PgPool,
    principal: PrincipalId,
    channel: &str,
    conversation_ref: &str,
) -> TurnContext {
    TurnContext {
        started_via: None,
        kind: kubeclaw_coordinator::turn::TurnKind::Inbound,
        native_identity: None,
        native_message_id: None,
        origin: Default::default(),
        conversation: load_or_create_conversation(pool, channel, conversation_ref)
            .await
            .unwrap(),
        principal,
        channel_instance: channel.to_string(),
        conversation_ref: conversation_ref.to_string(),
        turn_id: TurnId(uuid::Uuid::new_v4().to_string()),
    }
}

/// Starts a real admin REST server on an ephemeral loopback port it binds
/// itself, same pattern as `tests/admin_auth.rs`'s `spawn_admin_server`.
pub async fn spawn_admin_server(pool: PgPool) -> std::net::SocketAddr {
    spawn_admin_server_with(pool, Catalog::default(), KeyRing::generate("k1")).await
}

/// Same as `spawn_admin_server`, but lets a caller supply the `Catalog` and
/// `KeyRing` -- needed by the channel-token test below, which must hold onto
/// the SAME `KeyRing` instance the admin server mints against, to verify a
/// minted token independently via `KeyRing::verify_tunnel`/`KeyRing::verify`
/// (proving the token that reached disk is a real, working one, not just
/// that the CLI exited 0).
pub async fn spawn_admin_server_with(
    pool: PgPool,
    catalog: Catalog,
    keyring: KeyRing,
) -> std::net::SocketAddr {
    admin_server(
        pool,
        catalog,
        keyring,
        Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
    )
    .await
}

/// Like `spawn_admin_server`, but the admin surface resets/forgets through the given health handle (G6c).
pub async fn spawn_admin_server_with_health(
    pool: PgPool,
    health: kubeclaw_coordinator::capability::health::CapabilityHealth,
) -> std::net::SocketAddr {
    let state = Arc::new(
        AdminState::new(
            Arc::new(LocalAuthenticator::new(pool.clone())),
            Arc::new(SqlPolicyEngine::new(pool.clone())),
            pool,
            Arc::new(Catalog::default()),
            Arc::new(ConnectionRegistry::new()),
            KeyRing::generate("k1"),
            Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
            kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
            kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
        )
        .with_health(health),
    );
    let app = admin_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind an ephemeral loopback port");
    let addr = listener
        .local_addr()
        .expect("bound listener has a local addr");
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

/// Like `spawn_admin_server`, but the coordinator's own namespace (the value `workload.namespace` may not take) is
/// `namespace`. (G6a: `KUBECLAW_NAMESPACE` in production.)
pub async fn spawn_admin_server_with_namespace(
    pool: PgPool,
    namespace: &str,
) -> std::net::SocketAddr {
    let state = Arc::new(
        AdminState::new(
            Arc::new(LocalAuthenticator::new(pool.clone())),
            Arc::new(SqlPolicyEngine::new(pool.clone())),
            pool,
            Arc::new(Catalog::default()),
            Arc::new(ConnectionRegistry::new()),
            KeyRing::generate("k1"),
            Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
            kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
            kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
        )
        .with_kubeclaw_namespace(namespace),
    );
    let app = admin_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind an ephemeral loopback port");
    let addr = listener
        .local_addr()
        .expect("bound listener has a local addr");
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

/// Like `spawn_admin_server`, but the admin surface reads/cancels the given `TurnControl`
/// (the SAME registry a test also drives directly).
pub async fn spawn_admin_server_with_turns(
    pool: PgPool,
    turns: Arc<kubeclaw_coordinator::turn::control::TurnControl>,
) -> std::net::SocketAddr {
    admin_server(pool, Catalog::default(), KeyRing::generate("k1"), turns).await
}

/// Like `spawn_admin_server_with_turns`, with `tune` applied to the `AdminState` before it is served (keepalive, caps...).
pub async fn spawn_admin_server_tuned(
    pool: PgPool,
    turns: Arc<kubeclaw_coordinator::turn::control::TurnControl>,
    tune: impl FnOnce(AdminState) -> AdminState,
) -> std::net::SocketAddr {
    let state = Arc::new(tune(AdminState::new(
        Arc::new(LocalAuthenticator::new(pool.clone())),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        pool,
        Arc::new(Catalog::default()),
        Arc::new(ConnectionRegistry::new()),
        KeyRing::generate("k1"),
        turns,
        kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
        kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
    )));
    let app = admin_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind an ephemeral loopback port");
    let addr = listener
        .local_addr()
        .expect("bound listener has a local addr");
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

/// Like `spawn_admin_server_with`, but with a caller-supplied policy engine (e.g. one that fails a chosen call).
pub async fn spawn_admin_server_with_policy(
    pool: PgPool,
    policy: Arc<dyn PolicyEngine>,
    catalog: Catalog,
) -> std::net::SocketAddr {
    admin_server_with_policy(
        pool,
        policy,
        catalog,
        KeyRing::generate("k1"),
        Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
    )
    .await
}

/// Like `spawn_admin_server_with_secrets`, with a caller-supplied static catalog (name-collision tests).
pub async fn spawn_admin_server_full(
    pool: PgPool,
    writer: Arc<dyn SecretWriter>,
    config: SecretsConfig,
    catalog: Catalog,
) -> std::net::SocketAddr {
    let state = Arc::new(
        AdminState::new(
            Arc::new(LocalAuthenticator::new(pool.clone())),
            Arc::new(SqlPolicyEngine::new(pool.clone())),
            pool,
            Arc::new(catalog),
            Arc::new(ConnectionRegistry::new()),
            KeyRing::generate("k1"),
            Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
            kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
            kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
        )
        .with_secrets(writer, Arc::new(config)),
    );
    let app = admin_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind an ephemeral loopback port");
    let addr = listener
        .local_addr()
        .expect("bound listener has a local addr");
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

pub async fn spawn_admin_server_with_secrets(
    pool: PgPool,
    writer: Arc<dyn SecretWriter>,
    config: SecretsConfig,
) -> std::net::SocketAddr {
    spawn_admin_server_full(pool, writer, config, Catalog::default()).await
}

/// Raw `service` row (the Task 0 schema, spec section 3) for lifecycle and route tests.
pub struct SeedService<'a> {
    pub id: Uuid,
    pub name: &'a str,
    pub owner: Option<Uuid>,
    /// `shared` | `per_user`
    pub scope: &'a str,
    /// `pending` | `active` | `rejected` | `disabled` | `deleting`
    pub status: &'a str,
    pub shared_secret: Option<&'a str>,
}

pub async fn seed_service(pool: &PgPool, s: &SeedService<'_>) {
    sqlx::query(
        "INSERT INTO service (id, name, owner_user_id, scope, host, port, path_prefix, position, shared_secret, status, created_by, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, 'api.acme.test', 443, '', '{\"type\":\"bearer\"}'::jsonb, $5, $6, 'test', now(), now())",
    )
    .bind(s.id)
    .bind(s.name)
    .bind(s.owner)
    .bind(s.scope)
    .bind(s.shared_secret)
    .bind(s.status)
    .execute(pool)
    .await
    .expect("insert service");
}

/// A `secret_meta` row for a user-owned key (`key` = the service uuid text).
pub async fn seed_user_secret(pool: &PgPool, owner: Uuid, key: &str) {
    seed_user_secret_aged(pool, owner, key, 3600).await
}

/// A user key written just now: inside the reaper's stray-key grace window.
pub async fn seed_fresh_user_secret(pool: &PgPool, owner: Uuid, key: &str) {
    seed_user_secret_aged(pool, owner, key, 0).await
}

async fn seed_user_secret_aged(pool: &PgPool, owner: Uuid, key: &str, age_secs: i32) {
    sqlx::query(
        "INSERT INTO secret_meta (owner_user_id, key, mode, external_ref, version, updated_at, updated_by) \
         VALUES ($1, $2, 'managed', NULL, 1, now() - make_interval(secs => $3), 'test')",
    )
    .bind(owner)
    .bind(key)
    .bind(f64::from(age_secs))
    .execute(pool)
    .await
    .expect("insert secret_meta");
}

/// A shared managed `secret_meta` row.
pub async fn seed_shared_secret(pool: &PgPool, key: &str) {
    sqlx::query(
        "INSERT INTO secret_meta (owner_user_id, key, mode, external_ref, version, updated_at, updated_by) \
         VALUES (NULL, $1, 'managed', NULL, 1, now(), 'test')",
    )
    .bind(key)
    .execute(pool)
    .await
    .expect("insert shared secret_meta");
}

/// A shared EXTERNAL `secret_meta` row (`external_ref` such as `k8s:acme-creds#token`).
pub async fn seed_external_secret(pool: &PgPool, key: &str, external_ref: &str) {
    sqlx::query(
        "INSERT INTO secret_meta (owner_user_id, key, mode, external_ref, version, updated_at, updated_by) \
         VALUES (NULL, $1, 'external', $2, 1, now(), 'test')",
    )
    .bind(key)
    .bind(external_ref)
    .execute(pool)
    .await
    .expect("insert external secret_meta");
}

async fn admin_server(
    pool: PgPool,
    catalog: Catalog,
    keyring: KeyRing,
    turns: Arc<kubeclaw_coordinator::turn::control::TurnControl>,
) -> std::net::SocketAddr {
    let policy = Arc::new(SqlPolicyEngine::new(pool.clone()));
    admin_server_with_policy(pool, policy, catalog, keyring, turns).await
}

async fn admin_server_with_policy(
    pool: PgPool,
    policy: Arc<dyn PolicyEngine>,
    catalog: Catalog,
    keyring: KeyRing,
    turns: Arc<kubeclaw_coordinator::turn::control::TurnControl>,
) -> std::net::SocketAddr {
    let state = Arc::new(AdminState::new(
        Arc::new(LocalAuthenticator::new(pool.clone())),
        policy,
        pool,
        Arc::new(catalog),
        Arc::new(ConnectionRegistry::new()),
        keyring,
        turns,
        kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
        kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
    ));
    let app = admin_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind an ephemeral loopback port");
    let addr = listener
        .local_addr()
        .expect("bound listener has a local addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

/// Captured result of one `kubeclaw-admin` subprocess run.
pub struct CliOutput {
    pub status_ok: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Runs the compiled `kubeclaw-admin` binary with `args` (optionally piping
/// `stdin_input`) and captures trimmed stdout/stderr.
pub fn run_cli(args: &[&str], stdin_input: Option<&str>) -> CliOutput {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kubeclaw-admin"));
    cmd.args(args);
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    if stdin_input.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    let mut child = cmd.spawn().expect("spawn kubeclaw-admin");
    if let Some(input) = stdin_input {
        child
            .stdin
            .take()
            .expect("piped stdin")
            .write_all(input.as_bytes())
            .expect("write to kubeclaw-admin stdin");
    }
    let output = child
        .wait_with_output()
        .expect("wait for kubeclaw-admin to exit");
    CliOutput {
        status_ok: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).trim().to_string(),
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
    }
}

/// HTTP login against the admin server (the CLI path is `run_cli`'s `login`).
pub async fn http_login(addr: std::net::SocketAddr, username: &str, password: &str) -> String {
    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/v1/session"))
        .json(&serde_json::json!({ "type": "local", "username": username, "password": password }))
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let body = resp.text().await.unwrap();
    let v: serde_json::Value = serde_json::from_str(&body).unwrap_or_else(|e| {
        panic!("login of {username:?} answered {status} with a non-JSON body {body:?}: {e}")
    });
    v["token"]
        .as_str()
        .unwrap_or_else(|| {
            panic!("login of {username:?} answered {status} without a token: {body}")
        })
        .to_string()
}

/// Grants `resource` to `principal` AND to `channel_instance`'s ceiling --
/// effective access is grants ∩ ceiling (architecture §7 step 6). MOVED from
/// `capability_tools.rs`.
pub async fn grant_both(
    pool: &PgPool,
    principal: &PrincipalId,
    channel_instance: &str,
    resource: &str,
) {
    grant_role(pool, "user", &principal.0.to_string(), "invoke", resource).await;
    grant_role(
        pool,
        "channel_instance",
        channel_instance,
        "invoke",
        resource,
    )
    .await;
}

/// MOVED from `capability_tools.rs`.
pub async fn seed_capability(pool: &PgPool, name: &str, endpoint: &str, hooks: &[&str]) {
    sqlx::query(
        "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks) \
         VALUES ($1, $2, $3, '{}', $4)",
    )
    .bind(name)
    .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
    .bind(endpoint)
    .bind(hooks)
    .execute(pool)
    .await
    .expect("insert capability_manifest");
}

/// An `McpTool` named `name`. MOVED from `capability_tools.rs`.
pub fn tool(name: &str) -> kubeclaw_coordinator::McpTool {
    kubeclaw_coordinator::McpTool {
        name: name.to_string(),
        description: "d".to_string(),
        input_schema: serde_json::json!({"type": "object"}),
        title: None,
        output_schema: None,
        annotations: None,
    }
}

/// A registry tool row (no workspace, 30 s timeout). MOVED from
/// `builtin_result_shape.rs`.
pub async fn insert_tool(pool: &PgPool, name: &str) {
    sqlx::query(
        "INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace) \
         VALUES ($1, $2, $3, '{}'::jsonb, '{}', '{}'::jsonb, 30, false)",
    )
    .bind(name)
    .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
    .bind(format!("test tool {name}"))
    .execute(pool)
    .await
    .expect("insert tool_manifest");
}

/// One scripted `tool_use` LLM turn. MOVED from `builtin_result_shape.rs`.
pub fn tool_call(id: &str, name: &str, args: serde_json::Value) -> Vec<StreamEvent> {
    vec![
        StreamEvent::ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments: args,
        },
        StreamEvent::End {
            stop_reason: "tool_use".into(),
        },
    ]
}

/// The closing text turn. MOVED from `builtin_result_shape.rs`.
pub fn done() -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta("done".to_string()),
        StreamEvent::End {
            stop_reason: "end_turn".into(),
        },
    ]
}

/// The whole `tool_result` block answering `tool_use_id` in `req`.
pub fn result_block(
    req: &kubeclaw_coordinator::llm::CompletionRequest,
    tool_use_id: &str,
) -> serde_json::Value {
    req.messages
        .iter()
        .flat_map(|m| m.content.as_array().into_iter().flatten())
        .find(|b| b["type"] == "tool_result" && b["tool_use_id"] == tool_use_id)
        .unwrap_or_else(|| panic!("no tool_result for {tool_use_id}: {:?}", req.messages))
        .clone()
}

/// The string content of the `tool_result` block answering `tool_use_id` in
/// `req`. MOVED from `builtin_result_shape.rs` (now built on `result_block`).
pub fn result_text(
    req: &kubeclaw_coordinator::llm::CompletionRequest,
    tool_use_id: &str,
) -> String {
    result_block(req, tool_use_id)["content"]
        .as_str()
        .expect("tool_result content is a string")
        .to_string()
}

/// What a turn's terminal `send_end` carried.
#[derive(Debug, Clone)]
pub struct EndRecord {
    pub turn_id: String,
    pub text: String,
    pub error: Option<String>,
    /// The wire error code when the End came through `send_end_coded`; `None` for `send_end`.
    pub code: Option<String>,
    pub rich: OutboundRich,
}

/// An `OutboundSink` that records every `send_end` (and answers `Delivered`).
#[derive(Default)]
pub struct RecordingSink {
    ends: std::sync::Mutex<Vec<EndRecord>>,
    starts: std::sync::Mutex<Vec<String>>,
}

impl RecordingSink {
    pub fn ends(&self) -> Vec<EndRecord> {
        self.ends.lock().unwrap().clone()
    }
    pub fn last_end(&self) -> EndRecord {
        self.ends().pop().expect("the turn never reached send_end")
    }
    /// The turn id of every `send_start`, in order.
    pub fn starts(&self) -> Vec<String> {
        self.starts.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl OutboundSink for RecordingSink {
    fn bind_turn(&self, _turn_id: &str, _instance_id: &str) {}
    async fn send_start(&self, turn_id: &str, _conversation_ref: &str) -> anyhow::Result<()> {
        self.starts.lock().unwrap().push(turn_id.to_string());
        Ok(())
    }
    async fn send_chunk(&self, _turn_id: &str, _text_delta: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_end(
        &self,
        turn_id: &str,
        text: &str,
        error: Option<String>,
        rich: OutboundRich,
    ) -> anyhow::Result<kubeclaw_coordinator::RouteOutcome> {
        self.ends.lock().unwrap().push(EndRecord {
            turn_id: turn_id.to_string(),
            text: text.to_string(),
            error,
            code: None,
            rich,
        });
        Ok(kubeclaw_coordinator::RouteOutcome::Delivered)
    }
    async fn send_end_coded(
        &self,
        turn_id: &str,
        code: &str,
        message: &str,
    ) -> anyhow::Result<kubeclaw_coordinator::RouteOutcome> {
        self.ends.lock().unwrap().push(EndRecord {
            turn_id: turn_id.to_string(),
            text: String::new(),
            error: Some(message.to_string()),
            code: Some(code.to_string()),
            rich: OutboundRich::default(),
        });
        Ok(kubeclaw_coordinator::RouteOutcome::Delivered)
    }
    async fn send_end_coded_with_failures(
        &self,
        turn_id: &str,
        code: &str,
        message: &str,
        tool_failures: Vec<kubeclaw_proto::channel::ToolFailure>,
    ) -> anyhow::Result<kubeclaw_coordinator::RouteOutcome> {
        self.ends.lock().unwrap().push(EndRecord {
            turn_id: turn_id.to_string(),
            text: String::new(),
            error: Some(message.to_string()),
            code: Some(code.to_string()),
            rich: OutboundRich {
                tool_failures,
                ..Default::default()
            },
        });
        Ok(kubeclaw_coordinator::RouteOutcome::Delivered)
    }
}

/// `test_deps` with a real keyring (capability tools need one), the given
/// LLM, capability client and sink. Registry tools: set `deps.jobs` after.
pub fn rich_deps(
    pool: PgPool,
    llm: Arc<dyn kubeclaw_coordinator::llm::LlmProvider>,
    capabilities: Arc<dyn kubeclaw_coordinator::CapabilityClient>,
    outbound: Arc<dyn OutboundSink>,
) -> TurnDeps {
    TurnDeps {
        services: Default::default(),
        usage: Default::default(),
        egress_tag_grace: Default::default(),
        llm,
        capabilities,
        outbound,
        keyring: Some(KeyRing::generate("rich")),
        ..test_deps(pool)
    }
}

/// The next `OutboundEnd` on an adapter-side receiver, skipping starts/chunks.
pub fn next_outbound_end(
    rx: &mut tokio::sync::mpsc::Receiver<
        Result<kubeclaw_proto::channel::CoordinatorMsg, tonic::Status>,
    >,
) -> Option<kubeclaw_proto::channel::OutboundEnd> {
    while let Ok(m) = rx.try_recv() {
        if let Some(kubeclaw_proto::channel::coordinator_msg::Payload::OutboundEnd(e)) =
            m.unwrap().payload
        {
            return Some(e);
        }
    }
    None
}

/// An LLM whose every `complete` call announces its number on `started`, then waits for a permit
/// on `release` before answering "reply N" -- so a test decides exactly when each turn may finish
/// (no sleeps). With no permit ever added it is a STALLED LLM: `started.recv()` is "the turn
/// reached the LLM", and nothing completes.
pub struct GatedLlm {
    pub started: tokio::sync::mpsc::UnboundedSender<usize>,
    pub release: Arc<tokio::sync::Semaphore>,
    pub calls: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl kubeclaw_coordinator::LlmProvider for GatedLlm {
    async fn complete(
        &self,
        _req: kubeclaw_coordinator::llm::CompletionRequest,
    ) -> anyhow::Result<kubeclaw_coordinator::llm::CompletionStream> {
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        let _ = self.started.send(n);
        self.release
            .acquire()
            .await
            .expect("semaphore open")
            .forget();
        let events = vec![
            StreamEvent::TextDelta(format!("reply {n}")),
            StreamEvent::End {
                stop_reason: "end_turn".to_string(),
            },
        ];
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }
}

pub fn gated() -> (
    Arc<GatedLlm>,
    tokio::sync::mpsc::UnboundedReceiver<usize>,
    Arc<tokio::sync::Semaphore>,
) {
    let (started_tx, started) = tokio::sync::mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let llm = Arc::new(GatedLlm {
        started: started_tx,
        release: release.clone(),
        calls: Default::default(),
    });
    (llm, started, release)
}

/// `seed_capability` with a `uses` declaration (e.g. `json!({"tasks": true})`).
pub async fn seed_capability_with_uses(
    pool: &PgPool,
    name: &str,
    endpoint: &str,
    uses: serde_json::Value,
) {
    sqlx::query(
        "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses) \
         VALUES ($1, $2, $3, '{}', '{}', $4)",
    )
    .bind(name)
    .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
    .bind(endpoint)
    .bind(&uses)
    .execute(pool)
    .await
    .expect("insert capability_manifest");
}

/// The capability's service principal `svc:<capability>` (kind `service`, active).
pub async fn seed_service_principal(pool: &PgPool, capability: &str) -> PrincipalId {
    let id = Uuid::new_v4();
    sqlx::query(
        r#"INSERT INTO "user" (id, username, kind, status) VALUES ($1, $2, 'service', 'active')"#,
    )
    .bind(id)
    .bind(format!("svc:{capability}"))
    .execute(pool)
    .await
    .expect("insert service principal");
    PrincipalId(id)
}

/// A result `_meta` object declaring one task.
pub fn slow_task_meta(
    external_id: &str,
    deadline_seconds: u64,
    description: &str,
) -> serde_json::Value {
    serde_json::json!({"kubeclaw/task": {
        "external_id": external_id, "deadline_seconds": deadline_seconds, "description": description}})
}

/// What `task_world` built: alice, her conversation `c1` on `chan-1`, and `svc:echo` (nil when absent).
pub struct TaskWorld {
    pub principal: PrincipalId,
    pub conv: kubeclaw_store::conversation::ConversationId,
    pub svc: PrincipalId,
}

/// The shared world of the G5b suites: user `alice` granted `capability:echo` (grants ∩ ceiling), channel
/// `chan-1`, capability `echo` declaring `uses` (endpoint `http://echo.test/mcp`), its service principal when
/// `with_svc`, and conversation `c1`.
pub async fn task_world(pool: &PgPool, uses: serde_json::Value, with_svc: bool) -> TaskWorld {
    let principal = insert_user(pool, "alice").await;
    insert_channel(pool, "chan-1").await;
    seed_capability_with_uses(pool, "echo", "http://echo.test/mcp", uses).await;
    let svc = if with_svc {
        seed_service_principal(pool, "echo").await
    } else {
        PrincipalId(Uuid::nil())
    };
    grant_both(pool, &principal, "chan-1", "capability:echo").await;
    let conv = load_or_create_conversation(pool, "chan-1", "c1")
        .await
        .unwrap();
    TaskWorld {
        principal,
        conv,
        svc,
    }
}

/// Creates a task row through the store (the conversation is created if needed). `refuse = Some(reason)` makes it
/// born cancelled; the returned row is whatever was stored.
pub async fn create_task_row(
    pool: &PgPool,
    principal: PrincipalId,
    channel: &str,
    conv_ref: &str,
    capability: &str,
    external_id: &str,
    refuse: Option<&'static str>,
) -> kubeclaw_store::task::TaskRow {
    use kubeclaw_store::task::{create_task, CreateOutcome, NewTask};
    let conv = load_or_create_conversation(pool, channel, conv_ref)
        .await
        .unwrap();
    match create_task(
        pool,
        &NewTask {
            scope_from: None,
            budget: None,
            max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
            source: "capability",
            id: None,
            global_cap: None,
            capability,
            external_id,
            principal,
            channel_instance: channel,
            conversation_ref: conv_ref,
            conversation_id: conv.0,
            origin_turn_id: "turn-0",
            description: &format!("task {external_id}"),
            deadline_seconds: 3600,
            refuse,
            origin_tool: None,
            parent: None,
        },
    )
    .await
    .unwrap()
    {
        CreateOutcome::Created(r) => r,
        CreateOutcome::Refused { row, .. } => row,
        other => panic!("{other:?}"),
    }
}

/// A running task of `echo` on `chan-1`.
pub async fn running_task(
    pool: &PgPool,
    principal: PrincipalId,
    conv_ref: &str,
    ext: &str,
) -> kubeclaw_store::task::TaskRow {
    create_task_row(pool, principal, "chan-1", conv_ref, "echo", ext, None).await
}

/// A task of `echo` on `chan-1` completed with `content`: delivery pending, due now.
pub async fn completed_task(
    pool: &PgPool,
    principal: PrincipalId,
    conv_ref: &str,
    ext: &str,
    content: serde_json::Value,
    is_error: bool,
) -> kubeclaw_store::task::TaskRow {
    running_task(pool, principal, conv_ref, ext).await;
    match kubeclaw_store::task::complete_task(
        pool,
        "capability",
        "echo",
        ext,
        &content,
        is_error,
        kubeclaw_store::task::ResultFiltered::None,
    )
    .await
    .unwrap()
    {
        kubeclaw_store::task::CompleteOutcome::Completed(r) => r,
        other => panic!("{other:?}"),
    }
}

/// A registry tool row declaring `background` (G5c) with the given `uses`; 30 s `timeout_seconds` (ignored).
pub async fn insert_background_tool(
    pool: &PgPool,
    name: &str,
    deadline_seconds: i32,
    uses: serde_json::Value,
) {
    sqlx::query(
        "INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, \
         timeout_seconds, needs_workspace, uses, background_deadline_seconds) \
         VALUES ($1, $2, $3, '{}'::jsonb, '{}', '{}'::jsonb, 30, false, $4, $5)",
    )
    .bind(name)
    .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
    .bind(format!("background test tool {name}"))
    .bind(&uses)
    .bind(deadline_seconds)
    .execute(pool)
    .await
    .expect("insert background tool_manifest");
}

/// A running JOB row through the store, exactly as the start sequence writes it (`global_cap` 1000);
/// `refuse` makes it born cancelled (and born reaped).
pub async fn create_job_row(
    pool: &PgPool,
    principal: PrincipalId,
    channel: &str,
    conv_ref: &str,
    tool: &str,
    refuse: Option<&'static str>,
) -> kubeclaw_store::task::TaskRow {
    use kubeclaw_store::task::{create_task, job_external_id, CreateOutcome, NewTask};
    let conv = load_or_create_conversation(pool, channel, conv_ref)
        .await
        .unwrap();
    let id = Uuid::new_v4();
    let ext = job_external_id(id);
    match create_task(
        pool,
        &NewTask {
            scope_from: None,
            budget: None,
            max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
            source: "job",
            id: Some(id),
            global_cap: Some(1000),
            capability: tool,
            external_id: &ext,
            principal,
            channel_instance: channel,
            conversation_ref: conv_ref,
            conversation_id: conv.0,
            origin_turn_id: "turn-0",
            description: &format!("background tool {tool}"),
            deadline_seconds: 3600,
            refuse,
            origin_tool: None,
            parent: None,
        },
    )
    .await
    .unwrap()
    {
        CreateOutcome::Created(r) => r,
        CreateOutcome::Refused { row, .. } => row,
        other => panic!("{other:?}"),
    }
}

/// A job of `tool` on `chan-1` completed with `content` (source-qualified `complete_task`): delivery pending, due now.
pub async fn completed_job(
    pool: &PgPool,
    principal: PrincipalId,
    conv_ref: &str,
    tool: &str,
    content: serde_json::Value,
    is_error: bool,
) -> kubeclaw_store::task::TaskRow {
    let row = create_job_row(pool, principal, "chan-1", conv_ref, tool, None).await;
    match kubeclaw_store::task::complete_task(
        pool,
        "job",
        tool,
        &row.external_id,
        &content,
        is_error,
        kubeclaw_store::task::ResultFiltered::None,
    )
    .await
    .unwrap()
    {
        kubeclaw_store::task::CompleteOutcome::Completed(r) => r,
        other => panic!("{other:?}"),
    }
}

/// The code of a gateway error body: the message prefix before the first `:` (both shapes carry it in `message`).
pub fn gateway_code(body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| {
            v["error"]["message"]
                .as_str()
                .map(|m| m.split(':').next().unwrap_or("").to_string())
        })
        .unwrap_or_default()
}

/// An (unsigned) SA-token-shaped JWT. The exchange pre-check never verifies the signature; TokenReview does, and the
/// integration suites fake TokenReview.
pub fn sa_token(payload: serde_json::Value) -> String {
    use base64::Engine as _;
    let b64 = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
    format!(
        "{}.{}.{}",
        b64(br#"{"alg":"RS256","kid":"k"}"#),
        b64(payload.to_string().as_bytes()),
        b64(b"sig")
    )
}

/// Claims of a projected SA token for `system:serviceaccount:<ns>:<sa>`, expiring `expires_in_secs` after the REAL
/// now (the exchange's unix clock is the real one).
pub fn sa_claims(
    namespace: &str,
    service_account: &str,
    expires_in_secs: i64,
) -> serde_json::Value {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    serde_json::json!({
        "aud": ["kubeclaw"], "exp": now + expires_in_secs, "iat": now,
        "sub": format!("system:serviceaccount:{namespace}:{service_account}"),
    })
}

/// The admin API's JSON error body (`{"code","message",...}`, forgejo #22). Panics on a body that is not that shape, so a
/// route that regresses to plain text fails the test loudly.
pub async fn admin_error(resp: reqwest::Response) -> serde_json::Value {
    let status = resp.status();
    let text = resp.text().await.unwrap();
    let v: serde_json::Value = serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("{status} body is not JSON ({e}): {text:?}"));
    assert!(v["code"].is_string(), "{status} body lacks a code: {text}");
    assert!(
        v["message"].is_string(),
        "{status} body lacks a message: {text}"
    );
    v
}

/// Just the `message` of [`admin_error`].
pub async fn admin_error_message(resp: reqwest::Response) -> String {
    admin_error(resp).await["message"]
        .as_str()
        .unwrap()
        .to_string()
}

/// G6: a launcher over `deps`, wired into `state` as the production binary does (`Weak` in the gateway, the `Arc` returned for the test to
/// keep alive). `deps.live_turns` must be the SAME `Arc` the gateway was built with.
#[allow(dead_code)]
pub fn wire_launcher(
    state: &kubeclaw_coordinator::gateway::GatewayState,
    deps: TurnDeps,
) -> Arc<kubeclaw_coordinator::turn::agent::launcher::TurnAgentLauncher> {
    let launcher = Arc::new(
        kubeclaw_coordinator::turn::agent::launcher::TurnAgentLauncher::new(Arc::new(deps)),
    );
    let as_dyn: Arc<dyn kubeclaw_coordinator::turn::agent::launcher::AgentLauncher> =
        launcher.clone();
    state
        .set_agents(Arc::downgrade(&as_dyn))
        .expect("the launcher is set once");
    let approver: Arc<dyn kubeclaw_coordinator::gateway::GatewayApprover> = launcher.clone();
    state
        .set_approver(Arc::downgrade(&approver))
        .expect("the approver is set once");
    launcher
}

/// C7: the nested-call approver over `deps` (the SAME `Arc` the turns run with), wired into `state` as the production binary does.
#[allow(dead_code)]
pub fn wire_approver(
    state: &kubeclaw_coordinator::gateway::GatewayState,
    deps: Arc<TurnDeps>,
) -> Arc<kubeclaw_coordinator::turn::agent::launcher::TurnAgentLauncher> {
    let launcher =
        Arc::new(kubeclaw_coordinator::turn::agent::launcher::TurnAgentLauncher::new(deps));
    let approver: Arc<dyn kubeclaw_coordinator::gateway::GatewayApprover> = launcher.clone();
    state
        .set_approver(Arc::downgrade(&approver))
        .expect("the approver is set once");
    launcher
}

/// `/approve CODE` or `/deny CODE` for a live approval of `key`'s conversation, as the chat command decides it (the row's conditional
/// write; the registry no longer decides). `Err` for every failure, as the one failure text.
pub async fn decide_code(
    deps: &TurnDeps,
    key: &kubeclaw_coordinator::turn::control::SlotKey,
    owner: &kubeclaw_coordinator::turn::control::Owner,
    code: &str,
    decision: kubeclaw_coordinator::turn::approval::Decision,
) -> Result<(), kubeclaw_coordinator::turn::approval::NoMatch> {
    // The prompt reaches the user before the row exists; a decision before the row is a no-match, so wait for it.
    until_row_exists(|| deps.turn_control.approvals().unpublished(key)).await;
    let decided = kubeclaw_coordinator::turn::approval_decide::decide_live_code(
        deps,
        &key.channel_instance,
        &key.conversation_ref,
        owner,
        code,
        decision,
    )
    .await;
    decided
        .then_some(())
        .ok_or(kubeclaw_coordinator::turn::approval::NoMatch)
}

/// One decision of approval `id` through the row's conditional write, as `surface` makes it. On a commit the owner's gate (this
/// process's) is woken and the resolution announced, as the routes do.
pub async fn decide_row(
    deps: &TurnDeps,
    id: Uuid,
    decider: kubeclaw_store::approval_request::Decider,
    check: kubeclaw_store::approval_request::Check<'_>,
    digest: &str,
    decision: kubeclaw_coordinator::turn::approval::Decision,
    surface: kubeclaw_coordinator::turn::approval::Surface,
) -> kubeclaw_store::approval_request::LiveOutcome {
    use kubeclaw_coordinator::turn::approval_decide::Fields;
    until_row_exists(|| deps.turn_control.approvals().unpublished_id(id)).await;
    let fields = Fields::of(decision, &surface, "chan-1");
    let live = fields.live(id, decider, check, Some(digest));
    let out = kubeclaw_store::approval_request::decide_live(&deps.pool, &live)
        .await
        .expect("decide_live");
    if let kubeclaw_store::approval_request::LiveOutcome::Decided(row) = &out {
        kubeclaw_coordinator::turn::approval_wait::decided_here(
            &deps.turn_control,
            &deps.pool,
            row,
        );
    }
    out
}

/// Polls (bounded) while `unpublished()` holds.
async fn until_row_exists(unpublished: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while unpublished() {
        assert!(
            std::time::Instant::now() < deadline,
            "the approval row never appeared"
        );
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
}

/// A Task-mode delegation as the gateway's `/v1/tasks/:id/delegation` route mints it for `parent` (a running capability task):
/// `sub` the parent's principal, `via` `capability:<capability>`, the parent's channel and conversation, depth 1, no turn and no run,
/// `epoch` the service principal's token epoch at mint. Valid for two minutes.
#[allow(dead_code)]
pub fn task_token(
    ring: &kubeclaw_broker::KeyRing,
    parent: &kubeclaw_store::task::TaskRow,
    capability: &str,
    epoch: i32,
) -> String {
    use kubeclaw_broker::{DelegationClaims, DelegationMode};
    ring.mint_delegation(
        &DelegationClaims {
            tree: None,
            cid: None,
            agent_run: None,
            guard_hops: None,
            sub: parent.principal.0.to_string(),
            via: format!("capability:{capability}"),
            mode: DelegationMode::Task,
            turn_id: None,
            channel_instance: Some(parent.channel_instance.clone()),
            conversation_ref: Some(parent.conversation_ref.clone()),
            depth: 1,
            epoch: Some(epoch),
            task_id: Some(parent.id.0.to_string()),
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
        },
        std::time::Duration::from_secs(120),
    )
    .expect("a task delegation mints")
}

/// Binds a turn-mode claim set to a call opened NOW on `live` for its turn, through the same `open_call` the coordinator's mint sites
/// use; the guard is held for the rest of the test, like a call that never returns. A turn that is not live keeps its stand-in id (the
/// gateway refuses it as an ended turn before it reads the id).
pub fn bind_call(
    live: &Arc<kubeclaw_coordinator::turn::live::LiveTurns>,
    claims: &mut kubeclaw_broker::DelegationClaims,
) {
    if claims.mode != kubeclaw_broker::DelegationMode::Turn {
        return;
    }
    if let Some(call) = claims.turn_id.as_deref().and_then(|t| live.open_call(t)) {
        claims.cid = Some(call.cid().to_string());
        std::mem::forget(call);
    }
}
