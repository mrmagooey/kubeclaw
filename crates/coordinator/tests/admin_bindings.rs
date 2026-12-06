//! Integration tests for the binding admin routes (Task 14,
//! docs/specs/2026-09-25-v2-registry-authz.md A7/A9/A12/A13/A14).
//!
//! Fixture helpers are copied from `tests/admin_roles.rs` (Task 13, the
//! freshest model), per that file's own stated convention -- each file
//! under `tests/` compiles as its own crate, so there is no shared
//! `tests/support` module to import a common set of helpers from.

use kubeclaw_broker::{Catalog, KeyRing};
use kubeclaw_coordinator::{admin_router, AdminState, ConnectionRegistry, LocalAuthenticator};
use kubeclaw_policy::{AuthzRequest, Decision, PermissionSet, PolicyEngine, SqlPolicyEngine};
use kubeclaw_store::rbac;
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

// -- fixture helpers, copied from admin_roles.rs's own stated convention --

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    shared_log_buf();
    kubeclaw_test_support::fresh_db().await
}

async fn seed_local_user(pool: &PgPool, username: &str, password: &str) -> PrincipalId {
    use argon2::password_hash::rand_core::OsRng;
    use argon2::password_hash::{PasswordHasher, SaltString};
    use argon2::Argon2;
    let salt = SaltString::generate(&mut OsRng);
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .unwrap()
        .to_string();
    let id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status, password_hash) VALUES ($1, 'active', $2) RETURNING id"#,
    )
    .bind(username)
    .bind(&hash)
    .fetch_one(pool)
    .await
    .expect("insert local user");
    PrincipalId(id)
}

async fn grant(pool: &PgPool, principal: &PrincipalId, verb: &str, resource: &str) {
    let role_id = Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
        .bind(role_id)
        .bind(format!("test-role-{role_id}"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, $2, $3)")
        .bind(role_id)
        .bind(verb)
        .bind(resource)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
    )
    .bind(role_id)
    .bind(principal.0.to_string())
    .execute(pool)
    .await
    .unwrap();
}

async fn spawn_admin_server(pool: PgPool, catalog: Catalog) -> std::net::SocketAddr {
    spawn_admin_server_with_policy(pool.clone(), catalog, Arc::new(SqlPolicyEngine::new(pool)))
        .await
}

