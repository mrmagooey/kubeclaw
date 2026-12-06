//! Integration tests for the audit-log admin route (S3-T3, gap-closure
//! audit finding N3): `GET /admin/audit/authz`.
//!
//! Fixture helpers are copied from `tests/admin_quota.rs`'s own stated
//! convention (itself copied from `tests/admin_bindings.rs`) -- each file
//! under `tests/` compiles as its own crate, so there is no shared
//! `tests/support` module to import a common set of helpers from.

use kubeclaw_broker::{Catalog, KeyRing};
use kubeclaw_coordinator::{admin_router, AdminState, ConnectionRegistry, LocalAuthenticator};
use kubeclaw_policy::{AuthzRequest, Decision, PolicyEngine, ResourceRef, SqlPolicyEngine, Verb};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

// -- fixture helpers, copied from admin_quota.rs's own stated convention --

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

/// A real `authorize()` call through `SqlPolicyEngine`, exactly the code
/// path `crates/policy/src/sql.rs`'s own doc comment says is the only
/// writer of `authz_audit` rows -- this is how every test in this file
/// seeds its fixture data, rather than inserting `authz_audit` rows
/// directly, so the tests exercise the real write path this route reads
/// back.
async fn authorize(pool: &PgPool, principal: PrincipalId, verb: Verb, resource: &str) -> Decision {
    let engine = SqlPolicyEngine::new(pool.clone());
    engine
        .authorize(&AuthzRequest {
            principal,
            verb,
            resource: ResourceRef(resource.to_string()),
            channel: None,
            via: None,
            rationale: None,
            agent_run: None,
        })
        .await
        .expect("authorize")
}

async fn get_audit(
    client: &reqwest::Client,
    addr: std::net::SocketAddr,
    token: &str,
    query: &str,
) -> reqwest::Response {
    client
        .get(format!("http://{addr}/admin/audit/authz{query}"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
}

// -- end shared fixture --

/// The basic contract: two real `authorize()` decisions (one allow, one
/// deny, for two different principals against the same resource) both show
/// up, newest first, and `user`/`verdict`/`resource` filters each narrow
/// correctly. Positive control throughout: every filter that SHOULD match
/// is asserted to actually match, not just that the wrong filter excludes.
#[tokio::test]
async fn audit_authz_lists_real_decisions_newest_first_and_filters_by_user_verdict_resource() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "audit-admin-1", "correct-horse-battery-1").await;
    grant(&pool, &admin, "admin", "admin:audit").await;
    let alice = seed_local_user(&pool, "audit-alice-1", "correct-horse-battery-2").await;
    let bob = seed_local_user(&pool, "audit-bob-1", "correct-horse-battery-3").await;
    grant(&pool, &alice, "invoke", "tool:web_search").await;
    // bob gets no grant at all -- his authorize() call denies.

    // alice's call allows; bob's denies. Both against the same resource.
    let alice_decision = authorize(&pool, alice, Verb::Invoke, "tool:web_search").await;
    assert!(
        matches!(alice_decision, Decision::Allow),
        "fixture setup: alice must be allowed, got {alice_decision:?}"
    );
    let bob_decision = authorize(&pool, bob, Verb::Invoke, "tool:web_search").await;
    assert!(
        matches!(bob_decision, Decision::Deny { .. }),
        "fixture setup: bob must be denied, got {bob_decision:?}"
    );

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "audit-admin-1", "correct-horse-battery-1").await;

    // Note: the access middleware (`admin::access::enforce`) calls `authorize()` for the
    // caller's own `admin:audit` grant -- same as every other admin route
    // -- so EVERY call this test makes to the route below writes its own
    // `resource = "admin:audit"` row too. Every assertion in this test
    // therefore scopes to `resource=tool:web_search` so that self-written
    // bookkeeping row (a different resource, a different principal) can
    // never be mistaken for one of the two fixture rows under test.
    let scope = "resource=tool:web_search";

    // Both rows, newest (bob's, written second) first.
    let all = get_audit(&client, addr, &token, &format!("?{scope}")).await;
    assert_eq!(all.status(), reqwest::StatusCode::OK);
    let rows: Value = all.json().await.unwrap();
    let rows = rows["items"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "expected exactly two rows: {rows:?}");
    assert_eq!(
        rows[0]["user"]["username"], "audit-bob-1",
        "newest (bob) must be first"
    );
    assert_eq!(rows[0]["verdict"], "deny");
    assert_eq!(rows[1]["user"]["username"], "audit-alice-1");
    assert_eq!(rows[1]["verdict"], "allow");
    assert_eq!(rows[0]["resource"], "tool:web_search");
    assert!(rows[0]["id"].as_i64().unwrap() > rows[1]["id"].as_i64().unwrap());

    // user=audit-alice-1: only alice's row.
    let by_user = get_audit(
        &client,
        addr,
        &token,
        &format!("?{scope}&user=audit-alice-1"),
    )
    .await;
    let by_user: Value = by_user.json().await.unwrap();
    let by_user = by_user["items"].as_array().unwrap();
    assert_eq!(by_user.len(), 1);
    assert_eq!(by_user[0]["user"]["username"], "audit-alice-1");
    assert_eq!(by_user[0]["verdict"], "allow");

    // verdict=deny: only bob's row (admin's own bookkeeping row is always
    // "allow", so this filter alone would already exclude it -- the
    // `scope` filter is kept anyway for consistency with the rest of the
    // test and so a future fixture tool named "deny"-adjacent can't
    // collide).
    let by_verdict = get_audit(&client, addr, &token, &format!("?{scope}&verdict=deny")).await;
    let by_verdict: Value = by_verdict.json().await.unwrap();
    let by_verdict = by_verdict["items"].as_array().unwrap();
    assert_eq!(by_verdict.len(), 1);
    assert_eq!(by_verdict[0]["user"]["username"], "audit-bob-1");

    // resource=tool:web_search matches both (just re-asserts `all` above);
    // a different resource matches neither (negative control, in the same
    // test as the positive above).
    let by_other_resource = get_audit(&client, addr, &token, "?resource=tool:other").await;
    let by_other_resource: Value = by_other_resource.json().await.unwrap();
    assert_eq!(by_other_resource["items"].as_array().unwrap().len(), 0);

    // Unknown user -> 404.
    let unknown = get_audit(&client, addr, &token, "?user=nobody-such-user").await;
    assert_eq!(unknown.status(), reqwest::StatusCode::NOT_FOUND);
}

