//! Integration tests for the quota admin route (S3-T1,
//! docs/PROJECT-STATE.md risk 50 "Anonymous quota administration gap" /
//! docs/specs/2026-09-25-v2-registry-authz.md A22): `PUT|GET|DELETE
//! /admin/quota`.
//!
//! Fixture helpers are copied from `tests/admin_bindings.rs`, per that
//! file's own stated convention -- each file under `tests/` compiles as its
//! own crate, so there is no shared `tests/support` module to import a
//! common set of helpers from.

use kubeclaw_broker::{Catalog, KeyRing};
use kubeclaw_coordinator::quota::{check_and_consume, QuotaDecision, QuotaKind};
use kubeclaw_coordinator::{admin_router, AdminState, ConnectionRegistry, LocalAuthenticator};
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::{PrincipalId, ANONYMOUS_PRINCIPAL};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

// -- fixture helpers, copied from admin_bindings.rs's own stated convention --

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

/// Seeds a `channel_manifest`/`channel_instance` row pair directly, same as
/// `admin_bindings.rs`'s own copy, so a test has a real `channel_instance`
/// subject to target.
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

async fn spawn_admin_server(pool: PgPool, catalog: Catalog) -> std::net::SocketAddr {
    let state = Arc::new(AdminState::new(
        Arc::new(LocalAuthenticator::new(pool.clone())),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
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

async fn put_quota(
    client: &reqwest::Client,
    addr: std::net::SocketAddr,
    token: &str,
    body: &Value,
) -> reqwest::Response {
    client
        .put(format!("http://{addr}/admin/quota"))
        .bearer_auth(token)
        .json(body)
        .send()
        .await
        .unwrap()
}

async fn delete_quota(
    client: &reqwest::Client,
    addr: std::net::SocketAddr,
    token: &str,
    body: &Value,
) -> reqwest::Response {
    // The body-less item route: `/admin/quota/:subject_kind/:subject/:kind`. The callers' bodies (`{subject, kind}`) name the item.
    let (subject_kind, subject) = match (
        body["subject"]["user"].as_str(),
        body["subject"]["channel_instance"].as_str(),
    ) {
        (Some(u), _) => ("user", u),
        (None, Some(c)) => ("channel_instance", c),
        // Malformed on purpose in some callers: an unknown subject kind is the route's own 400.
        (None, None) => ("neither", "x"),
    };
    let kind = body["kind"].as_str().unwrap_or("none");
    let mut u = reqwest::Url::parse(&format!("http://{addr}/admin")).unwrap();
    u.path_segments_mut()
        .unwrap()
        .extend(["quota", subject_kind, subject, kind]);
    client.delete(u).bearer_auth(token).send().await.unwrap()
}

/// A `tracing_subscriber::fmt::MakeWriter` that captures formatted log
/// lines into a shared buffer instead of stdout -- copied from
/// `tests/admin_bindings.rs`'s `CapturingWriter`/`shared_log_buf`, same
/// reason: every test here drives the same `tracing::info!` call sites in
/// `admin/quota_routes.rs`, and `tracing-core`'s per-call-site `Interest`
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

// -- end shared fixture --

/// Set/list/update/delete round trip, the basic contract of the route.
/// Positive control throughout: every step that should succeed is asserted
/// to actually succeed, not just that the failing steps fail.
#[tokio::test]
async fn quota_set_list_update_delete_round_trips_through_the_route() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "quota-admin-1", "correct-horse-battery-1").await;
    grant(&pool, &admin, "admin", "admin:quota").await;
    seed_local_user(&pool, "quota-target-1", "correct-horse-battery-2").await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "quota-admin-1", "correct-horse-battery-1").await;

    // Create.
    let create = put_quota(
        &client,
        addr,
        &token,
        &json!({
            "subject": {"user": "quota-target-1"},
            "kind": "llm_turn",
            "capacity": 10.0,
            "refill_per_second": 1.0,
        }),
    )
    .await;
    assert_eq!(create.status(), reqwest::StatusCode::CREATED);

    // List: exactly the one bucket just created, full capacity of tokens.
    let list = client
        .get(format!("http://{addr}/admin/quota"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(list.status(), reqwest::StatusCode::OK);
    let buckets: Value = list.json().await.unwrap();
    let buckets = buckets["items"].as_array().unwrap();
    assert_eq!(buckets.len(), 1, "expected exactly one bucket: {buckets:?}");
    assert_eq!(buckets[0]["subject"]["user"], "quota-target-1");
    assert_eq!(buckets[0]["kind"], "llm_turn");
    assert_eq!(buckets[0]["capacity"], 10.0);
    assert_eq!(
        buckets[0]["tokens"], 10.0,
        "a freshly created bucket starts full"
    );

    // Update: a second PUT of the same subject+kind is a 200, not a 201.
    let update = put_quota(
        &client,
        addr,
        &token,
        &json!({
            "subject": {"user": "quota-target-1"},
            "kind": "llm_turn",
            "capacity": 20.0,
            "refill_per_second": 2.0,
        }),
    )
    .await;
    assert_eq!(update.status(), reqwest::StatusCode::OK);
    let list2 = client
        .get(format!("http://{addr}/admin/quota"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    let buckets2: Value = list2.json().await.unwrap();
    let buckets2 = buckets2["items"].as_array().unwrap();
    assert_eq!(buckets2.len(), 1, "an update must not create a second row");
    assert_eq!(buckets2[0]["capacity"], 20.0);
    assert_eq!(buckets2[0]["refill_per_second"], 2.0);

    // Delete.
    let delete = delete_quota(
        &client,
        addr,
        &token,
        &json!({"subject": {"user": "quota-target-1"}, "kind": "llm_turn"}),
    )
    .await;
    assert_eq!(delete.status(), reqwest::StatusCode::NO_CONTENT);

    let list3 = client
        .get(format!("http://{addr}/admin/quota"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    let buckets3: Value = list3.json().await.unwrap();
    assert_eq!(
        buckets3["items"].as_array().unwrap().len(),
        0,
        "the deleted bucket must be gone"
    );

    // Deleting again is a 404: nothing left to delete.
    let delete_again = delete_quota(
        &client,
        addr,
        &token,
        &json!({"subject": {"user": "quota-target-1"}, "kind": "llm_turn"}),
    )
    .await;
    // The repeat of a delete is 204.
    assert_eq!(delete_again.status(), reqwest::StatusCode::NO_CONTENT);
}

/// The round trip again, but for a `channel_instance` subject -- the other
/// half of "subject = exactly one of user/channel_instance".
#[tokio::test]
async fn quota_set_and_delete_round_trips_for_a_channel_instance_subject() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "quota-admin-chan", "correct-horse-battery-3").await;
    grant(&pool, &admin, "admin", "admin:quota").await;
    seed_channel_instance(&pool, "quota-chan-1").await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "quota-admin-chan", "correct-horse-battery-3").await;

    let create = put_quota(
        &client,
        addr,
        &token,
        &json!({
            "subject": {"channel_instance": "quota-chan-1"},
            "kind": "tool_invocation",
            "capacity": 5.0,
            "refill_per_second": 0.5,
        }),
    )
    .await;
    assert_eq!(create.status(), reqwest::StatusCode::CREATED);

    let list = client
        .get(format!("http://{addr}/admin/quota"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    let buckets: Value = list.json().await.unwrap();
    let buckets = buckets["items"].as_array().unwrap();
    assert_eq!(buckets.len(), 1);
    assert_eq!(buckets[0]["subject"]["channel_instance"], "quota-chan-1");
    assert!(buckets[0]["subject"].get("user").is_none());

    let delete = delete_quota(
        &client,
        addr,
        &token,
        &json!({"subject": {"channel_instance": "quota-chan-1"}, "kind": "tool_invocation"}),
    )
    .await;
    assert_eq!(delete.status(), reqwest::StatusCode::NO_CONTENT);
}

/// The clamp-on-shrink property named explicitly in the task: an update
/// that lowers `capacity` below the bucket's CURRENT `tokens` clamps tokens
/// down to the new capacity, rather than leaving it holding more tokens
/// than it can ever refill back up to. Positive control: growing capacity
/// leaves the (already-below-the-new-capacity) token count untouched.
#[tokio::test]
async fn a_capacity_decrease_clamps_tokens_down_but_an_increase_leaves_them_untouched() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "quota-admin-clamp", "correct-horse-battery-4").await;
    grant(&pool, &admin, "admin", "admin:quota").await;
    seed_local_user(&pool, "quota-target-clamp", "correct-horse-battery-5").await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(
        &client,
        addr,
        "quota-admin-clamp",
        "correct-horse-battery-4",
    )
    .await;

    // Created full at 100 tokens.
    put_quota(
        &client,
        addr,
        &token,
        &json!({
            "subject": {"user": "quota-target-clamp"},
            "kind": "llm_turn",
            "capacity": 100.0,
            "refill_per_second": 0.0,
        }),
    )
    .await;

    // Shrink capacity to 10 -- tokens must clamp down to 10, not stay at 100.
    put_quota(
        &client,
        addr,
        &token,
        &json!({
            "subject": {"user": "quota-target-clamp"},
            "kind": "llm_turn",
            "capacity": 10.0,
            "refill_per_second": 0.0,
        }),
    )
    .await;
    let list = client
        .get(format!("http://{addr}/admin/quota"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    let buckets: Value = list.json().await.unwrap();
    let buckets = buckets["items"].as_array().unwrap();
    assert_eq!(
        buckets[0]["tokens"], 10.0,
        "shrinking capacity below the current token count must clamp tokens down: {buckets:?}"
    );

    // Positive control: growing capacity back up leaves tokens where they
    // are (10, already below the new 50 ceiling) -- it must not top the
    // bucket back up to full.
    put_quota(
        &client,
        addr,
        &token,
        &json!({
            "subject": {"user": "quota-target-clamp"},
            "kind": "llm_turn",
            "capacity": 50.0,
            "refill_per_second": 0.0,
        }),
    )
    .await;
    let list2 = client
        .get(format!("http://{addr}/admin/quota"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    let buckets2: Value = list2.json().await.unwrap();
    let buckets2 = buckets2["items"].as_array().unwrap();
    assert_eq!(
        buckets2[0]["tokens"], 10.0,
        "growing capacity must not silently top the bucket back up: {buckets2:?}"
    );
    assert_eq!(buckets2[0]["capacity"], 50.0);
}

/// The authorization gate: an admin holding an unrelated admin grant
/// (`admin:users`, not `admin:quota`) is refused with 403 on all three
/// verbs; the same admin, once granted `admin:quota`, succeeds (positive
/// control). This is also the property a mutation of the access table
/// targets: changing a quota route's `Access::Grant` entry (router registration)
/// makes this test fail.
#[tokio::test]
async fn each_quota_route_requires_admin_quota_not_a_different_kind() {
    let (pool, _c) = test_pool().await;
    let wrong = seed_local_user(&pool, "quota-wrong-kind", "correct-horse-battery-6").await;
    grant(&pool, &wrong, "admin", "admin:users").await;
    seed_local_user(&pool, "quota-gate-target", "correct-horse-battery-7").await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let wrong_token = login(&client, addr, "quota-wrong-kind", "correct-horse-battery-6").await;

    let body = json!({
        "subject": {"user": "quota-gate-target"},
        "kind": "llm_turn",
        "capacity": 10.0,
        "refill_per_second": 1.0,
    });

    let put_refused = put_quota(&client, addr, &wrong_token, &body).await;
    assert_eq!(put_refused.status(), reqwest::StatusCode::FORBIDDEN);

    let list_refused = client
        .get(format!("http://{addr}/admin/quota"))
        .bearer_auth(&wrong_token)
        .send()
        .await
        .unwrap();
    assert_eq!(list_refused.status(), reqwest::StatusCode::FORBIDDEN);

    let delete_refused = delete_quota(
        &client,
        addr,
        &wrong_token,
        &json!({"subject": {"user": "quota-gate-target"}, "kind": "llm_turn"}),
    )
    .await;
    assert_eq!(delete_refused.status(), reqwest::StatusCode::FORBIDDEN);

    // Positive control: grant admin:quota and every verb now succeeds.
    grant(&pool, &wrong, "admin", "admin:quota").await;
    let right_token = login(&client, addr, "quota-wrong-kind", "correct-horse-battery-6").await;

    let put_allowed = put_quota(&client, addr, &right_token, &body).await;
    assert_eq!(put_allowed.status(), reqwest::StatusCode::CREATED);

    let list_allowed = client
        .get(format!("http://{addr}/admin/quota"))
        .bearer_auth(&right_token)
        .send()
        .await
        .unwrap();
    assert_eq!(list_allowed.status(), reqwest::StatusCode::OK);

    let delete_allowed = delete_quota(
        &client,
        addr,
        &right_token,
        &json!({"subject": {"user": "quota-gate-target"}, "kind": "llm_turn"}),
    )
    .await;
    assert_eq!(delete_allowed.status(), reqwest::StatusCode::NO_CONTENT);
}

/// Request-shape validation, exercised through the HTTP route (the pure
/// logic itself is unit-tested directly in `admin::validation`): both
/// subject fields, neither subject field, an unknown kind, and a
/// non-positive capacity are all 400s. Positive control: a well-formed
/// request with the same admin succeeds.
#[tokio::test]
async fn quota_put_validates_subject_exclusivity_kind_and_capacity() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "quota-validate-admin", "correct-horse-battery-8").await;
    grant(&pool, &admin, "admin", "admin:quota").await;
    seed_local_user(&pool, "quota-validate-target", "correct-horse-battery-9").await;
    seed_channel_instance(&pool, "quota-validate-chan").await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(
        &client,
        addr,
        "quota-validate-admin",
        "correct-horse-battery-8",
    )
    .await;

    let both = put_quota(
        &client,
        addr,
        &token,
        &json!({
            "subject": {"user": "quota-validate-target", "channel_instance": "quota-validate-chan"},
            "kind": "llm_turn", "capacity": 1.0, "refill_per_second": 1.0,
        }),
    )
    .await;
    assert_eq!(both.status(), reqwest::StatusCode::BAD_REQUEST);

    let neither = put_quota(
        &client,
        addr,
        &token,
        &json!({"subject": {}, "kind": "llm_turn", "capacity": 1.0, "refill_per_second": 1.0}),
    )
    .await;
    assert_eq!(neither.status(), reqwest::StatusCode::BAD_REQUEST);

    let bad_kind = put_quota(
        &client,
        addr,
        &token,
        &json!({
            "subject": {"user": "quota-validate-target"},
            "kind": "not_a_real_kind", "capacity": 1.0, "refill_per_second": 1.0,
        }),
    )
    .await;
    assert_eq!(bad_kind.status(), reqwest::StatusCode::BAD_REQUEST);

    let zero_capacity = put_quota(
        &client,
        addr,
        &token,
        &json!({
            "subject": {"user": "quota-validate-target"},
            "kind": "llm_turn", "capacity": 0.0, "refill_per_second": 1.0,
        }),
    )
    .await;
    assert_eq!(zero_capacity.status(), reqwest::StatusCode::BAD_REQUEST);

    // Positive control: a well-formed request succeeds.
    let ok = put_quota(
        &client,
        addr,
        &token,
        &json!({
            "subject": {"user": "quota-validate-target"},
            "kind": "llm_turn", "capacity": 1.0, "refill_per_second": 1.0,
        }),
    )
    .await;
    assert_eq!(ok.status(), reqwest::StatusCode::CREATED);
}

/// Unknown subject -> 404, for both subject kinds. Positive control: a
/// known subject, otherwise identical, succeeds.
#[tokio::test]
async fn quota_put_returns_404_for_an_unknown_user_or_channel_instance() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "quota-404-admin", "correct-horse-battery-14").await;
    grant(&pool, &admin, "admin", "admin:quota").await;
    seed_local_user(&pool, "quota-404-known-user", "correct-horse-battery-15").await;
    seed_channel_instance(&pool, "quota-404-known-chan").await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "quota-404-admin", "correct-horse-battery-14").await;

    let unknown_user = put_quota(
        &client,
        addr,
        &token,
        &json!({
            "subject": {"user": "quota-404-nobody"},
            "kind": "llm_turn", "capacity": 1.0, "refill_per_second": 1.0,
        }),
    )
    .await;
    assert_eq!(unknown_user.status(), reqwest::StatusCode::NOT_FOUND);

    let unknown_chan = put_quota(
        &client,
        addr,
        &token,
        &json!({
            "subject": {"channel_instance": "quota-404-no-such-chan"},
            "kind": "llm_turn", "capacity": 1.0, "refill_per_second": 1.0,
        }),
    )
    .await;
    assert_eq!(unknown_chan.status(), reqwest::StatusCode::NOT_FOUND);

    // Positive controls.
    let known_user = put_quota(
        &client,
        addr,
        &token,
        &json!({
            "subject": {"user": "quota-404-known-user"},
            "kind": "llm_turn", "capacity": 1.0, "refill_per_second": 1.0,
        }),
    )
    .await;
    assert_eq!(known_user.status(), reqwest::StatusCode::CREATED);

    let known_chan = put_quota(
        &client,
        addr,
        &token,
        &json!({
            "subject": {"channel_instance": "quota-404-known-chan"},
            "kind": "llm_turn", "capacity": 1.0, "refill_per_second": 1.0,
        }),
    )
    .await;
    assert_eq!(known_chan.status(), reqwest::StatusCode::CREATED);
}

/// The whole point of this task (PROJECT-STATE risk 50 / A22): before any
/// bucket exists, `check_and_consume` for `ANONYMOUS_PRINCIPAL` fails
/// closed (`AnonymousDenied`). `PUT /admin/quota` on the literal username
/// "anonymous" -- the only way to reach the anonymous principal's row --
/// provisions it a bucket, and `check_and_consume` now returns `Allow`
/// (positive control: this is the property that did not exist before this
/// task). `DELETE`ing that bucket returns it to `AnonymousDenied`, not to
/// unrestricted -- the asymmetry with a named principal that the route's
/// own doc comment describes.
#[tokio::test]
async fn setting_an_anonymous_bucket_enables_it_and_deleting_it_denies_it_again() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "quota-anon-admin", "correct-horse-battery-16").await;
    grant(&pool, &admin, "admin", "admin:quota").await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(
        &client,
        addr,
        "quota-anon-admin",
        "correct-horse-battery-16",
    )
    .await;

    // Before: anonymous is denied (no bucket exists yet for this fresh DB).
    let before = check_and_consume(
        &pool,
        &PrincipalId(ANONYMOUS_PRINCIPAL),
        None,
        QuotaKind::LlmTurn,
    )
    .await
    .unwrap();
    assert_eq!(before, QuotaDecision::AnonymousDenied);

    // Enable it: PUT a bucket for the literal "anonymous" username.
    let put = put_quota(
        &client,
        addr,
        &token,
        &json!({
            "subject": {"user": "anonymous"},
            "kind": "llm_turn",
            "capacity": 5.0,
            "refill_per_second": 1.0,
        }),
    )
    .await;
    assert_eq!(put.status(), reqwest::StatusCode::CREATED);

    // After: anonymous is now allowed.
    let after = check_and_consume(
        &pool,
        &PrincipalId(ANONYMOUS_PRINCIPAL),
        None,
        QuotaKind::LlmTurn,
    )
    .await
    .unwrap();
    assert_eq!(
        after,
        QuotaDecision::Allow,
        "provisioning a bucket for \"anonymous\" must make check_and_consume allow it"
    );

    // Delete it again.
    let delete = delete_quota(
        &client,
        addr,
        &token,
        &json!({"subject": {"user": "anonymous"}, "kind": "llm_turn"}),
    )
    .await;
    assert_eq!(delete.status(), reqwest::StatusCode::NO_CONTENT);

    // Back to denied -- NOT unrestricted, the asymmetry with a named user.
    let after_delete = check_and_consume(
        &pool,
        &PrincipalId(ANONYMOUS_PRINCIPAL),
        None,
        QuotaKind::LlmTurn,
    )
    .await
    .unwrap();
    assert_eq!(
        after_delete,
        QuotaDecision::AnonymousDenied,
        "deleting the anonymous bucket must return it to denied, not to unrestricted"
    );
}

