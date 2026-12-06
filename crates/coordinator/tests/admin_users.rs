//! Integration tests for the user admin routes (Task 15,
//! docs/specs/2026-09-25-v2-registry-authz.md A16) and the A10 target-user
//! dominance guard, which this task also adds to the existing
//! `/admin/identities` link/unlink routes.
//!
//! Fixture helpers are copied from `tests/admin_roles.rs` (Task 13, the
//! freshest model), per that file's own stated convention -- each file
//! under `tests/` compiles as its own crate, so there is no shared
//! `tests/support` module to import a common set of helpers from.

use kubeclaw_broker::{Catalog, KeyRing};
use kubeclaw_coordinator::{admin_router, AdminState, ConnectionRegistry, LocalAuthenticator};
use kubeclaw_policy::{AuthzRequest, Decision, PermissionSet, PolicyEngine, SqlPolicyEngine};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

// -- fixture helpers, copied from admin_roles.rs's own stated convention --

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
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
/// target-user dominance guard's own error path.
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
/// DB error inside a route's OWN `effective_grants` call (the target-user
/// dominance guard), distinct from `SqlPolicyEngine`'s internal use of its
/// own `effective_grants` inside `authorize`, which this wrapper leaves
/// untouched by delegating the whole call.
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

async fn password_hash_of(pool: &PgPool, username: &str) -> Option<String> {
    sqlx::query_scalar(r#"SELECT password_hash FROM "user" WHERE username = $1"#)
        .bind(username)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A `tracing_subscriber::fmt::MakeWriter` that captures formatted log
/// lines into a shared buffer instead of stdout -- copied from
/// `tests/admin_roles.rs`'s `CapturingWriter`/`shared_log_buf` (fu-7 needs
/// it here to prove a submitted password never reaches a log line, on top
/// of never reaching a response body).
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

// -- end shared fixture --

/// (t1) An `admin:users`-only actor cannot reset the bootstrap admin's
/// password -- 403, and the admin's password hash is unchanged. A
/// superuser (holding the literal `admin:*` grant) doing the same succeeds.
/// Mutation that must make this fail: delete the `not_dominated` check from
/// `set_password_route` (verified directly against the handler: temporarily
/// replacing the guard's `if let Some(err) = ... { return Err(...) }` with
/// nothing made `set_password_target_guard_refuses_reset_of_a_more_privileged_admin`
/// fail with `assertion `left == right` failed ... left: 204, right: 403`,
/// restored immediately after).
#[tokio::test]
async fn set_password_target_guard_refuses_reset_of_a_more_privileged_admin() {
    let (pool, _c) = test_pool().await;
    let target = seed_local_user(&pool, "bootstrap-admin", "correct-horse-battery-14").await;
    grant(&pool, &target, "admin", "admin:*").await;

    let weak_actor = seed_local_user(&pool, "weak-admin", "correct-horse-battery-15").await;
    grant(&pool, &weak_actor, "admin", "admin:users").await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let weak_token = login(&client, addr, "weak-admin", "correct-horse-battery-15").await;

    let before_hash = password_hash_of(&pool, "bootstrap-admin").await;

    let refused = client
        .post(format!(
            "http://{addr}/admin/users/bootstrap-admin/password"
        ))
        .bearer_auth(&weak_token)
        .json(&json!({"password": "new-password-attempt-1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), reqwest::StatusCode::FORBIDDEN);
    let body = refused.text().await.unwrap();
    assert!(
        body.contains("admin") && body.contains("admin:*"),
        "403 body must name the specific uncovered grant: {body}"
    );

    let after_hash = password_hash_of(&pool, "bootstrap-admin").await;
    assert_eq!(
        before_hash, after_hash,
        "a refused set-password must not change the target's password hash"
    );

    // Positive control: a superuser resetting a non-superuser's password.
    let superuser = seed_local_user(&pool, "root-admin", "correct-horse-battery-16").await;
    grant(&pool, &superuser, "admin", "admin:*").await;
    let root_token = login(&client, addr, "root-admin", "correct-horse-battery-16").await;
    let allowed = client
        .post(format!("http://{addr}/admin/users/weak-admin/password"))
        .bearer_auth(&root_token)
        .json(&json!({"password": "new-password-attempt-2"}))
        .send()
        .await
        .unwrap();
    assert_eq!(allowed.status(), reqwest::StatusCode::OK);
}

/// User CREATE needs no guard (A10): a brand-new user has zero grants, so
/// there is nothing for the actor to fail to dominate.
#[tokio::test]
async fn create_user_needs_no_dominance_guard() {
    let (pool, _c) = test_pool().await;
    let actor = seed_local_user(&pool, "plain-user-admin", "correct-horse-battery-17").await;
    grant(&pool, &actor, "admin", "admin:users").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(
        &client,
        addr,
        "plain-user-admin",
        "correct-horse-battery-17",
    )
    .await;

    let resp = client
        .post(format!("http://{addr}/admin/users"))
        .bearer_auth(&token)
        .json(&json!({"username": "brand-new-user", "password": "a-fresh-password-1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
}

/// Creating a username that already exists is 409, and an invalid username
/// (uppercase) or too-short password is 400.
#[tokio::test]
async fn create_user_maps_conflict_and_invalid_input() {
    let (pool, _c) = test_pool().await;
    let actor = seed_local_user(&pool, "create-admin", "correct-horse-battery-33").await;
    grant(&pool, &actor, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "create-admin", "correct-horse-battery-33").await;

    let first = client
        .post(format!("http://{addr}/admin/users"))
        .bearer_auth(&token)
        .json(&json!({"username": "duplicate-user", "password": "a-fresh-password-2"}))
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), reqwest::StatusCode::CREATED);

    let dup = client
        .post(format!("http://{addr}/admin/users"))
        .bearer_auth(&token)
        .json(&json!({"username": "duplicate-user", "password": "a-fresh-password-3"}))
        .send()
        .await
        .unwrap();
    assert_eq!(dup.status(), reqwest::StatusCode::CONFLICT);

    let bad_name = client
        .post(format!("http://{addr}/admin/users"))
        .bearer_auth(&token)
        .json(&json!({"username": "Not-Lowercase", "password": "a-fresh-password-4"}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_name.status(), reqwest::StatusCode::BAD_REQUEST);

    let short_password = client
        .post(format!("http://{addr}/admin/users"))
        .bearer_auth(&token)
        .json(&json!({"username": "short-pw-user", "password": "short"}))
        .send()
        .await
        .unwrap();
    assert_eq!(short_password.status(), reqwest::StatusCode::BAD_REQUEST);

    // Control: no password at all creates a channel-only user.
    let no_password = client
        .post(format!("http://{addr}/admin/users"))
        .bearer_auth(&token)
        .json(&json!({"username": "channel-only-user"}))
        .send()
        .await
        .unwrap();
    assert_eq!(no_password.status(), reqwest::StatusCode::CREATED);
}

/// set-password on a username with no `user` row is 404.
#[tokio::test]
async fn set_password_on_an_unknown_username_is_404() {
    let (pool, _c) = test_pool().await;
    let actor = seed_local_user(&pool, "sp-404-admin", "correct-horse-battery-34").await;
    grant(&pool, &actor, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "sp-404-admin", "correct-horse-battery-34").await;

    let resp = client
        .post(format!("http://{addr}/admin/users/does-not-exist/password"))
        .bearer_auth(&token)
        .json(&json!({"password": "a-fresh-password-5"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND);
    let body: serde_json::Value = serde_json::from_str(&resp.text().await.unwrap()).unwrap();
    assert_eq!(body["code"], "not_found");
    assert_eq!(
        body["message"], "no such user",
        "a 404 never repeats the username the caller sent"
    );
}

/// (t4) Setting a password on `anonymous` is refused with 409, even for a
/// superuser -- `rbac::set_password`'s own unconditional guard, distinct
/// from (and evaluated after) the A10 dominance guard: anonymous holds
/// zero grants, so it is dominated by everyone, including an actor with no
/// business touching it.
#[tokio::test]
async fn set_password_on_anonymous_is_409_even_for_a_superuser() {
    let (pool, _c) = test_pool().await;
    let superuser = seed_local_user(&pool, "anon-guard-admin", "correct-horse-battery-35").await;
    grant(&pool, &superuser, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(
        &client,
        addr,
        "anon-guard-admin",
        "correct-horse-battery-35",
    )
    .await;

    let resp = client
        .post(format!("http://{addr}/admin/users/anonymous/password"))
        .bearer_auth(&token)
        .json(&json!({"password": "a-fresh-password-6"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT);
}

/// (t5) A user created via `POST /admin/users` with a password can then log
/// in through `/v1/session` with that same password; a user created
/// WITHOUT a password cannot log in at all (there is no hash to check
/// against).
#[tokio::test]
async fn a_created_user_can_authenticate_with_its_password_and_a_passwordless_user_cannot() {
    let (pool, _c) = test_pool().await;
    let actor = seed_local_user(&pool, "t5-admin", "correct-horse-battery-36").await;
    grant(&pool, &actor, "admin", "admin:users").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "t5-admin", "correct-horse-battery-36").await;

    let create = client
        .post(format!("http://{addr}/admin/users"))
        .bearer_auth(&token)
        .json(&json!({"username": "freshly-logged-in", "password": "log-in-with-this-1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), reqwest::StatusCode::CREATED);

    let auth = client
        .post(format!("http://{addr}/v1/session"))
        .json(&json!({"type": "local", "username": "freshly-logged-in", "password": "log-in-with-this-1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        auth.status(),
        reqwest::StatusCode::CREATED,
        "a created user must be able to log in with the password it was created with"
    );

    let create_no_pw = client
        .post(format!("http://{addr}/admin/users"))
        .bearer_auth(&token)
        .json(&json!({"username": "channel-only-2"}))
        .send()
        .await
        .unwrap();
    assert_eq!(create_no_pw.status(), reqwest::StatusCode::CREATED);

    let auth_no_pw = client
        .post(format!("http://{addr}/v1/session"))
        .json(&json!({"type": "local", "username": "channel-only-2", "password": "anything-at-all-1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        auth_no_pw.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "a user created without a password must not be able to log in locally"
    );
}

/// (t2) `admin:users` alone does not authorize linking a channel identity
/// to a MORE privileged target -- 403. The same actor linking to a
/// zero-grant user succeeds -- positive control isolating the refusal to
/// the target's grants, not to `admin:users` itself. Mutation that must
/// make this fail: delete the guard block from `link_identity_route`
/// (verified directly against the handler: removing the `if let Some(target_id) = target_id { ... }`
/// block made the FORBIDDEN assertion below fail with
/// `assertion `left == right` failed ... left: 201, right: 403`, restored
/// immediately after).
#[tokio::test]
async fn link_identity_target_guard_refuses_link_to_a_more_privileged_user() {
    let (pool, _c) = test_pool().await;
    let target = seed_local_user(&pool, "target-admin", "correct-horse-battery-18").await;
    grant(&pool, &target, "admin", "admin:*").await;
    let weak_actor = seed_local_user(&pool, "weak-linker", "correct-horse-battery-19").await;
    grant(&pool, &weak_actor, "admin", "admin:users").await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "weak-linker", "correct-horse-battery-19").await;

    let refused = client
        .post(format!("http://{addr}/admin/identities"))
        .bearer_auth(&token)
        .json(&json!({"provider": "channel:matrix-1", "subject": "attacker-controlled-id", "username": "target-admin"}))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), reqwest::StatusCode::FORBIDDEN);

    // Positive control: the same actor, linking to a zero-grant user, succeeds.
    let zero_grant_user =
        seed_local_user(&pool, "zero-grant-user", "correct-horse-battery-37").await;
    let _ = zero_grant_user; // seeded only so the username exists
    let allowed = client
        .post(format!("http://{addr}/admin/identities"))
        .bearer_auth(&token)
        .json(&json!({"provider": "channel:matrix-1", "subject": "attacker-controlled-id", "username": "zero-grant-user"}))
        .send()
        .await
        .unwrap();
    assert_eq!(allowed.status(), reqwest::StatusCode::CREATED);
}

/// (t3) Unlink follows the same rule as link: an actor who does not
/// dominate the CURRENT owner of a `(provider, subject)` link cannot remove
/// it. Mutation that must make this fail: delete the guard block from
/// `unlink_identity_route` (verified directly against the handler: removing
/// the `if let Some(target_id) = ... { ... }` block made the FORBIDDEN
/// assertion below fail with `assertion `left == right` failed ... left:
/// 204, right: 403`, restored immediately after).
#[tokio::test]
async fn unlink_identity_target_guard_refuses_unlink_from_a_more_privileged_user() {
    let (pool, _c) = test_pool().await;
    let target = seed_local_user(&pool, "unlink-target-admin", "correct-horse-battery-38").await;
    grant(&pool, &target, "admin", "admin:*").await;

    // Link as the superuser itself first (any actor who dominates the
    // target may create the link the weak actor will then try to remove).
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let target_token = login(
        &client,
        addr,
        "unlink-target-admin",
        "correct-horse-battery-38",
    )
    .await;
    let link = client
        .post(format!("http://{addr}/admin/identities"))
        .bearer_auth(&target_token)
        .json(&json!({"provider": "channel:matrix-2", "subject": "some-subject-id", "username": "unlink-target-admin"}))
        .send()
        .await
        .unwrap();
    assert_eq!(link.status(), reqwest::StatusCode::CREATED);

    let weak_actor = seed_local_user(&pool, "weak-unlinker", "correct-horse-battery-39").await;
    grant(&pool, &weak_actor, "admin", "admin:users").await;
    let weak_token = login(&client, addr, "weak-unlinker", "correct-horse-battery-39").await;

    let refused = client
        .delete(item_url(
            addr,
            &["identities", "channel:matrix-2", "some-subject-id"],
        ))
        .bearer_auth(&weak_token)
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), reqwest::StatusCode::FORBIDDEN);

    // Positive control: the dominating actor itself can unlink it.
    let allowed = client
        .delete(item_url(
            addr,
            &["identities", "channel:matrix-2", "some-subject-id"],
        ))
        .bearer_auth(&target_token)
        .send()
        .await
        .unwrap();
    assert_eq!(allowed.status(), reqwest::StatusCode::NO_CONTENT);
}

/// Controller ruling: every route in this family gets its own cross-kind
/// 403 test with a positive control -- a principal holding only a
/// DIFFERENT kind's grant (`admin:roles`) is refused with 403 on each
/// route, and `admin:users` (or superuser, for the routes needing a
/// dominated target) succeeds. Covers LIST, CREATE, set-password, link,
/// unlink -- unlink runs last since it consumes the link the test creates.
///
/// Mutation this guards against: changing the `Access::Grant` entry of
/// `POST /admin/users` or `POST /admin/users/:username/password` in the
/// admin access table (router registration) to a different kind.
#[tokio::test]
async fn each_user_route_requires_admin_users_not_a_different_kind() {
    let (pool, _c) = test_pool().await;

    let wrong = seed_local_user(&pool, "wrong-kind-admin4", "correct-horse-battery-20").await;
    grant(&pool, &wrong, "admin", "admin:roles").await;
    let right = seed_local_user(&pool, "right-kind-admin4", "correct-horse-battery-40").await;
    grant(&pool, &right, "admin", "admin:*").await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let wrong_token = login(
        &client,
        addr,
        "wrong-kind-admin4",
        "correct-horse-battery-20",
    )
    .await;
    let right_token = login(
        &client,
        addr,
        "right-kind-admin4",
        "correct-horse-battery-40",
    )
    .await;

    // 1. GET /admin/users (LIST)
    let list_wrong = client
        .get(format!("http://{addr}/admin/users"))
        .bearer_auth(&wrong_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        list_wrong.status(),
        403,
        "LIST: admin:roles alone must not authorize"
    );
    let list_right = client
        .get(format!("http://{addr}/admin/users"))
        .bearer_auth(&right_token)
        .send()
        .await
        .unwrap();
    assert_eq!(list_right.status(), 200, "LIST: admin:users must authorize");

    // 2. POST /admin/users (CREATE)
    let create_wrong = client
        .post(format!("http://{addr}/admin/users"))
        .bearer_auth(&wrong_token)
        .json(&json!({"username": "should-not-be-created"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        create_wrong.status(),
        403,
        "CREATE: admin:roles alone must not authorize"
    );
    let create_right = client
        .post(format!("http://{addr}/admin/users"))
        .bearer_auth(&right_token)
        .json(&json!({"username": "cross-kind-target", "password": "cross-kind-password-1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        create_right.status(),
        201,
        "CREATE: admin:users must authorize"
    );

    // 3. POST /admin/users/:username/password (SET-PASSWORD)
    let sp_wrong = client
        .post(format!(
            "http://{addr}/admin/users/cross-kind-target/password"
        ))
        .bearer_auth(&wrong_token)
        .json(&json!({"password": "cross-kind-password-2"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        sp_wrong.status(),
        403,
        "SET-PASSWORD: admin:roles alone must not authorize"
    );
    let sp_right = client
        .post(format!(
            "http://{addr}/admin/users/cross-kind-target/password"
        ))
        .bearer_auth(&right_token)
        .json(&json!({"password": "cross-kind-password-3"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        sp_right.status(),
        200,
        "SET-PASSWORD: admin:users must authorize"
    );

    // 4. POST /admin/identities (LINK)
    let link_wrong = client
        .post(format!("http://{addr}/admin/identities"))
        .bearer_auth(&wrong_token)
        .json(&json!({"provider": "channel:matrix-3", "subject": "cross-kind-subject", "username": "cross-kind-target"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        link_wrong.status(),
        403,
        "LINK: admin:roles alone must not authorize"
    );
    let link_right = client
        .post(format!("http://{addr}/admin/identities"))
        .bearer_auth(&right_token)
        .json(&json!({"provider": "channel:matrix-3", "subject": "cross-kind-subject", "username": "cross-kind-target"}))
        .send()
        .await
        .unwrap();
    assert_eq!(link_right.status(), 201, "LINK: admin:users must authorize");

    // 5. DELETE /admin/identities (UNLINK) -- last, consumes the link.
    let unlink_wrong = client
        .delete(item_url(
            addr,
            &["identities", "channel:matrix-3", "cross-kind-subject"],
        ))
        .bearer_auth(&wrong_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        unlink_wrong.status(),
        403,
        "UNLINK: admin:roles alone must not authorize"
    );
    let unlink_right = client
        .delete(item_url(
            addr,
            &["identities", "channel:matrix-3", "cross-kind-subject"],
        ))
        .bearer_auth(&right_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        unlink_right.status(),
        204,
        "UNLINK: admin:users must authorize"
    );
}

/// Coverage gap (matching admin_roles.rs/admin_bindings.rs's own fix round
/// 2): `FailingEffectiveGrants` delegates `authorize` to a real
/// `SqlPolicyEngine` (so `require_admin_grant` still passes) but makes
/// `effective_grants` always fail, simulating that error occurring
/// specifically inside the target-user dominance guard. Both set-password
/// and link must return 500 AND must not have written anything. Mutation
/// that must make this fail: make either route's `effective_grants` `Err`
/// arm fail open (proceed to write instead of returning 500).
#[tokio::test]
async fn effective_grants_failing_returns_500_and_writes_nothing_for_set_password_and_link() {
    let (pool, _c) = test_pool().await;
    let actor = seed_local_user(&pool, "broken-grants-admin2", "correct-horse-battery-41").await;
    grant(&pool, &actor, "admin", "admin:users").await;
    seed_local_user(&pool, "broken-grants-target", "correct-horse-battery-42").await;

    let before_hash = password_hash_of(&pool, "broken-grants-target").await;

    let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let policy: Arc<dyn PolicyEngine> = Arc::new(FailingEffectiveGrants {
        inner: SqlPolicyEngine::new(pool.clone()),
        armed: armed.clone(),
    });
    let addr =
        spawn_admin_server_with_policy(pool.clone(), Catalog { entries: vec![] }, policy).await;
    let client = reqwest::Client::new();
    let token = login(
        &client,
        addr,
        "broken-grants-admin2",
        "correct-horse-battery-41",
    )
    .await;

    armed.store(true, std::sync::atomic::Ordering::SeqCst);
    let sp_resp = client
        .post(format!(
            "http://{addr}/admin/users/broken-grants-target/password"
        ))
        .bearer_auth(&token)
        .json(&json!({"password": "should-never-be-set-1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(sp_resp.status(), reqwest::StatusCode::INTERNAL_SERVER_ERROR);
    let after_hash = password_hash_of(&pool, "broken-grants-target").await;
    assert_eq!(
        before_hash, after_hash,
        "a 500 from a failed effective_grants must not have set the password"
    );

    let link_resp = client
        .post(format!("http://{addr}/admin/identities"))
        .bearer_auth(&token)
        .json(&json!({"provider": "channel:matrix-4", "subject": "broken-grants-subject", "username": "broken-grants-target"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        link_resp.status(),
        reqwest::StatusCode::INTERNAL_SERVER_ERROR
    );
    let linked: Option<Uuid> =
        sqlx::query_scalar("SELECT user_id FROM identity WHERE provider = $1 AND subject = $2")
            .bind("channel:matrix-4")
            .bind("broken-grants-subject")
            .fetch_optional(&pool)
            .await
            .unwrap();
    assert!(
        linked.is_none(),
        "a 500 from a failed effective_grants must not have written the identity link"
    );
}

/// (fu-4, review follow-up) axum's default `JsonRejection` echoes the
/// specific offending token back verbatim -- a non-string `password` (a
/// bare number here) would otherwise put that number in the 400 body.
/// `AdminJson` maps every rejection to a fixed, generic body instead.
/// Positive control: a well-formed body still succeeds. Mutation that must
/// make this fail: revert `create_user_route`'s `AdminJson<CreateUserRequest>`
/// parameter back to plain `Json<CreateUserRequest>`.
#[tokio::test]
async fn a_malformed_json_body_gets_a_generic_400_that_never_echoes_the_offending_token() {
    let (pool, _c) = test_pool().await;
    let actor = seed_local_user(&pool, "fu4-admin", "correct-horse-battery-61").await;
    grant(&pool, &actor, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "fu4-admin", "correct-horse-battery-61").await;

    // password is a number, not a string -- CreateUserRequest::password is
    // `Option<String>`, so this fails to deserialize.
    let bad = client
        .post(format!("http://{addr}/admin/users"))
        .bearer_auth(&token)
        .json(&json!({"username": "x", "password": 12345678901234u64}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), reqwest::StatusCode::BAD_REQUEST);
    let body = bad.text().await.unwrap();
    assert!(
        !body.contains("12345678901234"),
        "the generic 400 body must never echo the offending token: {body}"
    );

    // Positive control: a well-formed body still succeeds.
    let good = client
        .post(format!("http://{addr}/admin/users"))
        .bearer_auth(&token)
        .json(&json!({"username": "fu4-good-user", "password": "a-well-formed-password-1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(good.status(), reqwest::StatusCode::CREATED);
}

/// (fu-7, review follow-up) A submitted password must never appear in any
/// response body or captured log line, across user CREATE, set-password,
/// and a failed `/v1/session`. Each of the three uses its own
/// never-reused password string, so a match against the log buffer or a
/// response body can only be a true positive.
#[tokio::test]
async fn a_submitted_password_never_appears_in_a_response_body_or_a_log_line() {
    let (pool, _c) = test_pool().await;
    let actor = seed_local_user(&pool, "fu7-admin", "correct-horse-battery-62").await;
    grant(&pool, &actor, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "fu7-admin", "correct-horse-battery-62").await;

    const CREATE_PW: &str = "fu7-create-password-zebra-1";
    const SET_PW: &str = "fu7-set-password-zebra-2";
    const AUTH_PW: &str = "fu7-wrong-password-zebra-3";

    let log_buf = shared_log_buf();
    let start = log_buf.lock().unwrap().len();

    let create = client
        .post(format!("http://{addr}/admin/users"))
        .bearer_auth(&token)
        .json(&json!({"username": "fu7-target", "password": CREATE_PW}))
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), reqwest::StatusCode::CREATED);
    let create_body = create.text().await.unwrap();
    assert!(
        !create_body.contains(CREATE_PW),
        "the create response must never echo the password: {create_body}"
    );

    let set = client
        .post(format!("http://{addr}/admin/users/fu7-target/password"))
        .bearer_auth(&token)
        .json(&json!({"password": SET_PW}))
        .send()
        .await
        .unwrap();
    assert_eq!(set.status(), reqwest::StatusCode::OK);
    let set_body = set.text().await.unwrap();
    assert!(
        !set_body.contains(SET_PW),
        "the set-password response must never echo the password: {set_body}"
    );

    let auth_fail = client
        .post(format!("http://{addr}/v1/session"))
        .json(&json!({"type": "local", "username": "fu7-target", "password": AUTH_PW}))
        .send()
        .await
        .unwrap();
    assert_eq!(auth_fail.status(), reqwest::StatusCode::UNAUTHORIZED);
    let auth_body = auth_fail.text().await.unwrap();
    assert!(
        !auth_body.contains(AUTH_PW),
        "a failed /v1/session response must never echo the password: {auth_body}"
    );

    let log_text = {
        let buf = log_buf.lock().unwrap();
        String::from_utf8(buf[start..].to_vec()).unwrap()
    };

    // (fu-e3, review follow-up) Positive controls, one per absence check
    // below: each proves log capture actually captured THIS request's own
    // audit line before trusting that request's absence assertion. Without
    // this, a broken `CapturingWriter` install (or a subscriber that never
    // got set) would make every "must never contain X" check pass
    // vacuously -- capturing nothing is indistinguishable from capturing a
    // password-free log. Mutation that must make this fail: stop
    // installing the writer (e.g. skip `shared_log_buf()`/
    // `set_global_default`) -- these presence assertions fail first,
    // before the absence assertions get a chance to pass vacuously.
    assert!(
        log_text.contains("admin rbac create") && log_text.contains("fu7-target"),
        "control: log capture must show the create's own audit line: {log_text}"
    );
    assert!(
        !log_text.contains(CREATE_PW),
        "no log line may contain the create password: {log_text}"
    );

    assert!(
        log_text.contains("admin rbac set-password") && log_text.contains("fu7-target"),
        "control: log capture must show the set-password's own audit line: {log_text}"
    );
    assert!(
        !log_text.contains(SET_PW),
        "no log line may contain the set-password password: {log_text}"
    );

    assert!(
        !log_text.contains(AUTH_PW),
        "no log line may contain the failed-authenticate password: {log_text}"
    );
}

use kubeclaw_store::identity::{link_identity, mark_needs_relink};

/// Mutation target: use `kubeclaw_store::resolve_principal` (filtered) instead of `identity::get_row` in `unlink_identity_route`.
#[tokio::test]
async fn the_a10_guard_still_applies_to_unlinking_a_needs_relink_row() {
    let (pool, _c) = test_pool().await;
    let target = seed_local_user(&pool, "relink-target-admin", "correct-horse-battery-41").await;
    grant(&pool, &target, "admin", "admin:*").await;
    link_identity(&pool, "channel:dev-9", "aci-9", "relink-target-admin")
        .await
        .unwrap();
    assert!(matches!(
        mark_needs_relink(&pool, "channel:dev-9", "aci-9")
            .await
            .unwrap(),
        kubeclaw_store::identity::Marked::NewlySet(_)
    ));
    let weak = seed_local_user(&pool, "weak-unlinker-2", "correct-horse-battery-42").await;
    grant(&pool, &weak, "admin", "admin:users").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let weak_token = login(&client, addr, "weak-unlinker-2", "correct-horse-battery-42").await;
    let strong_token = login(
        &client,
        addr,
        "relink-target-admin",
        "correct-horse-battery-41",
    )
    .await;
    let refused = client
        .delete(item_url(addr, &["identities", "channel:dev-9", "aci-9"]))
        .bearer_auth(&weak_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        refused.status(),
        reqwest::StatusCode::FORBIDDEN,
        "a needs_relink row must still be guarded"
    );
    let allowed = client
        .delete(item_url(addr, &["identities", "channel:dev-9", "aci-9"]))
        .bearer_auth(&strong_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        allowed.status(),
        reqwest::StatusCode::NO_CONTENT,
        "control: the dominating actor can unlink it"
    );
}

/// Mutation target: remove the A10 block in `clear_relink_route`.
#[tokio::test]
async fn clear_relink_is_escalation_guarded_per_identity_and_in_bulk() {
    let (pool, _c) = test_pool().await;
    let strong = seed_local_user(&pool, "relink-strong", "correct-horse-battery-51").await;
    grant(&pool, &strong, "admin", "admin:*").await;
    let weak = seed_local_user(&pool, "relink-weak", "correct-horse-battery-52").await;
    grant(&pool, &weak, "admin", "admin:users").await;
    sqlx::query(r#"INSERT INTO "user" (username) VALUES ('relink-plain')"#)
        .execute(&pool)
        .await
        .unwrap();
    // aci-s belongs to the privileged user, aci-p to an unprivileged one.
    link_identity(&pool, "channel:dev-g", "aci-s", "relink-strong")
        .await
        .unwrap();
    link_identity(&pool, "channel:dev-g", "aci-p", "relink-plain")
        .await
        .unwrap();
    for s in ["aci-s", "aci-p"] {
        mark_needs_relink(&pool, "channel:dev-g", s).await.unwrap();
    }
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let wt = login(&client, addr, "relink-weak", "correct-horse-battery-52").await;
    let st = login(&client, addr, "relink-strong", "correct-horse-battery-51").await;
    let post = |tok: String, body: Value| {
        let client = client.clone();
        async move {
            client
                .post(format!("http://{addr}/admin/identities/clear-relink"))
                .bearer_auth(tok)
                .json(&body)
                .send()
                .await
                .unwrap()
        }
    };
    let flagged = |pool: sqlx::PgPool| async move {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM identity WHERE provider='channel:dev-g' AND needs_relink",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    // per-identity: narrow admin refused, row still flagged
    let r = post(
        wt.clone(),
        json!({"instance": "dev-g", "native_identity": "aci-s"}),
    )
    .await;
    assert_eq!(r.status(), reqwest::StatusCode::FORBIDDEN);
    assert_eq!(flagged(pool.clone()).await, 2, "nothing cleared");
    // control: the narrow admin may clear a user it dominates
    let r = post(
        wt.clone(),
        json!({"instance": "dev-g", "native_identity": "aci-p"}),
    )
    .await;
    assert_eq!(r.status(), reqwest::StatusCode::OK);
    assert_eq!(flagged(pool.clone()).await, 1);
    // bulk: one flagged row (aci-s) is not dominated -> refused, nothing cleared
    let r = post(wt.clone(), json!({"instance": "dev-g"})).await;
    assert_eq!(r.status(), reqwest::StatusCode::FORBIDDEN);
    assert_eq!(flagged(pool.clone()).await, 1, "bulk refused wholesale");
    // positive control: the dominating admin succeeds
    let r = post(st, json!({"instance": "dev-g"})).await;
    assert_eq!(r.status(), reqwest::StatusCode::OK);
    assert_eq!(flagged(pool.clone()).await, 0);
}

#[tokio::test]
async fn identity_list_and_clear_relink_are_admin_users_gated_filtered_and_audited() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "relink-admin", "correct-horse-battery-43").await;
    grant(&pool, &admin, "admin", "admin:users").await;
    let other = seed_local_user(&pool, "relink-outsider", "correct-horse-battery-44").await;
    grant(&pool, &other, "admin", "admin:roles").await;
    for (p, s) in [
        ("channel:dev-a", "x"),
        ("channel:dev-a", "y"),
        ("channel:dev-b", "x"),
    ] {
        sqlx::query(r#"INSERT INTO "user" (username) VALUES ($1) ON CONFLICT DO NOTHING"#)
            .bind(format!("u-{p}-{s}"))
            .execute(&pool)
            .await
            .unwrap();
        link_identity(&pool, p, s, &format!("u-{p}-{s}"))
            .await
            .unwrap();
        mark_needs_relink(&pool, p, s).await.unwrap();
    }
    // A healthy (not flagged) link: only the unfiltered listing shows it.
    sqlx::query(r#"INSERT INTO "user" (username) VALUES ('u-healthy')"#)
        .execute(&pool)
        .await
        .unwrap();
    link_identity(&pool, "channel:dev-a", "ok", "u-healthy")
        .await
        .unwrap();
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let t = login(&client, addr, "relink-admin", "correct-horse-battery-43").await;
    let wrong = login(&client, addr, "relink-outsider", "correct-horse-battery-44").await;
    // gate (with its positive control right below)
    let r = client
        .get(format!("http://{addr}/admin/identities?needs_relink=true"))
        .bearer_auth(&wrong)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), reqwest::StatusCode::FORBIDDEN);
    let all: Value = client
        .get(format!("http://{addr}/admin/identities?needs_relink=true"))
        .bearer_auth(&t)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(all["items"].as_array().unwrap().len(), 3);
    assert!(all["next_cursor"].is_null());
    let a: Value = client
        .get(format!(
            "http://{addr}/admin/identities?needs_relink=true&instance=dev-a"
        ))
        .bearer_auth(&t)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        a["items"].as_array().unwrap().len(),
        2,
        "filtered to one instance"
    );
    // No filter: every link, the healthy one included (#34).
    let unfiltered: Value = client
        .get(format!("http://{addr}/admin/identities"))
        .bearer_auth(&t)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let items = unfiltered["items"].as_array().unwrap();
    assert_eq!(items.len(), 4);
    assert!(items
        .iter()
        .any(|i| i["subject"] == "ok" && i["needs_relink"] == false));
    // Pages of 3 rows walk through every link exactly once.
    let mut seen = Vec::new();
    let mut url = format!("http://{addr}/admin/identities?limit=3");
    loop {
        let page: Value = client
            .get(&url)
            .bearer_auth(&t)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        seen.extend(page["items"].as_array().unwrap().iter().cloned());
        match page["next_cursor"].as_str() {
            Some(c) => url = format!("http://{addr}/admin/identities?limit=3&cursor={c}"),
            None => break,
        }
    }
    assert_eq!(seen, *items, "paged rows equal the unpaged listing");
    // Bad input is a JSON error body, not a bare status.
    let bad = client
        .get(format!("http://{addr}/admin/identities?needs_relink=maybe"))
        .bearer_auth(&t)
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), reqwest::StatusCode::BAD_REQUEST);
    let bad: Value = bad.json().await.unwrap();
    assert_eq!(bad["code"], "invalid_needs_relink");
    // per-identity clear, then bulk clear: counts, audit, fingerprints kept
    let c1: Value = client
        .post(format!("http://{addr}/admin/identities/clear-relink"))
        .bearer_auth(&t)
        .json(&json!({"instance": "dev-a", "native_identity": "x"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(c1["cleared"], 1);
    let c2: Value = client
        .post(format!("http://{addr}/admin/identities/clear-relink"))
        .bearer_auth(&t)
        .json(&json!({"instance": "dev-a"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(c2["cleared"], 1, "only the rest of dev-a; dev-b untouched");
    let left: Value = client
        .get(format!("http://{addr}/admin/identities?needs_relink=true"))
        .bearer_auth(&t)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(left["items"].as_array().unwrap().len(), 1);
    let audited: Vec<String> = sqlx::query_scalar("SELECT reason FROM authz_audit WHERE resource = 'identity:key' AND reason LIKE 'needs_relink_cleared%' ORDER BY id").fetch_all(&pool).await.unwrap();
    assert_eq!(
        audited,
        vec![
            "needs_relink_cleared;via=admin_one;instance=dev-a;count=1",
            "needs_relink_cleared;via=admin_bulk;instance=dev-a;count=1"
        ],
        "the per-identity and the bulk clear are told apart"
    );
    let denied = client
        .post(format!("http://{addr}/admin/identities/clear-relink"))
        .bearer_auth(&wrong)
        .json(&json!({"instance": "dev-b"}))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), reqwest::StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn link_identity_accepts_a_fingerprint_and_refuses_an_invalid_one_with_400() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "fp-admin", "correct-horse-battery-45").await;
    grant(&pool, &admin, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let t = login(&client, addr, "fp-admin", "correct-horse-battery-45").await;
    let url = format!("http://{addr}/admin/identities");
    let bad = client.post(&url).bearer_auth(&t)
        .json(&json!({"provider": "channel:dev-fp", "subject": "s1", "username": "fp-admin", "fingerprint": "a".repeat(257)}))
        .send().await.unwrap();
    assert_eq!(bad.status(), reqwest::StatusCode::BAD_REQUEST);
    assert!(
        kubeclaw_store::identity::get_row(&pool, "channel:dev-fp", "s1")
            .await
            .unwrap()
            .is_none(),
        "nothing linked"
    );
    let ok = client.post(&url).bearer_auth(&t)
        .json(&json!({"provider": "channel:dev-fp", "subject": "s1", "username": "fp-admin", "fingerprint": "fp-1"}))
        .send().await.unwrap();
    assert_eq!(ok.status(), reqwest::StatusCode::CREATED);
    let row = kubeclaw_store::identity::get_row(&pool, "channel:dev-fp", "s1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.fingerprint.as_deref(), Some("fp-1"));
}

/// Item URL: each segment is one percent-encoded path segment (body-less DELETE/GET item routes).
fn item_url(addr: std::net::SocketAddr, segments: &[&str]) -> String {
    let mut u = reqwest::Url::parse(&format!("http://{addr}/admin")).unwrap();
    u.path_segments_mut().unwrap().extend(segments);
    u.to_string()
}