/// Keyset pagination via `cursor`: `limit=2` returns the two newest rows
/// of three; the returned `next_cursor` returns exactly the
/// remaining oldest row, with no overlap and no gap.
#[tokio::test]
async fn audit_authz_paginates_with_cursor_keyset_no_overlap_no_gap() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "audit-admin-2", "correct-horse-battery-4").await;
    grant(&pool, &admin, "admin", "admin:audit").await;
    let alice = seed_local_user(&pool, "audit-alice-2", "correct-horse-battery-5").await;
    grant(&pool, &alice, "invoke", "tool:web_search").await;

    // Three real authorize() calls, in order, all allowed.
    for _ in 0..3 {
        let d = authorize(&pool, alice, Verb::Invoke, "tool:web_search").await;
        assert!(matches!(d, Decision::Allow));
    }

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "audit-admin-2", "correct-horse-battery-4").await;

    // Every call below also scopes to `resource=tool:web_search` -- same
    // reasoning as the previous test's own `scope` comment: the admin's
    // own `admin:audit` grant check writes a bookkeeping row (resource
    // "admin:audit") on every one of these requests too, and without the
    // filter it would land newest-first ahead of the fixture rows under
    // test, throwing off both the count and the keyset boundary.
    let page1 = get_audit(&client, addr, &token, "?resource=tool:web_search&limit=2").await;
    assert_eq!(page1.status(), reqwest::StatusCode::OK);
    let page1: Value = page1.json().await.unwrap();
    let next_cursor = page1["next_cursor"]
        .as_str()
        .expect("a third row remains")
        .to_string();
    let page1 = page1["items"].as_array().unwrap();
    assert_eq!(page1.len(), 2, "expected exactly two rows: {page1:?}");
    let ids: Vec<i64> = page1.iter().map(|r| r["id"].as_i64().unwrap()).collect();
    assert!(ids[0] > ids[1], "page 1 must be newest-first");

    let before_id = ids[1];
    let page2 = get_audit(
        &client,
        addr,
        &token,
        &format!("?resource=tool:web_search&cursor={next_cursor}"),
    )
    .await;
    assert_eq!(page2.status(), reqwest::StatusCode::OK);
    let page2: Value = page2.json().await.unwrap();
    assert!(page2["next_cursor"].is_null(), "last page");
    let page2 = page2["items"].as_array().unwrap();
    assert_eq!(
        page2.len(),
        1,
        "expected exactly the one remaining row: {page2:?}"
    );
    let page2_id = page2[0]["id"].as_i64().unwrap();
    assert!(page2_id < before_id, "page 2 rows must all be < before_id");
    assert!(
        !ids.contains(&page2_id),
        "page 2 must not repeat a row already returned in page 1"
    );
}