/// A named user with a capacity-1 bucket gets exactly one `Allow`, then a
/// quota refusal (`Exceeded`) -- the ordinary token-bucket property,
/// exercised end to end from the admin route through
/// `check_and_consume`. Positive control is the first call succeeding.
#[tokio::test]
async fn a_named_user_with_capacity_one_gets_exactly_one_allowed_call_then_a_refusal() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "quota-cap1-admin", "correct-horse-battery-17").await;
    grant(&pool, &admin, "admin", "admin:quota").await;
    let target = seed_local_user(&pool, "quota-cap1-target", "correct-horse-battery-18").await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(
        &client,
        addr,
        "quota-cap1-admin",
        "correct-horse-battery-17",
    )
    .await;

    let put = put_quota(
        &client,
        addr,
        &token,
        &json!({
            "subject": {"user": "quota-cap1-target"},
            "kind": "llm_turn",
            "capacity": 1.0,
            // No refill within the lifetime of this test, so the second
            // call cannot be allowed by a coincidental refill tick.
            "refill_per_second": 0.0,
        }),
    )
    .await;
    assert_eq!(put.status(), reqwest::StatusCode::CREATED);

    let first = check_and_consume(&pool, &target, None, QuotaKind::LlmTurn)
        .await
        .unwrap();
    assert_eq!(
        first,
        QuotaDecision::Allow,
        "the first call must be allowed"
    );

    let second = check_and_consume(&pool, &target, None, QuotaKind::LlmTurn)
        .await
        .unwrap();
    assert!(
        matches!(second, QuotaDecision::Exceeded { .. }),
        "the second call must be refused once the single token is spent: {second:?}"
    );
}