/// Same as `spawn_admin_server`, but with a caller-supplied `PolicyEngine`
/// -- lets a test swap in a wrapper that behaves like a real
/// `SqlPolicyEngine` for `authorize` (so `require_admin_grant` still
/// passes) while forcing `effective_grants` to fail, to exercise the
/// escalation guard's own error path.
async fn spawn_admin_server_with_policy(
    pool: PgPool,
    catalog: Catalog,
    policy: Arc<dyn PolicyEngine>,
) -> std::net::SocketAddr {
    let state = Arc::new(AdminState::new(
        Arc::new(LocalAuthenticator::new(pool.clone())),
        policy,
        pool,
        Arc::new(catalog),
        Arc::new(ConnectionRegistry::new()),
        KeyRing::generate("k1"),
        Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
        kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
        kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
    ));
    let app = admin_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

/// Delegates `authorize` to a real `SqlPolicyEngine` (so
/// `require_admin_grant` still passes, using the real DB-backed grant
/// check) but makes `effective_grants` fail unconditionally -- simulating a
/// DB error inside a route's OWN `effective_grants` call (the escalation
/// guard's dominance check).
struct FailingEffectiveGrants {
    inner: SqlPolicyEngine,
    /// Off until the test has logged in: the login's session object (`POST /v1/session`) reads the effective grants too.
    armed: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait::async_trait]
impl PolicyEngine for FailingEffectiveGrants {
    async fn authorize(&self, req: &AuthzRequest) -> anyhow::Result<Decision> {
        self.inner.authorize(req).await
    }

    async fn effective_grants(&self, principal: PrincipalId) -> anyhow::Result<PermissionSet> {
        if !self.armed.load(std::sync::atomic::Ordering::SeqCst) {
            return self.inner.effective_grants(principal).await;
        }
        anyhow::bail!("simulated effective_grants failure")
    }
}

async fn login(
    client: &reqwest::Client,
    addr: std::net::SocketAddr,
    username: &str,
    password: &str,
) -> String {
    client
        .post(format!("http://{addr}/v1/session"))
        .json(&json!({ "type": "local", "username": username, "password": password }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string()
}

/// A `tracing_subscriber::fmt::MakeWriter` that captures formatted log
/// lines into a shared buffer instead of stdout -- copied from
/// `tests/admin_roles.rs`'s `CapturingWriter`/`shared_log_buf`, same reason:
/// every test here drives the same `tracing::info!` call sites in
/// `binding_routes.rs`, and `tracing-core`'s per-call-site `Interest`
/// caching makes a per-test scoped subscriber flaky under parallel tests.
#[derive(Clone, Default)]
struct CapturingWriter(Arc<std::sync::Mutex<Vec<u8>>>);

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

fn shared_log_buf() -> Arc<std::sync::Mutex<Vec<u8>>> {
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

async fn put_role(
    client: &reqwest::Client,
    addr: std::net::SocketAddr,
    token: &str,
    name: &str,
    permissions: Value,
) {
    let resp = client
        .put(format!("http://{addr}/admin/roles/{name}"))
        .bearer_auth(token)
        .json(&json!({ "permissions": permissions }))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "seeding role {name} failed: {:?}",
        resp.status()
    );
}

/// Seeds a `channel_manifest`/`channel_instance` row pair directly (the
/// registry routes are out of scope for this task) so a test has a real
/// `channel_instance` subject to bind against.
async fn seed_channel_instance(pool: &PgPool, id: &str) {
    let image = format!("ghcr.io/x/http@sha256:{}", "0".repeat(64));
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ('http', $1, 'brokered', 'none', '{}'::jsonb) ON CONFLICT (type) DO NOTHING",
    )
    .bind(&image)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO channel_instance (id, type, config) VALUES ($1, 'http', '{}'::jsonb)")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
}

// -- end shared fixture --

/// A9, the escalation guard for `POST /admin/bindings`, checked uniformly
/// across all three subject kinds (the property under test: `user` and
/// `group` are grantors that could otherwise circumvent the same guard
/// `channel_instance` is checked against). For each kind, a FRESH
/// `admin:roles`-only actor is refused (403) binding a role granting
/// `invoke tool:x` -- which the actor does not hold -- and then, once
/// granted `invoke tool:x` directly, succeeds (positive control). Mutation
/// that must make this fail: delete the `dominance_check` closure from
/// `create_binding_route`.
#[tokio::test]
async fn binding_escalation_guard_applies_uniformly_to_user_group_and_channel_instance_subjects() {
    let (pool, _c) = test_pool().await;

    // A single wide-role every kind binds to, minted by a superuser fixture
    // row directly (put_role_route's own escalation guard would otherwise
    // block even creating this role from a non-superuser actor).
    let wide_role_id: Uuid =
        sqlx::query_scalar("INSERT INTO role (name) VALUES ('wide-role') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', 'tool:*')",
    )
    .bind(wide_role_id)
    .execute(&pool)
    .await
    .unwrap();

    seed_channel_instance(&pool, "inst-guard").await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();

    for (kind, subject, username) in [
        ("user", "guard-target-user".to_string(), "guard-actor-user"),
        (
            "group",
            "guard-target-group".to_string(),
            "guard-actor-group",
        ),
        (
            "channel_instance",
            "inst-guard".to_string(),
            "guard-actor-channel",
        ),
    ] {
        if kind == "user" {
            seed_local_user(&pool, &subject, "correct-horse-battery-99").await;
        }
        let principal = seed_local_user(&pool, username, "correct-horse-battery-98").await;
        grant(&pool, &principal, "admin", "admin:roles").await;
        let token = login(&client, addr, username, "correct-horse-battery-98").await;

        let refused = client
            .post(format!("http://{addr}/admin/bindings"))
            .bearer_auth(&token)
            .json(&json!({"role": "wide-role", "subject_kind": kind, "subject": subject}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            refused.status(),
            reqwest::StatusCode::FORBIDDEN,
            "kind {kind}: an admin:roles-only actor must not be able to bind a role granting invoke tool:*"
        );

        grant(&pool, &principal, "invoke", "tool:*").await;
        let allowed = client
            .post(format!("http://{addr}/admin/bindings"))
            .bearer_auth(&token)
            .json(&json!({"role": "wide-role", "subject_kind": kind, "subject": subject}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            allowed.status(),
            reqwest::StatusCode::CREATED,
            "kind {kind}: an actor who holds invoke tool:* must be able to bind it"
        );
    }
}

/// A11/A12, the security property under test: only a superuser (holding
/// the literal `admin:*` grant) can bind role `admin` to a user; an
/// `admin:roles`-only actor is refused with 403. Positive control is the
/// superuser's own bind succeeding.
#[tokio::test]
async fn binding_the_admin_role_requires_a_superuser() {
    let (pool, _c) = test_pool().await;
    let admin_role_id: Uuid =
        sqlx::query_scalar("INSERT INTO role (name) VALUES ('admin') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'admin', 'admin:*')",
    )
    .bind(admin_role_id)
    .execute(&pool)
    .await
    .unwrap();

    let weak = seed_local_user(&pool, "weak-binder", "correct-horse-battery-40").await;
    grant(&pool, &weak, "admin", "admin:roles").await;
    let superuser = seed_local_user(&pool, "super-binder", "correct-horse-battery-41").await;
    grant(&pool, &superuser, "admin", "admin:*").await;

    seed_local_user(&pool, "future-admin-1", "correct-horse-battery-42").await;
    seed_local_user(&pool, "future-admin-2", "correct-horse-battery-43").await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let weak_token = login(&client, addr, "weak-binder", "correct-horse-battery-40").await;
    let super_token = login(&client, addr, "super-binder", "correct-horse-battery-41").await;

    let refused = client
        .post(format!("http://{addr}/admin/bindings"))
        .bearer_auth(&weak_token)
        .json(&json!({"role": "admin", "subject_kind": "user", "subject": "future-admin-1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        refused.status(),
        reqwest::StatusCode::FORBIDDEN,
        "a non-superuser admin:roles holder must not be able to bind the admin role"
    );

    let allowed = client
        .post(format!("http://{addr}/admin/bindings"))
        .bearer_auth(&super_token)
        .json(&json!({"role": "admin", "subject_kind": "user", "subject": "future-admin-2"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        allowed.status(),
        reqwest::StatusCode::CREATED,
        "a superuser must be able to bind the admin role"
    );
}

/// The DELETE-side half of A9 (controller ruling: deleting a binding is
/// escalation-guarded the same as creating one). An actor who does not
/// dominate the role's permissions is refused (403) deleting a binding to
/// it; an actor who does dominate it (positive control) succeeds.
#[tokio::test]
async fn deleting_a_binding_requires_dominating_the_role_the_same_as_creating_one() {
    let (pool, _c) = test_pool().await;
    let role_id: Uuid =
        sqlx::query_scalar("INSERT INTO role (name) VALUES ('narrow-target-role') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', 'tool:y')",
    )
    .bind(role_id)
    .execute(&pool)
    .await
    .unwrap();
    let target = seed_local_user(&pool, "delete-target-user", "correct-horse-battery-44").await;
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
    )
    .bind(role_id)
    .bind(target.0.to_string())
    .execute(&pool)
    .await
    .unwrap();

    let weak = seed_local_user(&pool, "weak-deleter", "correct-horse-battery-45").await;
    grant(&pool, &weak, "admin", "admin:roles").await;
    let strong = seed_local_user(&pool, "strong-deleter", "correct-horse-battery-46").await;
    grant(&pool, &strong, "admin", "admin:roles").await;
    grant(&pool, &strong, "invoke", "tool:y").await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let weak_token = login(&client, addr, "weak-deleter", "correct-horse-battery-45").await;
    let strong_token = login(&client, addr, "strong-deleter", "correct-horse-battery-46").await;

    let refused = client
        .delete(item_url(
            addr,
            &[
                "bindings",
                "narrow-target-role",
                "user",
                "delete-target-user",
            ],
        ))
        .bearer_auth(&weak_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        refused.status(),
        reqwest::StatusCode::FORBIDDEN,
        "an actor who does not hold invoke tool:y must not be able to unbind a role granting it"
    );

    let allowed = client
        .delete(item_url(
            addr,
            &[
                "bindings",
                "narrow-target-role",
                "user",
                "delete-target-user",
            ],
        ))
        .bearer_auth(&strong_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        allowed.status(),
        reqwest::StatusCode::NO_CONTENT,
        "an actor who holds invoke tool:y must be able to unbind a role granting it"
    );
}

/// (fu-5, review follow-up) Same property as
/// `deleting_a_binding_requires_dominating_the_role_the_same_as_creating_one`,
/// for subject_kind `group` -- that test only ever covered `user`, leaving
/// the delete-side dominance guard's `group` path unexercised.
#[tokio::test]
async fn deleting_a_group_binding_requires_dominating_the_role_the_same_as_creating_one() {
    let (pool, _c) = test_pool().await;
    let role_id: Uuid = sqlx::query_scalar(
        "INSERT INTO role (name) VALUES ('narrow-target-role-group') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', 'tool:y')",
    )
    .bind(role_id)
    .execute(&pool)
    .await
    .unwrap();
    let group_id: Uuid = sqlx::query_scalar(
        "INSERT INTO \"group\" (name) VALUES ('delete-target-group') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'group', $2)",
    )
    .bind(role_id)
    .bind(group_id.to_string())
    .execute(&pool)
    .await
    .unwrap();

    let weak = seed_local_user(&pool, "weak-deleter-group", "correct-horse-battery-59").await;
    grant(&pool, &weak, "admin", "admin:roles").await;
    let strong = seed_local_user(&pool, "strong-deleter-group", "correct-horse-battery-60").await;
    grant(&pool, &strong, "admin", "admin:roles").await;
    grant(&pool, &strong, "invoke", "tool:y").await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let weak_token = login(
        &client,
        addr,
        "weak-deleter-group",
        "correct-horse-battery-59",
    )
    .await;
    let strong_token = login(
        &client,
        addr,
        "strong-deleter-group",
        "correct-horse-battery-60",
    )
    .await;

    let refused = client
        .delete(item_url(
            addr,
            &[
                "bindings",
                "narrow-target-role-group",
                "group",
                "delete-target-group",
            ],
        ))
        .bearer_auth(&weak_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        refused.status(),
        reqwest::StatusCode::FORBIDDEN,
        "an actor who does not hold invoke tool:y must not be able to unbind a group binding to a role granting it"
    );

    let allowed = client
        .delete(item_url(
            addr,
            &[
                "bindings",
                "narrow-target-role-group",
                "group",
                "delete-target-group",
            ],
        ))
        .bearer_auth(&strong_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        allowed.status(),
        reqwest::StatusCode::NO_CONTENT,
        "an actor who holds invoke tool:y must be able to unbind a group binding to a role granting it"
    );
}

/// (fu-5, review follow-up) Same property, for subject_kind
/// `channel_instance` -- the third and last subject kind the delete-side
/// dominance guard's coverage was missing.
#[tokio::test]
async fn deleting_a_channel_instance_binding_requires_dominating_the_role_the_same_as_creating_one()
{
    let (pool, _c) = test_pool().await;
    seed_channel_instance(&pool, "delete-target-inst").await;
    let role_id: Uuid = sqlx::query_scalar(
        "INSERT INTO role (name) VALUES ('narrow-target-role-chan') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', 'tool:y')",
    )
    .bind(role_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'channel_instance', 'delete-target-inst')",
    )
    .bind(role_id)
    .execute(&pool)
    .await
    .unwrap();

    let weak = seed_local_user(&pool, "weak-deleter-chan", "correct-horse-battery-61").await;
    grant(&pool, &weak, "admin", "admin:roles").await;
    let strong = seed_local_user(&pool, "strong-deleter-chan", "correct-horse-battery-62").await;
    grant(&pool, &strong, "admin", "admin:roles").await;
    grant(&pool, &strong, "invoke", "tool:y").await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let weak_token = login(
        &client,
        addr,
        "weak-deleter-chan",
        "correct-horse-battery-61",
    )
    .await;
    let strong_token = login(
        &client,
        addr,
        "strong-deleter-chan",
        "correct-horse-battery-62",
    )
    .await;

    let refused = client
        .delete(item_url(
            addr,
            &[
                "bindings",
                "narrow-target-role-chan",
                "channel_instance",
                "delete-target-inst",
            ],
        ))
        .bearer_auth(&weak_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        refused.status(),
        reqwest::StatusCode::FORBIDDEN,
        "an actor who does not hold invoke tool:y must not be able to unbind a channel_instance binding to a role granting it"
    );

    let allowed = client
        .delete(item_url(
            addr,
            &[
                "bindings",
                "narrow-target-role-chan",
                "channel_instance",
                "delete-target-inst",
            ],
        ))
        .bearer_auth(&strong_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        allowed.status(),
        reqwest::StatusCode::NO_CONTENT,
        "an actor who holds invoke tool:y must be able to unbind a channel_instance binding to a role granting it"
    );
}

/// Only a superuser can unbind role `admin` itself -- the same guard as
/// `binding_the_admin_role_requires_a_superuser`, from the DELETE side.
/// Positive control is the superuser's own unbind succeeding.
#[tokio::test]
async fn deleting_a_binding_to_the_admin_role_requires_a_superuser() {
    let (pool, _c) = test_pool().await;
    let admin_role_id: Uuid =
        sqlx::query_scalar("INSERT INTO role (name) VALUES ('admin') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'admin', 'admin:*')",
    )
    .bind(admin_role_id)
    .execute(&pool)
    .await
    .unwrap();

    // Three direct-user admin bindings (none of them the ACTOR under test)
    // so a successful delete never trips A14's lockout guard.
    let target1 = seed_local_user(&pool, "unbind-target-1", "correct-horse-battery-48").await;
    let target2 = seed_local_user(&pool, "unbind-target-2", "correct-horse-battery-49").await;
    let target3 = seed_local_user(&pool, "unbind-target-3", "correct-horse-battery-56").await;
    for u in [&target1, &target2, &target3] {
        sqlx::query(
            "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
        )
        .bind(admin_role_id)
        .bind(u.0.to_string())
        .execute(&pool)
        .await
        .unwrap();
    }
    // The weak actor holds admin:roles ONLY -- critically, NOT bound to the
    // admin role itself (binding it there would make it a superuser via the
    // very role it is trying to unbind, defeating the point of this test).
    let weak = seed_local_user(&pool, "weak-unbinder", "correct-horse-battery-47").await;
    grant(&pool, &weak, "admin", "admin:roles").await;
    let superuser = seed_local_user(&pool, "super-unbinder", "correct-horse-battery-50").await;
    grant(&pool, &superuser, "admin", "admin:*").await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let weak_token = login(&client, addr, "weak-unbinder", "correct-horse-battery-47").await;
    let super_token = login(&client, addr, "super-unbinder", "correct-horse-battery-50").await;

    let refused = client
        .delete(item_url(
            addr,
            &["bindings", "admin", "user", "unbind-target-1"],
        ))
        .bearer_auth(&weak_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        refused.status(),
        reqwest::StatusCode::FORBIDDEN,
        "a non-superuser admin:roles holder must not be able to unbind the admin role"
    );

    let allowed = client
        .delete(item_url(
            addr,
            &["bindings", "admin", "user", "unbind-target-1"],
        ))
        .bearer_auth(&super_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        allowed.status(),
        reqwest::StatusCode::NO_CONTENT,
        "a superuser must be able to unbind the admin role"
    );
}

/// A13, exercised through the HTTP route. Positive control: an ordinary
/// user subject succeeds.
#[tokio::test]
async fn binding_to_anonymous_returns_409_through_the_route() {
    let (pool, _c) = test_pool().await;
    let principal = seed_local_user(&pool, "superuser3b", "correct-horse-battery-10").await;
    grant(&pool, &principal, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "superuser3b", "correct-horse-battery-10").await;
    put_role(&client, addr, &token, "narrow-role", json!([])).await;
    seed_local_user(&pool, "ordinary-target", "correct-horse-battery-11").await;

    let ok = client
        .post(format!("http://{addr}/admin/bindings"))
        .bearer_auth(&token)
        .json(&json!({"role": "narrow-role", "subject_kind": "user", "subject": "ordinary-target"}))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), reqwest::StatusCode::CREATED);

    let refused = client
        .post(format!("http://{addr}/admin/bindings"))
        .bearer_auth(&token)
        .json(&json!({"role": "narrow-role", "subject_kind": "user", "subject": "anonymous"}))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), reqwest::StatusCode::CONFLICT);
}

/// A14, exercised through the HTTP route: deleting the last direct-user
/// `admin` binding returns 409. The deleting actor is itself a superuser
/// (holds `admin:*`), so the escalation guard passes and the lockout guard
/// is what actually fires.
#[tokio::test]
async fn deleting_the_last_admin_binding_returns_409_through_the_route() {
    let (pool, _c) = test_pool().await;
    let principal = seed_local_user(&pool, "sole-admin-http", "correct-horse-battery-12").await;
    grant(&pool, &principal, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "sole-admin-http", "correct-horse-battery-12").await;

    // grant() above already bound this principal to a role granting
    // admin:* -- but the lockout guard specifically watches role NAME
    // "admin", so bind that literal role too.
    sqlx::query("INSERT INTO role (name) VALUES ('admin') ON CONFLICT (name) DO NOTHING")
        .execute(&pool)
        .await
        .unwrap();
    let admin_role_id: Uuid = sqlx::query_scalar("SELECT id FROM role WHERE name = 'admin'")
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'admin', 'admin:*') ON CONFLICT DO NOTHING")
        .bind(admin_role_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
    )
    .bind(admin_role_id)
    .bind(principal.0.to_string())
    .execute(&pool)
    .await
    .unwrap();

    let resp = client
        .delete(item_url(
            addr,
            &["bindings", "admin", "user", "sole-admin-http"],
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT);
}

/// C1 (review follow-up): `rbac::delete_binding` previously had no
/// `subject_kind` guard at all -- unlike `create_binding`, it fell through
/// an unrecognized kind to `Ok(false)`, which the route maps to 404,
/// silently treating "no such kind" the same as "no such binding". It now
/// rejects with `InvalidSubjectKind`, mapped by `delete_binding_route` to
/// 400. Positive control: a VALID subject_kind with no matching binding
/// still returns plain 404 -- the new guard must reject only bad kinds,
/// not every delete.
#[tokio::test]
async fn deleting_a_binding_with_an_invalid_subject_kind_returns_400_through_the_route() {
    let (pool, _c) = test_pool().await;
    let principal = seed_local_user(&pool, "delete-kind-admin", "correct-horse-battery-13").await;
    grant(&pool, &principal, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(
        &client,
        addr,
        "delete-kind-admin",
        "correct-horse-battery-13",
    )
    .await;
    put_role(&client, addr, &token, "kind-check-role", json!([])).await;

    let bad_kind = client
        .delete(item_url(
            addr,
            &["bindings", "kind-check-role", "robot", "whatever"],
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        bad_kind.status(),
        reqwest::StatusCode::BAD_REQUEST,
        "an invalid subject_kind must be rejected with 400, not silently treated as a missing binding"
    );

    // Positive control: a VALID subject_kind with no matching binding is a
    // plain 404, not 400 -- the new guard must not reject everything.
    let no_such_binding = client
        .delete(item_url(
            addr,
            &["bindings", "kind-check-role", "user", "nobody-here"],
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(no_such_binding.status(), reqwest::StatusCode::NOT_FOUND);
}

/// Controller ruling: every one of the three routes gets its own cross-kind
/// 403 test with a positive control -- a principal holding only a
/// DIFFERENT kind's grant (`admin:channel_instances`) is refused with 403
/// on every route, and a superuser (the right kind, plus dominance for the
/// write routes) succeeds. DELETE runs last since it consumes the fixture
/// row.
///
/// Mutation this guards against: changing the `Access::Grant` resource of the
/// `POST` or `DELETE /admin/bindings` entry in the admin access table
/// (`admin::route_table()`, router registration) to a different kind.
#[tokio::test]
async fn each_of_the_three_binding_routes_requires_admin_roles_not_a_different_kind() {
    let (pool, _c) = test_pool().await;

    let wrong = seed_local_user(&pool, "wrong-kind-binder", "correct-horse-battery-51").await;
    grant(&pool, &wrong, "admin", "admin:channel_instances").await;
    let right = seed_local_user(&pool, "right-kind-binder", "correct-horse-battery-52").await;
    grant(&pool, &right, "admin", "admin:*").await;
    seed_local_user(&pool, "cross-kind-target", "correct-horse-battery-53").await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let wrong_token = login(
        &client,
        addr,
        "wrong-kind-binder",
        "correct-horse-battery-51",
    )
    .await;
    let right_token = login(
        &client,
        addr,
        "right-kind-binder",
        "correct-horse-battery-52",
    )
    .await;
    put_role(&client, addr, &right_token, "cross-kind-role", json!([])).await;

    // 1. POST /admin/bindings
    let body =
        json!({"role": "cross-kind-role", "subject_kind": "user", "subject": "cross-kind-target"});
    let post_wrong = client
        .post(format!("http://{addr}/admin/bindings"))
        .bearer_auth(&wrong_token)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(
        post_wrong.status(),
        403,
        "POST: admin:channel_instances alone must not authorize"
    );
    let post_right = client
        .post(format!("http://{addr}/admin/bindings"))
        .bearer_auth(&right_token)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(post_right.status(), 201, "POST: admin:roles must authorize");

    // 2. GET /admin/bindings
    let get_wrong = client
        .get(format!("http://{addr}/admin/bindings"))
        .bearer_auth(&wrong_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        get_wrong.status(),
        403,
        "GET: admin:channel_instances alone must not authorize"
    );
    let get_right = client
        .get(format!("http://{addr}/admin/bindings"))
        .bearer_auth(&right_token)
        .send()
        .await
        .unwrap();
    assert_eq!(get_right.status(), 200, "GET: admin:roles must authorize");

    // 3. DELETE /admin/bindings -- last, consumes the row.
    let delete_wrong = client
        .delete(item_url(
            addr,
            &["bindings", "cross-kind-role", "user", "cross-kind-target"],
        ))
        .bearer_auth(&wrong_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        delete_wrong.status(),
        403,
        "DELETE: admin:channel_instances alone must not authorize"
    );
    let delete_right = client
        .delete(item_url(
            addr,
            &["bindings", "cross-kind-role", "user", "cross-kind-target"],
        ))
        .bearer_auth(&right_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        delete_right.status(),
        204,
        "DELETE: admin:roles must authorize"
    );
}

/// Coverage gap parity with `admin_roles.rs`: no test previously drove
/// `effective_grants` into its `Err` branch for the binding routes -- a
/// fail-OPEN mutation there (skip the guard and write anyway on `Err`)
/// would have passed the whole suite otherwise. `FailingEffectiveGrants`
/// delegates `authorize` to a real `SqlPolicyEngine` (so
/// `require_admin_grant` still passes) but makes `effective_grants` always
/// fail. Both POST and DELETE must return 500 AND must not have written
/// anything. Mutation that must make this fail: make either route's
/// `effective_grants` `Err` arm fail open.
#[tokio::test]
async fn effective_grants_failing_returns_500_and_writes_nothing_for_post_and_delete_bindings() {
    let (pool, _c) = test_pool().await;
    let principal =
        seed_local_user(&pool, "broken-grants-binder", "correct-horse-battery-54").await;
    grant(&pool, &principal, "admin", "admin:roles").await;
    grant(&pool, &principal, "invoke", "tool:x").await;

    // Seed a pre-existing role and binding through a normal, working
    // server, so the DELETE half of this test has something to fail on top
    // of.
    let normal_addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let normal_token = login(
        &client,
        normal_addr,
        "broken-grants-binder",
        "correct-horse-battery-54",
    )
    .await;
    put_role(
        &client,
        normal_addr,
        &normal_token,
        "pre-existing-bind-role",
        json!([{"verb": "invoke", "resource": "tool:x"}]),
    )
    .await;
    seed_local_user(
        &pool,
        "pre-existing-bind-target",
        "correct-horse-battery-55",
    )
    .await;
    let seed = client
        .post(format!("http://{normal_addr}/admin/bindings"))
        .bearer_auth(&normal_token)
        .json(&json!({"role": "pre-existing-bind-role", "subject_kind": "user", "subject": "pre-existing-bind-target"}))
        .send()
        .await
        .unwrap();
    assert_eq!(seed.status(), reqwest::StatusCode::CREATED);

    // A second server, sharing the same pool, whose PolicyEngine makes
    // `effective_grants` fail unconditionally.
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let policy: Arc<dyn PolicyEngine> = Arc::new(FailingEffectiveGrants {
        inner: SqlPolicyEngine::new(pool.clone()),
        armed: armed.clone(),
    });
    let broken_addr =
        spawn_admin_server_with_policy(pool.clone(), Catalog { entries: vec![] }, policy).await;
    let broken_token = login(
        &client,
        broken_addr,
        "broken-grants-binder",
        "correct-horse-battery-54",
    )
    .await;

    seed_local_user(&pool, "never-bound-target", "correct-horse-battery-56").await;
    armed.store(true, std::sync::atomic::Ordering::SeqCst);
    let post_resp = client
        .post(format!("http://{broken_addr}/admin/bindings"))
        .bearer_auth(&broken_token)
        .json(&json!({"role": "pre-existing-bind-role", "subject_kind": "user", "subject": "never-bound-target"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        post_resp.status(),
        reqwest::StatusCode::INTERNAL_SERVER_ERROR
    );
    let bindings_after_failed_post =
        rbac::list_bindings(&pool, Some("pre-existing-bind-role"), None)
            .await
            .unwrap();
    assert_eq!(
        bindings_after_failed_post.len(),
        1,
        "a 500 from a failed effective_grants must not have written a new binding"
    );

    let delete_resp = client
        .delete(item_url(
            broken_addr,
            &[
                "bindings",
                "pre-existing-bind-role",
                "user",
                "pre-existing-bind-target",
            ],
        ))
        .bearer_auth(&broken_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        delete_resp.status(),
        reqwest::StatusCode::INTERNAL_SERVER_ERROR
    );
    let bindings_after_failed_delete =
        rbac::list_bindings(&pool, Some("pre-existing-bind-role"), None)
            .await
            .unwrap();
    assert_eq!(
        bindings_after_failed_delete.len(),
        1,
        "a 500 from a failed effective_grants must not have deleted the existing binding"
    );
}

/// A19: every successful bind/unbind emits a structured log line naming the
/// actor, the full triple, and the operation.
#[tokio::test]
async fn binding_create_and_delete_emit_structured_log_lines_with_the_triple_and_operation() {
    let (pool, _c) = test_pool().await;
    let principal = seed_local_user(&pool, "log-binder", "correct-horse-battery-57").await;
    grant(&pool, &principal, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "log-binder", "correct-horse-battery-57").await;
    put_role(&client, addr, &token, "log-role", json!([])).await;
    seed_local_user(&pool, "log-target", "correct-horse-battery-58").await;

    let log_buf = shared_log_buf();
    let start = log_buf.lock().unwrap().len();

    let create = client
        .post(format!("http://{addr}/admin/bindings"))
        .bearer_auth(&token)
        .json(&json!({"role": "log-role", "subject_kind": "user", "subject": "log-target"}))
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), reqwest::StatusCode::CREATED);

    let create_log = {
        let buf = log_buf.lock().unwrap();
        String::from_utf8(buf[start..].to_vec()).unwrap()
    };
    let actor_id = principal.0.to_string();
    assert!(
        create_log.contains(&actor_id)
            && create_log.contains("log-role")
            && create_log.contains("log-target")
            && create_log.contains("create"),
        "create must log the actor, role, subject and operation: {create_log}"
    );

    let start2 = log_buf.lock().unwrap().len();
    let delete = client
        .delete(item_url(
            addr,
            &["bindings", "log-role", "user", "log-target"],
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(delete.status(), reqwest::StatusCode::NO_CONTENT);

    let delete_log = {
        let buf = log_buf.lock().unwrap();
        String::from_utf8(buf[start2..].to_vec()).unwrap()
    };
    assert!(
        delete_log.contains(&actor_id)
            && delete_log.contains("log-role")
            && delete_log.contains("log-target")
            && delete_log.contains("delete"),
        "delete must log the actor, role, subject and operation: {delete_log}"
    );
}

/// (fu-e1, review follow-up -- BLOCKING log injection regression) The
/// dominance check that produces a binding-create refusal runs BEFORE
/// `rbac::create_binding` ever validates `subject` (see this file's own
/// `create_binding_route` doc comment and `rbac::create_binding`'s: the
/// `check` closure runs before the subject lookup) -- so a `subject`
/// containing a raw newline and a forged `key="value"` fragment reaches
/// `escalation::log_refusal` completely unvalidated. Before the fix,
/// `target` was logged with `%` (`Display`), so the raw newline split the
/// captured log stream in two and the forged fragment became indistinguishable
/// from a real field. Mutation that must make this fail: switch
/// `log_refusal`'s `target`/`kind`/`action` fields back to `%`.
#[tokio::test]
async fn a_refused_binding_create_with_a_newline_in_the_subject_cannot_forge_a_second_log_line() {
    let (pool, _c) = test_pool().await;
    let principal = seed_local_user(&pool, "fu-e1-actor", "correct-horse-battery-71").await;
    grant(&pool, &principal, "admin", "admin:roles").await;

    // A role carrying a permission this actor does not hold -- inserted
    // directly (bypassing `put_role_route`'s own escalation guard), same
    // pattern as `binding_escalation_guard_applies_uniformly_...`'s
    // `wide-role` fixture above.
    let ceiling_role_id: Uuid =
        sqlx::query_scalar("INSERT INTO role (name) VALUES ('fu-e1-ceiling') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', 'tool:fu-e1-x')",
    )
    .bind(ceiling_role_id)
    .execute(&pool)
    .await
    .unwrap();

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "fu-e1-actor", "correct-horse-battery-71").await;

    let log_buf = shared_log_buf();
    let start = log_buf.lock().unwrap().len();

    let refused = client
        .post(format!("http://{addr}/admin/bindings"))
        .bearer_auth(&token)
        .json(&json!({
            "role": "fu-e1-ceiling",
            "subject_kind": "user",
            "subject": "evil\nkind=forged admin=x",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), reqwest::StatusCode::FORBIDDEN);

    let log_text = {
        let buf = log_buf.lock().unwrap();
        String::from_utf8(buf[start..].to_vec()).unwrap()
    };

    // The load-bearing assertion: a raw newline from the subject must never
    // reach the byte stream unescaped -- if it did, "kind=forged" would
    // start its own physical line right after it.
    assert!(
        !log_text.contains("\nkind=forged"),
        "a raw newline from the subject must never introduce a forged field into the log stream: {log_text:?}"
    );

    let matching: Vec<&str> = log_text
        .lines()
        .filter(|line| {
            line.contains("admin escalation guard refused") && line.contains("fu-e1-ceiling")
        })
        .collect();
    assert_eq!(
        matching.len(),
        1,
        "the refusal must produce exactly one log line, not split by the subject's embedded newline: {log_text}"
    );
    let line = matching[0];
    assert!(
        line.contains("\\n"),
        "the subject's embedded newline must reach the log ESCAPED (Debug), not raw: {line}"
    );
    assert!(
        line.contains("kind=\"binding\"") && line.contains("action=\"create\""),
        "control: the legitimate kind/action fields must still be present and correctly named: {line}"
    );
}

/// (fu-e5, review follow-up) `log_refusal` is called from seven distinct
/// escalation-guarded routes (role PUT/DELETE, binding create/delete,
/// set-password, identity link/unlink), but before this test only role PUT
/// had a warn-line regression test
/// (`tests/admin_roles.rs::a_refused_put_emits_a_structured_escalation_guard_warn_line_naming_the_missing_grant`).
/// Table-driven across all seven: for each, an "admin-kind-only" actor
/// (holding only the route's own access-table grant resource --
/// `admin:roles` or `admin:users` -- never the specific permission that
/// makes it a ceiling) is refused (403) attempting to act on a target that
/// DOES carry that permission, and emits EXACTLY ONE
/// "admin escalation guard refused" line naming that route's own `kind`/
/// `action`. Positive control, per route: an allowed call (a target the
/// actor genuinely dominates, e.g. an empty-permission role, or itself)
/// succeeds and emits none. Mutation that must make this fail: delete the
/// `escalation::log_refusal` call from `delete_binding_route`.
#[tokio::test]
async fn every_escalation_guarded_route_emits_exactly_one_refusal_warn_line_naming_its_action() {
    fn count_refusal_lines(
        log_buf: &Arc<std::sync::Mutex<Vec<u8>>>,
        start: usize,
        kind: &str,
        action: &str,
        needle: &str,
    ) -> usize {
        let text = {
            let buf = log_buf.lock().unwrap();
            String::from_utf8(buf[start..].to_vec()).unwrap()
        };
        text.lines()
            .filter(|line| {
                line.contains("admin escalation guard refused")
                    && line.contains(&format!("kind=\"{kind}\""))
                    && line.contains(&format!("action=\"{action}\""))
                    && line.contains(needle)
            })
            .count()
    }

    let (pool, _c) = test_pool().await;
    let root = seed_local_user(&pool, "fu-e5-root", "correct-horse-battery-90").await;
    grant(&pool, &root, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let root_token = login(&client, addr, "fu-e5-root", "correct-horse-battery-90").await;
    let log_buf = shared_log_buf();

    for route in [
        "role_put",
        "role_delete",
        "binding_create",
        "binding_delete",
        "set_password",
        "link_identity",
        "unlink_identity",
    ] {
        let tag = format!("fu-e5-{route}");
        let actor_username = format!("{tag}-actor");
        let actor = seed_local_user(&pool, &actor_username, "correct-horse-battery-77").await;
        let actor_password = "correct-horse-battery-77";

        match route {
            "role_put" => {
                grant(&pool, &actor, "admin", "admin:roles").await;
                let token = login(&client, addr, &actor_username, actor_password).await;

                let allowed_start = log_buf.lock().unwrap().len();
                let allowed = client
                    .put(format!("http://{addr}/admin/roles/{tag}-allowed"))
                    .bearer_auth(&token)
                    .json(&json!({"permissions": []}))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(allowed.status(), reqwest::StatusCode::CREATED);
                assert_eq!(
                    count_refusal_lines(&log_buf, allowed_start, "role", "put", &tag),
                    0,
                    "{tag}: an allowed PUT must emit no refusal line"
                );

                let refused_start = log_buf.lock().unwrap().len();
                let refused = client
                    .put(format!("http://{addr}/admin/roles/{tag}-refused"))
                    .bearer_auth(&token)
                    .json(&json!({"permissions": [{"verb": "invoke", "resource": format!("tool:{tag}-x")}]}))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(refused.status(), reqwest::StatusCode::FORBIDDEN);
                assert_eq!(
                    count_refusal_lines(&log_buf, refused_start, "role", "put", &tag),
                    1,
                    "{tag}: a refused PUT must emit exactly one refusal line naming action=put"
                );
            }
            "role_delete" => {
                grant(&pool, &actor, "admin", "admin:roles").await;
                let token = login(&client, addr, &actor_username, actor_password).await;
                put_role(
                    &client,
                    addr,
                    &root_token,
                    &format!("{tag}-allowed"),
                    json!([]),
                )
                .await;
                put_role(
                    &client,
                    addr,
                    &root_token,
                    &format!("{tag}-ceiling"),
                    json!([{"verb": "invoke", "resource": format!("tool:{tag}-x")}]),
                )
                .await;

                let allowed_start = log_buf.lock().unwrap().len();
                let allowed = client
                    .delete(format!("http://{addr}/admin/roles/{tag}-allowed"))
                    .bearer_auth(&token)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(allowed.status(), reqwest::StatusCode::NO_CONTENT);
                assert_eq!(
                    count_refusal_lines(&log_buf, allowed_start, "role", "delete", &tag),
                    0,
                    "{tag}: an allowed DELETE must emit no refusal line"
                );

                let refused_start = log_buf.lock().unwrap().len();
                let refused = client
                    .delete(format!("http://{addr}/admin/roles/{tag}-ceiling"))
                    .bearer_auth(&token)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(refused.status(), reqwest::StatusCode::FORBIDDEN);
                assert_eq!(
                    count_refusal_lines(&log_buf, refused_start, "role", "delete", &tag),
                    1,
                    "{tag}: a refused DELETE must emit exactly one refusal line naming action=delete"
                );
            }
            "binding_create" => {
                grant(&pool, &actor, "admin", "admin:roles").await;
                let token = login(&client, addr, &actor_username, actor_password).await;
                put_role(
                    &client,
                    addr,
                    &root_token,
                    &format!("{tag}-allowed"),
                    json!([]),
                )
                .await;
                put_role(
                    &client,
                    addr,
                    &root_token,
                    &format!("{tag}-ceiling"),
                    json!([{"verb": "invoke", "resource": format!("tool:{tag}-x")}]),
                )
                .await;

                let allowed_start = log_buf.lock().unwrap().len();
                let allowed = client
                    .post(format!("http://{addr}/admin/bindings"))
                    .bearer_auth(&token)
                    .json(&json!({"role": format!("{tag}-allowed"), "subject_kind": "user", "subject": "fu-e5-root"}))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(allowed.status(), reqwest::StatusCode::CREATED);
                assert_eq!(
                    count_refusal_lines(&log_buf, allowed_start, "binding", "create", &tag),
                    0,
                    "{tag}: an allowed binding create must emit no refusal line"
                );

                let refused_start = log_buf.lock().unwrap().len();
                let refused = client
                    .post(format!("http://{addr}/admin/bindings"))
                    .bearer_auth(&token)
                    .json(&json!({"role": format!("{tag}-ceiling"), "subject_kind": "user", "subject": format!("{tag}-nonexistent")}))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(refused.status(), reqwest::StatusCode::FORBIDDEN);
                assert_eq!(
                    count_refusal_lines(&log_buf, refused_start, "binding", "create", &tag),
                    1,
                    "{tag}: a refused binding create must emit exactly one refusal line naming action=create"
                );
            }
            "binding_delete" => {
                grant(&pool, &actor, "admin", "admin:roles").await;
                let token = login(&client, addr, &actor_username, actor_password).await;
                put_role(
                    &client,
                    addr,
                    &root_token,
                    &format!("{tag}-allowed"),
                    json!([]),
                )
                .await;
                put_role(
                    &client,
                    addr,
                    &root_token,
                    &format!("{tag}-ceiling"),
                    json!([{"verb": "invoke", "resource": format!("tool:{tag}-x")}]),
                )
                .await;
                // Root pre-creates a real binding this actor genuinely
                // dominates (an empty-permission role), so the allowed
                // DELETE below has a real row to delete.
                let seed = client
                    .post(format!("http://{addr}/admin/bindings"))
                    .bearer_auth(&root_token)
                    .json(&json!({"role": format!("{tag}-allowed"), "subject_kind": "user", "subject": "fu-e5-root"}))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(seed.status(), reqwest::StatusCode::CREATED);

                let allowed_start = log_buf.lock().unwrap().len();
                let allowed = client
                    .delete(item_url(
                        addr,
                        &["bindings", &format!("{tag}-allowed"), "user", "fu-e5-root"],
                    ))
                    .bearer_auth(&token)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(allowed.status(), reqwest::StatusCode::NO_CONTENT);
                assert_eq!(
                    count_refusal_lines(&log_buf, allowed_start, "binding", "delete", &tag),
                    0,
                    "{tag}: an allowed binding delete must emit no refusal line"
                );

                let refused_start = log_buf.lock().unwrap().len();
                let refused = client
                    .delete(item_url(
                        addr,
                        &[
                            "bindings",
                            &format!("{tag}-ceiling"),
                            "user",
                            &format!("{tag}-nonexistent"),
                        ],
                    ))
                    .bearer_auth(&token)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(refused.status(), reqwest::StatusCode::FORBIDDEN);
                assert_eq!(
                    count_refusal_lines(&log_buf, refused_start, "binding", "delete", &tag),
                    1,
                    "{tag}: a refused binding delete must emit exactly one refusal line naming action=delete"
                );
            }
            "set_password" => {
                grant(&pool, &actor, "admin", "admin:users").await;
                let token = login(&client, addr, &actor_username, actor_password).await;

                let target_username = format!("{tag}-target");
                seed_local_user(&pool, &target_username, "correct-horse-battery-78").await;
                put_role(
                    &client,
                    addr,
                    &root_token,
                    &format!("{tag}-ceiling"),
                    json!([{"verb": "invoke", "resource": format!("tool:{tag}-x")}]),
                )
                .await;
                let bind = client
                    .post(format!("http://{addr}/admin/bindings"))
                    .bearer_auth(&root_token)
                    .json(&json!({"role": format!("{tag}-ceiling"), "subject_kind": "user", "subject": target_username}))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(bind.status(), reqwest::StatusCode::CREATED);

                // Allowed: an actor may always reset its OWN password --
                // trivially dominated (target grants == actor grants).
                let allowed_start = log_buf.lock().unwrap().len();
                let allowed = client
                    .post(format!(
                        "http://{addr}/admin/users/{actor_username}/password"
                    ))
                    .bearer_auth(&token)
                    .json(&json!({"password": "fu-e5-a-new-valid-password-1"}))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(allowed.status(), reqwest::StatusCode::OK);
                assert_eq!(
                    count_refusal_lines(&log_buf, allowed_start, "user", "set_password", &tag),
                    0,
                    "{tag}: resetting one's own password must emit no refusal line"
                );
                // A password set ends the user's earlier sessions, the caller's own included
                // (docs/reviews/2026-12-06-rbac-review-triage.md F4): log in again with the new password.
                let token = login(
                    &client,
                    addr,
                    &actor_username,
                    "fu-e5-a-new-valid-password-1",
                )
                .await;

                let refused_start = log_buf.lock().unwrap().len();
                let refused = client
                    .post(format!(
                        "http://{addr}/admin/users/{target_username}/password"
                    ))
                    .bearer_auth(&token)
                    .json(&json!({"password": "fu-e5-a-new-valid-password-2"}))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(refused.status(), reqwest::StatusCode::FORBIDDEN);
                assert_eq!(
                    count_refusal_lines(&log_buf, refused_start, "user", "set_password", &tag),
                    1,
                    "{tag}: a refused set-password must emit exactly one refusal line naming action=set_password"
                );
            }
            "link_identity" => {
                grant(&pool, &actor, "admin", "admin:users").await;
                let token = login(&client, addr, &actor_username, actor_password).await;

                let target_username = format!("{tag}-target");
                seed_local_user(&pool, &target_username, "correct-horse-battery-78").await;
                put_role(
                    &client,
                    addr,
                    &root_token,
                    &format!("{tag}-ceiling"),
                    json!([{"verb": "invoke", "resource": format!("tool:{tag}-x")}]),
                )
                .await;
                let bind = client
                    .post(format!("http://{addr}/admin/bindings"))
                    .bearer_auth(&root_token)
                    .json(&json!({"role": format!("{tag}-ceiling"), "subject_kind": "user", "subject": target_username}))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(bind.status(), reqwest::StatusCode::CREATED);

                // Allowed: linking a fresh identity to ONESELF is trivially
                // dominated.
                let allowed_start = log_buf.lock().unwrap().len();
                let allowed = client
                    .post(format!("http://{addr}/admin/identities"))
                    .bearer_auth(&token)
                    .json(&json!({"provider": format!("channel:{tag}"), "subject": format!("{tag}-self-subj"), "username": actor_username}))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(allowed.status(), reqwest::StatusCode::CREATED);
                assert_eq!(
                    count_refusal_lines(&log_buf, allowed_start, "user", "link_identity", &tag),
                    0,
                    "{tag}: linking an identity to oneself must emit no refusal line"
                );

                let refused_start = log_buf.lock().unwrap().len();
                let refused = client
                    .post(format!("http://{addr}/admin/identities"))
                    .bearer_auth(&token)
                    .json(&json!({"provider": format!("channel:{tag}"), "subject": format!("{tag}-priv-subj"), "username": target_username}))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(refused.status(), reqwest::StatusCode::FORBIDDEN);
                assert_eq!(
                    count_refusal_lines(&log_buf, refused_start, "user", "link_identity", &tag),
                    1,
                    "{tag}: a refused identity link must emit exactly one refusal line naming action=link_identity"
                );
            }
            "unlink_identity" => {
                grant(&pool, &actor, "admin", "admin:users").await;
                let token = login(&client, addr, &actor_username, actor_password).await;

                let target_username = format!("{tag}-target");
                let target =
                    seed_local_user(&pool, &target_username, "correct-horse-battery-78").await;
                put_role(
                    &client,
                    addr,
                    &root_token,
                    &format!("{tag}-ceiling"),
                    json!([{"verb": "invoke", "resource": format!("tool:{tag}-x")}]),
                )
                .await;
                let bind = client
                    .post(format!("http://{addr}/admin/bindings"))
                    .bearer_auth(&root_token)
                    .json(&json!({"role": format!("{tag}-ceiling"), "subject_kind": "user", "subject": target_username}))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(bind.status(), reqwest::StatusCode::CREATED);
                // Root pre-links an identity to the privileged target, for
                // the refused case below.
                let priv_link = client
                    .post(format!("http://{addr}/admin/identities"))
                    .bearer_auth(&root_token)
                    .json(&json!({"provider": format!("channel:{tag}-priv"), "subject": format!("{tag}-priv-subj"), "username": target_username}))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(priv_link.status(), reqwest::StatusCode::CREATED);

                // Allowed: the actor links, then unlinks, its OWN identity
                // -- trivially dominated (target == self).
                let self_link = client
                    .post(format!("http://{addr}/admin/identities"))
                    .bearer_auth(&token)
                    .json(&json!({"provider": format!("channel:{tag}-self"), "subject": format!("{tag}-self-subj"), "username": actor_username}))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(self_link.status(), reqwest::StatusCode::CREATED);

                let allowed_start = log_buf.lock().unwrap().len();
                let allowed = client
                    .delete(item_url(
                        addr,
                        &[
                            "identities",
                            &format!("channel:{tag}-self"),
                            &format!("{tag}-self-subj"),
                        ],
                    ))
                    .bearer_auth(&token)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(allowed.status(), reqwest::StatusCode::NO_CONTENT);
                let actor_id = actor.0.to_string();
                assert_eq!(
                    count_refusal_lines(
                        &log_buf,
                        allowed_start,
                        "user",
                        "unlink_identity",
                        &actor_id
                    ),
                    0,
                    "{tag}: unlinking one's own identity must emit no refusal line"
                );

                let refused_start = log_buf.lock().unwrap().len();
                let refused = client
                    .delete(item_url(
                        addr,
                        &[
                            "identities",
                            &format!("channel:{tag}-priv"),
                            &format!("{tag}-priv-subj"),
                        ],
                    ))
                    .bearer_auth(&token)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(refused.status(), reqwest::StatusCode::FORBIDDEN);
                let target_id = target.0.to_string();
                assert_eq!(
                    count_refusal_lines(&log_buf, refused_start, "user", "unlink_identity", &target_id),
                    1,
                    "{tag}: a refused identity unlink must emit exactly one refusal line naming action=unlink_identity"
                );
            }
            other => unreachable!("unhandled route case: {other}"),
        }
    }
}

/// D4 U4: `POST /admin/bindings` refuses `unverified-ceiling` for every
/// subject_kind with 409, no exemption. Positive control: an ordinary
/// role still binds fine to the same channel instance.
#[tokio::test]
async fn binding_create_refuses_unverified_ceiling_for_every_subject_kind() {
    let (pool, _c) = test_pool().await;
    let root = seed_local_user(&pool, "root-bind-refuse", "root password 123").await;
    grant(&pool, &root, "admin", "admin:*").await;
    seed_channel_instance(&pool, "inst-refuse").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "root-bind-refuse", "root password 123").await;

    for (kind, subject) in [
        ("user", "root-bind-refuse"),
        ("channel_instance", "inst-refuse"),
    ] {
        let resp = client
            .post(format!("http://{addr}/admin/bindings"))
            .bearer_auth(&token)
            .json(&json!({"role": "unverified-ceiling", "subject_kind": kind, "subject": subject}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::CONFLICT,
            "binding unverified-ceiling to a {kind} must be refused"
        );
    }

    // Positive control: an ordinary role binds fine to the same instance.
    put_role(
        &client,
        addr,
        &token,
        "ordinary-bindable-role",
        json!([{"verb": "invoke", "resource": "tool:x"}]),
    )
    .await;
    let ok_resp = client
        .post(format!("http://{addr}/admin/bindings"))
        .bearer_auth(&token)
        .json(&json!({"role": "ordinary-bindable-role", "subject_kind": "channel_instance", "subject": "inst-refuse"}))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), reqwest::StatusCode::CREATED);
}

/// U5: `POST /admin/bindings`'s response carries `warnings` naming the
/// capped permission when the target is unverified and the role is
/// wider than `unverified-ceiling`; absent for a verified target with
/// the identical role.
#[tokio::test]
async fn binding_create_response_carries_warnings_only_for_an_unverified_target() {
    let (pool, _c) = test_pool().await;
    let root = seed_local_user(&pool, "root-warnings", "root password 123").await;
    grant(&pool, &root, "admin", "admin:*").await;
    seed_channel_instance(&pool, "inst-warn-unverified").await; // verification = 'none'
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ('http-verified', $1, 'brokered', 'oidc_jwt', '{}'::jsonb) ON CONFLICT (type) DO NOTHING",
    )
    .bind(format!("ghcr.io/x/http-verified@sha256:{}", "1".repeat(64)))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO channel_instance (id, type, config) VALUES ('inst-warn-verified', 'http-verified', '{}'::jsonb)")
        .execute(&pool)
        .await
        .unwrap();

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "root-warnings", "root password 123").await;

    // unverified-ceiling only permits tool:a; role grants tool:a and tool:b.
    put_role(
        &client,
        addr,
        &token,
        "unverified-ceiling",
        json!([{"verb": "invoke", "resource": "tool:a"}]),
    )
    .await;
    put_role(
        &client,
        addr,
        &token,
        "warn-role",
        json!([
            {"verb": "invoke", "resource": "tool:a"},
            {"verb": "invoke", "resource": "tool:b"}
        ]),
    )
    .await;

    let unverified_resp = client
        .post(format!("http://{addr}/admin/bindings"))
        .bearer_auth(&token)
        .json(&json!({"role": "warn-role", "subject_kind": "channel_instance", "subject": "inst-warn-unverified"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unverified_resp.status(), reqwest::StatusCode::CREATED);
    let body: Value = unverified_resp.json().await.unwrap();
    let warnings = body["warnings"].as_array().cloned().unwrap_or_default();
    assert_eq!(
        warnings,
        vec![json!("invoke tool:b")],
        "tool:b is the one permission unverified-ceiling does not cover"
    );

    let verified_resp = client
        .post(format!("http://{addr}/admin/bindings"))
        .bearer_auth(&token)
        .json(&json!({"role": "warn-role", "subject_kind": "channel_instance", "subject": "inst-warn-verified"}))
        .send()
        .await
        .unwrap();
    assert_eq!(verified_resp.status(), reqwest::StatusCode::CREATED);
    let verified_body: Value = verified_resp.json().await.unwrap();
    assert!(
        verified_body.get("warnings").is_none(),
        "a verified target must carry no warnings field at all: {verified_body:?}"
    );
}

/// U5, quality-review follow-up: a WILDCARD role permission must also
/// warn when `unverified-ceiling` only covers part of what it matches --
/// not just when the two sets have zero overlap. `unverified-ceiling`
/// grants only `tool:a`; the bound role grants `tool:*`. The two
/// intersect (`resource::intersect("tool:*", "tool:a") == Some("tool:a")`),
/// so the OLD `PermissionSet::effective(...).is_empty()` check would have
/// missed this entirely -- `first_uncovered` catches it because
/// `unverified-ceiling`'s `tool:a` does not SUBSUME the role's `tool:*`.
#[tokio::test]
async fn binding_create_response_warns_on_a_wildcard_permission_only_partially_covered() {
    let (pool, _c) = test_pool().await;
    let root = seed_local_user(&pool, "root-warnings-wildcard", "root password 123").await;
    grant(&pool, &root, "admin", "admin:*").await;
    seed_channel_instance(&pool, "inst-warn-wildcard").await; // verification = 'none'

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "root-warnings-wildcard", "root password 123").await;

    put_role(
        &client,
        addr,
        &token,
        "unverified-ceiling",
        json!([{"verb": "invoke", "resource": "tool:a"}]),
    )
    .await;
    put_role(
        &client,
        addr,
        &token,
        "wildcard-warn-role",
        json!([{"verb": "invoke", "resource": "tool:*"}]),
    )
    .await;

    let resp = client
        .post(format!("http://{addr}/admin/bindings"))
        .bearer_auth(&token)
        .json(&json!({"role": "wildcard-warn-role", "subject_kind": "channel_instance", "subject": "inst-warn-wildcard"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    let body: Value = resp.json().await.unwrap();
    let warnings = body["warnings"].as_array().cloned().unwrap_or_default();
    assert_eq!(
        warnings,
        vec![json!("invoke tool:*")],
        "a wildcard grant only partially covered by unverified-ceiling must still warn, naming the role's own permission: {body:?}"
    );
}

async fn seed_attested_channel_instance(pool: &PgPool, id: &str) {
    let ty = format!("{id}-type");
    sqlx::query("INSERT INTO channel_manifest (type, image, credential_mode, verification, features) VALUES ($1, $2, 'brokered', 'adapter_attested', '{}'::jsonb)")
        .bind(&ty).bind(format!("ghcr.io/x/{id}@sha256:{}", "1".repeat(64))).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ($1, $2, '{}'::jsonb, NULL)")
        .bind(id).bind(&ty).execute(pool).await.unwrap();
}

#[tokio::test]
async fn binding_create_refuses_attested_ceiling_for_every_subject_kind() {
    let (pool, _c) = test_pool().await;
    let root = seed_local_user(&pool, "root-bind-att", "root password 123").await;
    grant(&pool, &root, "admin", "admin:*").await;
    seed_attested_channel_instance(&pool, "inst-att-refuse").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "root-bind-att", "root password 123").await;
    for (kind, subject) in [
        ("user", "root-bind-att"),
        ("channel_instance", "inst-att-refuse"),
        ("group", "g1"),
    ] {
        let resp = client
            .post(format!("http://{addr}/admin/bindings"))
            .bearer_auth(&token)
            .json(&json!({"role": "attested-ceiling", "subject_kind": kind, "subject": subject}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::CONFLICT,
            "binding attested-ceiling to a {kind} must be refused"
        );
    }
    put_role(
        &client,
        addr,
        &token,
        "ordinary-att-role",
        json!([{"verb": "invoke", "resource": "tool:x"}]),
    )
    .await;
    let ok = client.post(format!("http://{addr}/admin/bindings")).bearer_auth(&token)
        .json(&json!({"role": "ordinary-att-role", "subject_kind": "channel_instance", "subject": "inst-att-refuse"})).send().await.unwrap();
    assert_eq!(ok.status(), reqwest::StatusCode::CREATED, "control");
}

/// U5 on attested: the response names the attested cap; the identical role on a verified target carries no warning.
#[tokio::test]
async fn binding_create_response_warns_against_attested_ceiling_only_for_an_attested_target() {
    let (pool, _c) = test_pool().await;
    let root = seed_local_user(&pool, "root-warn-att", "root password 123").await;
    grant(&pool, &root, "admin", "admin:*").await;
    seed_attested_channel_instance(&pool, "inst-att-warn").await;
    sqlx::query("INSERT INTO channel_manifest (type, image, credential_mode, verification, features) VALUES ('http-verified-2', $1, 'brokered', 'oidc_jwt', '{}'::jsonb) ON CONFLICT (type) DO NOTHING")
        .bind(format!("ghcr.io/x/v@sha256:{}", "1".repeat(64))).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ('inst-ver-warn', 'http-verified-2', '{}'::jsonb, NULL)").execute(&pool).await.unwrap();
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "root-warn-att", "root password 123").await;
    put_role(
        &client,
        addr,
        &token,
        "wide-att-role",
        json!([{"verb": "invoke", "resource": "tool:wide"}]),
    )
    .await;
    let bind = |instance: &'static str| {
        let (client, token) = (client.clone(), token.clone());
        async move {
            client.post(format!("http://{addr}/admin/bindings")).bearer_auth(&token)
                .json(&json!({"role": "wide-att-role", "subject_kind": "channel_instance", "subject": instance}))
                .send().await.unwrap().json::<serde_json::Value>().await.unwrap()
        }
    };
    let att = bind("inst-att-warn").await;
    assert_eq!(att["ceiling"], "attested-ceiling", "{att}");
    assert!(
        att["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w == "invoke tool:wide"),
        "{att}"
    );
    let ver = bind("inst-ver-warn").await;
    assert!(
        ver.get("warnings").is_none() && ver.get("ceiling").is_none(),
        "verified target: no warnings: {ver}"
    );
}

/// Forgejo #5: the U5 bind warning is computed against the instance's own
/// `ceiling_role` override, not the install-wide role: a permission the
/// override covers is not warned about, one it does not cover is, and the
/// response names the override as the cap.
#[tokio::test]
async fn binding_create_warns_against_the_instance_ceiling_role_override() {
    let (pool, _c) = test_pool().await;
    let root = seed_local_user(&pool, "root-warn-ovr", "root password 123").await;
    grant(&pool, &root, "admin", "admin:*").await;
    seed_channel_instance(&pool, "inst-ovr-warn").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "root-warn-ovr", "root password 123").await;
    put_role(
        &client,
        addr,
        &token,
        "ovr-cap",
        json!([{"verb": "invoke", "resource": "tool:covered"}]),
    )
    .await;
    sqlx::query("UPDATE channel_instance SET ceiling_role = 'ovr-cap' WHERE id = 'inst-ovr-warn'")
        .execute(&pool)
        .await
        .unwrap();
    put_role(
        &client,
        addr,
        &token,
        "ovr-bound",
        json!([{"verb": "invoke", "resource": "tool:covered"},
               {"verb": "invoke", "resource": "tool:uncovered"}]),
    )
    .await;
    let body: serde_json::Value = client
        .post(format!("http://{addr}/admin/bindings"))
        .bearer_auth(&token)
        .json(&json!({"role": "ovr-bound", "subject_kind": "channel_instance", "subject": "inst-ovr-warn"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["ceiling"], "ovr-cap", "{body}");
    assert_eq!(body["warnings"], json!(["invoke tool:uncovered"]), "{body}");
}

/// Item URL: each segment is one percent-encoded path segment (body-less DELETE/GET item routes).
fn item_url(addr: std::net::SocketAddr, segments: &[&str]) -> String {
    let mut u = reqwest::Url::parse(&format!("http://{addr}/admin")).unwrap();
    u.path_segments_mut().unwrap().extend(segments);
    u.to_string()
}