/// Request-shape validation: an unrecognized `verdict`, an out-of-range
/// `limit`, and an unparsable `since` are all 400s. Positive control: a
/// well-formed request with the same admin succeeds.
#[tokio::test]
async fn audit_authz_validates_verdict_limit_and_since() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "audit-admin-3", "correct-horse-battery-6").await;
    grant(&pool, &admin, "admin", "admin:audit").await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "audit-admin-3", "correct-horse-battery-6").await;

    let bad_verdict = get_audit(&client, addr, &token, "?verdict=sideways").await;
    assert_eq!(bad_verdict.status(), reqwest::StatusCode::BAD_REQUEST);

    let zero_limit = get_audit(&client, addr, &token, "?limit=0").await;
    assert_eq!(zero_limit.status(), reqwest::StatusCode::BAD_REQUEST);

    let huge_limit = get_audit(&client, addr, &token, "?limit=501").await;
    assert_eq!(huge_limit.status(), reqwest::StatusCode::BAD_REQUEST);

    let bad_since = get_audit(&client, addr, &token, "?since=not-a-timestamp").await;
    assert_eq!(bad_since.status(), reqwest::StatusCode::BAD_REQUEST);

    // Positive control: everything well-formed succeeds.
    let ok = get_audit(
        &client,
        addr,
        &token,
        "?verdict=allow&limit=10&since=2020-01-01T00:00:00Z",
    )
    .await;
    assert_eq!(ok.status(), reqwest::StatusCode::OK);
}

/// The authorization gate: an admin holding an unrelated admin grant
/// (`admin:quota`, not `admin:audit`) is refused with 403; the same admin,
/// once granted `admin:audit`, succeeds (positive control). Also proves the
/// bootstrap `admin:*` wildcard covers `admin:audit` through the same
/// generic `kind:*` matcher every other `admin:<kind>` grant goes through
/// (`kubeclaw_policy::resource::matches_pattern`) -- no per-kind code
/// exists for this route to special-case.
#[tokio::test]
async fn audit_authz_requires_admin_audit_not_a_different_kind_and_admin_star_covers_it() {
    let (pool, _c) = test_pool().await;
    let wrong = seed_local_user(&pool, "audit-wrong-kind", "correct-horse-battery-7").await;
    grant(&pool, &wrong, "admin", "admin:quota").await;
    let star = seed_local_user(&pool, "audit-star-admin", "correct-horse-battery-8").await;
    grant(&pool, &star, "admin", "admin:*").await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();

    let wrong_token = login(&client, addr, "audit-wrong-kind", "correct-horse-battery-7").await;
    let refused = get_audit(&client, addr, &wrong_token, "").await;
    assert_eq!(refused.status(), reqwest::StatusCode::FORBIDDEN);

    // Positive control 1: the exact grant.
    grant(&pool, &wrong, "admin", "admin:audit").await;
    let right_token = login(&client, addr, "audit-wrong-kind", "correct-horse-battery-7").await;
    let allowed = get_audit(&client, addr, &right_token, "").await;
    assert_eq!(allowed.status(), reqwest::StatusCode::OK);

    // Positive control 2: the bootstrap admin:* wildcard.
    let star_token = login(&client, addr, "audit-star-admin", "correct-horse-battery-8").await;
    let star_allowed = get_audit(&client, addr, &star_token, "").await;
    assert_eq!(star_allowed.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn audit_authz_exposes_via_through_the_route_null_for_plain_rows() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "audit-admin-via", "correct-horse-battery-1").await;
    grant(&pool, &admin, "admin", "admin:audit").await;
    let alice = seed_local_user(&pool, "audit-alice-via", "correct-horse-battery-2").await;
    kubeclaw_store::audit::write_gateway_refusal(
        &pool,
        alice.0,
        "tool:echo",
        "llm:messages",
        "not_declared",
        None,
    )
    .await
    .unwrap();
    authorize(&pool, alice, Verb::Invoke, "tool:web_search").await; // a plain row, no via
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "audit-admin-via", "correct-horse-battery-1").await;
    let rows: Value = get_audit(&client, addr, &token, "?user=audit-alice-via")
        .await
        .json()
        .await
        .unwrap();
    let rows = rows["items"].as_array().unwrap();
    let via_of = |resource: &str| {
        rows.iter()
            .find(|r| r["resource"] == resource)
            .map(|r| r["via"].clone())
    };
    assert_eq!(via_of("llm:messages"), Some(serde_json::json!("tool:echo")));
    assert_eq!(
        via_of("tool:web_search"),
        Some(Value::Null),
        "positive control: plain rows serialise via as null"
    );
}