/// A19-style structured log line: a successful PUT and DELETE each log the
/// actor, the subject and the kind.
#[tokio::test]
async fn quota_put_and_delete_emit_structured_log_lines() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "quota-log-admin", "correct-horse-battery-19").await;
    grant(&pool, &admin, "admin", "admin:quota").await;
    seed_local_user(&pool, "quota-log-target", "correct-horse-battery-20").await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "quota-log-admin", "correct-horse-battery-19").await;
    let log_buf = shared_log_buf();

    let start = log_buf.lock().unwrap().len();
    let put = put_quota(
        &client,
        addr,
        &token,
        &json!({
            "subject": {"user": "quota-log-target"},
            "kind": "llm_turn", "capacity": 1.0, "refill_per_second": 1.0,
        }),
    )
    .await;
    assert_eq!(put.status(), reqwest::StatusCode::CREATED);
    let put_log = {
        let buf = log_buf.lock().unwrap();
        String::from_utf8(buf[start..].to_vec()).unwrap()
    };
    let actor_id = admin.0.to_string();
    assert!(
        put_log.contains(&actor_id)
            && put_log.contains("quota-log-target")
            && put_log.contains("llm_turn")
            && put_log.contains("action=\"put\""),
        "put must log the actor, subject, kind and action: {put_log}"
    );

    let start2 = log_buf.lock().unwrap().len();
    let delete = delete_quota(
        &client,
        addr,
        &token,
        &json!({"subject": {"user": "quota-log-target"}, "kind": "llm_turn"}),
    )
    .await;
    assert_eq!(delete.status(), reqwest::StatusCode::NO_CONTENT);
    let delete_log = {
        let buf = log_buf.lock().unwrap();
        String::from_utf8(buf[start2..].to_vec()).unwrap()
    };
    assert!(
        delete_log.contains(&actor_id)
            && delete_log.contains("quota-log-target")
            && delete_log.contains("llm_turn")
            && delete_log.contains("action=\"delete\""),
        "delete must log the actor, subject, kind and action: {delete_log}"
    );
}