/// Tool-call rationale (docs/specs/2026-11-21-v2-tool-call-rationale.md D10): the engine's audit row stores the request's
/// rationale, `GET /admin/audit/authz` returns it as a string, and a row without one reads back `null` (key present). The
/// rationale never changes the decision.
#[tokio::test]
async fn audit_authz_exposes_the_rationale_string_or_null() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "audit-admin-why", "correct-horse-battery-1").await;
    grant(&pool, &admin, "admin", "admin:audit").await;
    let alice = seed_local_user(&pool, "audit-alice-why", "correct-horse-battery-2").await;
    grant(&pool, &alice, "invoke", "tool:echo").await;
    let engine = SqlPolicyEngine::new(pool.clone());
    let ask = |resource: &str, rationale: Option<&str>| AuthzRequest {
        principal: alice,
        verb: Verb::Invoke,
        resource: ResourceRef(resource.to_string()),
        channel: None,
        via: None,
        rationale: rationale.map(str::to_string),
        agent_run: None,
    };
    // Same decision with and without a rationale; a denied call keeps its rationale too.
    assert_eq!(engine.authorize(&ask("tool:echo", Some("to echo it"))).await.unwrap(), Decision::Allow);
    assert_eq!(engine.authorize(&ask("tool:echo", None)).await.unwrap(), Decision::Allow);
    assert!(matches!(
        engine.authorize(&ask("tool:nope", Some("because"))).await.unwrap(),
        Decision::Deny { .. }
    ));
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "audit-admin-why", "correct-horse-battery-1").await;
    let rows: Value = get_audit(&client, addr, &token, "?user=audit-alice-why").await.json().await.unwrap();
    let rows = rows["items"].as_array().unwrap();
    let mut got: Vec<(String, Value)> =
        rows.iter().map(|r| (r["resource"].as_str().unwrap().to_string(), r["rationale"].clone())).collect();
    got.sort_by_key(|(r, v)| (r.clone(), v.to_string()));
    assert_eq!(
        got,
        vec![
            ("tool:echo".to_string(), serde_json::json!("to echo it")),
            ("tool:echo".to_string(), Value::Null),
            ("tool:nope".to_string(), serde_json::json!("because")),
        ]
    );
    assert!(rows.iter().all(|r| r.as_object().unwrap().contains_key("rationale")), "the key is always present");
}

/// Subagents Q20: the engine's audit row stores the request's `agent_run`, `GET /admin/audit/authz` returns it as
/// `agent_run_id` (string), and a row without one reads back `null` (key always present). It never changes the decision.
#[tokio::test]
async fn audit_authz_exposes_the_agent_run_id_string_or_null() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "audit-admin-run", "correct-horse-battery-1").await;
    grant(&pool, &admin, "admin", "admin:audit").await;
    let alice = seed_local_user(&pool, "audit-alice-run", "correct-horse-battery-2").await;
    grant(&pool, &alice, "invoke", "tool:echo").await;
    let engine = SqlPolicyEngine::new(pool.clone());
    let run = uuid::Uuid::new_v4();
    let ask = |resource: &str, agent_run: Option<uuid::Uuid>| AuthzRequest {
        principal: alice,
        verb: Verb::Invoke,
        resource: ResourceRef(resource.to_string()),
        channel: None,
        via: None,
        rationale: None,
        agent_run,
    };
    assert_eq!(engine.authorize(&ask("tool:echo", Some(run))).await.unwrap(), Decision::Allow);
    assert_eq!(engine.authorize(&ask("tool:echo", None)).await.unwrap(), Decision::Allow);
    assert!(matches!(engine.authorize(&ask("tool:nope", Some(run))).await.unwrap(), Decision::Deny { .. }));
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "audit-admin-run", "correct-horse-battery-1").await;
    let rows: Value = get_audit(&client, addr, &token, "?user=audit-alice-run").await.json().await.unwrap();
    let rows = rows["items"].as_array().unwrap();
    let mut got: Vec<(String, Value)> =
        rows.iter().map(|r| (r["resource"].as_str().unwrap().to_string(), r["agent_run_id"].clone())).collect();
    got.sort_by_key(|(r, v)| (r.clone(), v.to_string()));
    assert_eq!(
        got,
        vec![
            ("tool:echo".to_string(), serde_json::json!(run.to_string())),
            ("tool:echo".to_string(), Value::Null),
            ("tool:nope".to_string(), serde_json::json!(run.to_string())),
        ]
    );
    assert!(rows.iter().all(|r| r.as_object().unwrap().contains_key("agent_run_id")), "the key is always present");
}