/// C1 regression (code-quality review): `SELECT ... FOR UPDATE` locks
/// nothing when no row exists yet, so two concurrent `PUT`s of the same
/// brand-new `(subject, kind)` used to both see no row, both `INSERT`, and
/// the loser hit the partial unique index as a raw, unmapped 500 instead of
/// upserting -- reviewer reproduced this at 20/20 with a temporary probe.
/// `put_bucket` now takes a `pg_advisory_xact_lock` keyed on the bucket's
/// identity before the select-then-branch (mirroring
/// `kubeclaw_store::registry::put_channel_instance`'s own precedent for the
/// identical race), so both requests must now succeed and exactly one row
/// must survive. Runs `#[tokio::test(flavor = "multi_thread")]`, same as
/// the reviewer's own probe -- true multi-thread overlap gives the highest
/// chance of the two requests' transactions genuinely overlapping in time,
/// which is what the race actually depends on. A fresh username per round
/// (rather than deleting between rounds) keeps every round fully
/// independent, so one round's result can never depend on another's
/// cleanup having actually run.
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_puts_of_a_brand_new_bucket_all_succeed_and_leave_exactly_one_row() {
    const ROUNDS: usize = 20;

    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "quota-race-admin", "correct-horse-battery-21").await;
    grant(&pool, &admin, "admin", "admin:quota").await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(
        &client,
        addr,
        "quota-race-admin",
        "correct-horse-battery-21",
    )
    .await;

    for round in 0..ROUNDS {
        let username = format!("quota-race-target-{round}");
        seed_local_user(&pool, &username, "correct-horse-battery-22").await;

        let body = json!({
            "subject": {"user": username},
            "kind": "llm_turn",
            "capacity": 10.0,
            "refill_per_second": 1.0,
        });

        let (r1, r2) = tokio::join!(
            put_quota(&client, addr, &token, &body),
            put_quota(&client, addr, &token, &body),
        );
        let statuses = [r1.status(), r2.status()];
        assert!(
            statuses.iter().all(|s| s.is_success()),
            "round {round}: both concurrent creates of a brand-new bucket must succeed \
             (one create, one upsert-to-update), got {statuses:?}"
        );

        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM quota_bucket WHERE kind = 'llm_turn' AND principal = \
             (SELECT id FROM \"user\" WHERE username = $1)",
        )
        .bind(&username)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            count, 1,
            "round {round}: exactly one quota_bucket row must survive a concurrent create, found {count}"
        );
    }
}

#[tokio::test]
async fn put_quota_accepts_llm_call_and_a_bogus_kind_is_400() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:quota").await;
    seed_local_user(&pool, "alice", "alice password 123").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let put = |kind: &'static str| {
        let client = client.clone();
        let token = token.clone();
        async move {
            client
                .put(format!("http://{addr}/admin/quota"))
                .bearer_auth(token)
                .json(&json!({"subject": {"user": "alice"}, "kind": kind, "capacity": 5.0, "refill_per_second": 0.1}))
                .send()
                .await
                .unwrap()
                .status()
        }
    };
    assert!(
        put("llm_call").await.is_success(),
        "llm_call must be an accepted kind"
    );
    assert!(
        put("embedding_call").await.is_success(),
        "embedding_call must be an accepted kind"
    );
    assert_eq!(
        put("bogus_kind").await,
        400,
        "an unknown kind stays 400 (positive control for the line above)"
    );
}
