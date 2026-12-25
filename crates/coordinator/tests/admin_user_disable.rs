//! S3-T4 gap closure: user disable/enable, enforced on every authentication
//! and authorization path.
//!
//! `crates/policy/tests/disable.rs` covers the `PolicyEngine::authorize`
//! chokepoint itself (grant-level deny/allow). This file covers everything
//! layered on top of it that the brief calls out by name: local login
//! refusal, an existing admin session dying on disable, the disable/enable
//! admin routes' own guards (self, dominance, last-admin lockout,
//! idempotency), and a channel turn being refused before the LLM is ever
//! called.
//!
//! Fixture helpers are copied from `tests/admin_users.rs`/`tests/
//! turn_loop.rs`, per this crate's own stated convention: each file under
//! `tests/` compiles as its own crate, so there is no shared `tests/
//! support` module.

use kubeclaw_broker::{Catalog, KeyRing};
use kubeclaw_coordinator::ids::TurnId;
use kubeclaw_coordinator::jobs::FakeJobRunner;
use kubeclaw_coordinator::llm::FakeLlm;
use kubeclaw_coordinator::quota::ANONYMOUS_DENIED_MESSAGE;
use kubeclaw_coordinator::turn::{
    run_turn, OutboundSink, PrincipalDisabled, TurnContext, TurnDeps,
};
use kubeclaw_coordinator::{
    admin_router, AdminState, ConnectionRegistry, FakeCapability, LocalAuthenticator, RouteOutcome,
};
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

// -- fixture helpers --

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

async fn status_of(pool: &PgPool, username: &str) -> String {
    sqlx::query_scalar(r#"SELECT status FROM "user" WHERE username = $1"#)
        .bind(username)
        .fetch_one(pool)
        .await
        .unwrap()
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

async fn disable(
    client: &reqwest::Client,
    addr: std::net::SocketAddr,
    token: &str,
    username: &str,
) -> reqwest::Response {
    client
        .post(format!("http://{addr}/admin/users/{username}/disable"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
}

async fn enable(
    client: &reqwest::Client,
    addr: std::net::SocketAddr,
    token: &str,
    username: &str,
) -> reqwest::Response {
    client
        .post(format!("http://{addr}/admin/users/{username}/enable"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
}

// -- end fixture helpers --

/// Local login refusal (S3-T4 design decision 2): a correct password for a
/// disabled account is refused with the SAME response shape (status code,
/// empty body) as a wrong password for an active one -- proving there is no
/// enumeration oracle on the wire. Positive control: the account logs in
/// fine before it is disabled, and a DIFFERENT, still-active account with a
/// deliberately wrong password gets the identical refusal shape.
#[tokio::test]
async fn local_login_is_refused_for_a_disabled_account_identically_to_a_wrong_password() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "disable-login-admin", "correct-horse-battery-100").await;
    grant(&pool, &admin, "admin", "admin:users").await;
    let target = seed_local_user(&pool, "disable-login-target", "correct-horse-battery-101").await;
    let _ = target;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();

    // Positive control: logs in fine while active.
    let auth_before = client
        .post(format!("http://{addr}/v1/session"))
        .json(&json!({"type": "local", "username": "disable-login-target", "password": "correct-horse-battery-101"}))
        .send()
        .await
        .unwrap();
    assert_eq!(auth_before.status(), reqwest::StatusCode::CREATED);

    let admin_token = login(
        &client,
        addr,
        "disable-login-admin",
        "correct-horse-battery-100",
    )
    .await;
    let disabled = disable(&client, addr, &admin_token, "disable-login-target").await;
    assert_eq!(disabled.status(), reqwest::StatusCode::OK);

    let auth_after = client
        .post(format!("http://{addr}/v1/session"))
        .json(&json!({"type": "local", "username": "disable-login-target", "password": "correct-horse-battery-101"}))
        .send()
        .await
        .unwrap();
    let wrong_password = client
        .post(format!("http://{addr}/v1/session"))
        .json(&json!({"type": "local", "username": "disable-login-target", "password": "totally-wrong-password"}))
        .send()
        .await
        .unwrap();

    assert_eq!(auth_after.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(auth_after.status(), wrong_password.status());
    let (body_after, body_wrong) = (
        auth_after.text().await.unwrap(),
        wrong_password.text().await.unwrap(),
    );
    assert_eq!(
        body_after, body_wrong,
        "a correct password on a disabled account must be indistinguishable from a wrong one"
    );
}

/// Existing sessions (S3-T4 design decision 3): a bearer token issued
/// before its principal was disabled stops working immediately, not on its
/// own TTL. Positive control: the same token works before the disable.
#[tokio::test]
async fn an_existing_admin_session_is_rejected_the_instant_its_principal_is_disabled() {
    let (pool, _c) = test_pool().await;
    let root = seed_local_user(&pool, "session-root", "correct-horse-battery-102").await;
    grant(&pool, &root, "admin", "admin:*").await;
    let _victim = seed_local_user(&pool, "session-victim", "correct-horse-battery-103").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();

    let victim_token = login(&client, addr, "session-victim", "correct-horse-battery-103").await;

    // Positive control: the session works before the disable.
    let before = client
        .get(format!("http://{addr}/v1/session"))
        .bearer_auth(&victim_token)
        .send()
        .await
        .unwrap();
    assert_eq!(before.status(), reqwest::StatusCode::OK);

    let root_token = login(&client, addr, "session-root", "correct-horse-battery-102").await;
    let disabled = disable(&client, addr, &root_token, "session-victim").await;
    assert_eq!(disabled.status(), reqwest::StatusCode::OK);

    let after = client
        .get(format!("http://{addr}/v1/session"))
        .bearer_auth(&victim_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        after.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "a session belonging to a now-disabled principal must stop working immediately"
    );
}

/// (S3-T4 fix round 2, code-quality review "Important" finding) Re-enabling
/// a principal must NOT resurrect a session issued before they were
/// disabled -- a session is a GATE the status check above already closes,
/// but closing it is not the same as revoking it, and a bare status check
/// alone would let the exact same pre-disable token start working again
/// the instant the principal is re-enabled, with no re-authentication at
/// all. `"user".status_changed_at` (migration `0022_user_status_changed_at
/// .sql`) closes this: it moves forward on every status transition, disable
/// AND enable, so a session's `issued_at` (captured once, at login) is
/// always older than it after ANY subsequent transition, not just the
/// disabling one.
///
/// Three-part sequence, one continuous test so the SAME token is what's
/// checked throughout: disable -> old token rejected (already covered
/// above, re-asserted here for the full before/after story); enable -> the
/// SAME old token is STILL rejected (the resurrection case this finding is
/// about); a FRESH login after enable works (positive control -- enabling
/// the principal at all is not broken, only the stale token stays dead).
#[tokio::test]
async fn reenabling_a_principal_does_not_resurrect_a_session_issued_before_the_disable() {
    let (pool, _c) = test_pool().await;
    let root = seed_local_user(&pool, "resurrect-root", "correct-horse-battery-120").await;
    grant(&pool, &root, "admin", "admin:*").await;
    let _victim = seed_local_user(&pool, "resurrect-victim", "correct-horse-battery-121").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let root_token = login(&client, addr, "resurrect-root", "correct-horse-battery-120").await;

    let old_token = login(
        &client,
        addr,
        "resurrect-victim",
        "correct-horse-battery-121",
    )
    .await;

    let whoami = |token: String| {
        let client = client.clone();
        async move {
            client
                .get(format!("http://{addr}/v1/session"))
                .bearer_auth(&token)
                .send()
                .await
                .unwrap()
        }
    };

    assert_eq!(
        whoami(old_token.clone()).await.status(),
        reqwest::StatusCode::OK,
        "control: the token works before any disable"
    );

    let d = disable(&client, addr, &root_token, "resurrect-victim").await;
    assert_eq!(d.status(), reqwest::StatusCode::OK);
    assert_eq!(
        whoami(old_token.clone()).await.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "the old token must be rejected once disabled"
    );

    let e = enable(&client, addr, &root_token, "resurrect-victim").await;
    assert_eq!(e.status(), reqwest::StatusCode::OK);
    assert_eq!(
        whoami(old_token.clone()).await.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "the SAME pre-disable token must still be rejected after re-enable -- re-enabling must \
         never resurrect a session issued before the disable"
    );

    // Positive control: a FRESH login, issued after the enable, works.
    let new_token = login(
        &client,
        addr,
        "resurrect-victim",
        "correct-horse-battery-121",
    )
    .await;
    assert_ne!(
        new_token, old_token,
        "control: the fresh login must actually be a different token"
    );
    assert_eq!(
        whoami(new_token).await.status(),
        reqwest::StatusCode::OK,
        "a freshly issued token, issued after the enable, must work"
    );
}

/// Guard (a): an actor can never disable (or enable) their own account
/// through this route, even a superuser -- self-lockout is refused
/// unconditionally, not via the dominance guard (which a self-check would
/// trivially pass).
#[tokio::test]
async fn disable_route_refuses_acting_on_your_own_account() {
    let (pool, _c) = test_pool().await;
    let root = seed_local_user(&pool, "self-disable-root", "correct-horse-battery-104").await;
    grant(&pool, &root, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(
        &client,
        addr,
        "self-disable-root",
        "correct-horse-battery-104",
    )
    .await;

    let resp = disable(&client, addr, &token, "self-disable-root").await;
    assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["code"], "cannot_disable_self");
    assert_eq!(body["message"], "cannot disable your own account");
    let resp = enable(&client, addr, &token, "self-disable-root").await;
    assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["code"], "cannot_enable_self");
    assert_eq!(body["message"], "cannot enable your own account");
    assert_eq!(status_of(&pool, "self-disable-root").await, "active");
}

/// Guard (b), A10: a narrow admin (`admin:users` only) cannot disable a
/// broader one (`admin:*`) -- 403, status unchanged. Positive control: the
/// same narrow admin CAN disable a user they do dominate (zero grants).
/// Mutation that must make this fail: delete the `not_dominated` check from
/// `set_user_status_route`.
#[tokio::test]
async fn disable_route_refuses_a_narrow_admin_disabling_a_broader_one_but_allows_a_dominated_target(
) {
    let (pool, _c) = test_pool().await;
    let broad = seed_local_user(&pool, "escalation-broad-admin", "correct-horse-battery-105").await;
    grant(&pool, &broad, "admin", "admin:*").await;
    let narrow = seed_local_user(
        &pool,
        "escalation-narrow-admin",
        "correct-horse-battery-106",
    )
    .await;
    grant(&pool, &narrow, "admin", "admin:users").await;
    let _plain = seed_local_user(&pool, "escalation-plain-user", "correct-horse-battery-107").await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let narrow_token = login(
        &client,
        addr,
        "escalation-narrow-admin",
        "correct-horse-battery-106",
    )
    .await;

    let refused = disable(&client, addr, &narrow_token, "escalation-broad-admin").await;
    assert_eq!(refused.status(), reqwest::StatusCode::FORBIDDEN);
    let body = refused.text().await.unwrap();
    assert!(
        body.contains("admin") && body.contains("admin:*"),
        "403 body must name the specific uncovered grant: {body}"
    );
    assert_eq!(status_of(&pool, "escalation-broad-admin").await, "active");

    // Positive control: the same narrow admin CAN disable a dominated
    // (zero-grant) user.
    let allowed = disable(&client, addr, &narrow_token, "escalation-plain-user").await;
    assert_eq!(allowed.status(), reqwest::StatusCode::OK);
    assert_eq!(status_of(&pool, "escalation-plain-user").await, "disabled");
}

/// Guard (b), A10, the OTHER direction -- fix round 1 (spec-compliance
/// review finding): a narrow admin (`admin:users` only) cannot RE-ENABLE a
/// broader, currently-disabled admin (`admin:*`) either -- 403, status
/// stays `disabled`. This is the exact scenario the report's "Deviation
/// from the brief" section names as the whole reason `authorize()` is
/// gated instead of zeroing `effective_grants`: if the dominance check
/// here used a status-zeroed grant set, a narrow admin could re-enable a
/// disabled superadmin with no dominance check at all (the "disabled"
/// target would show zero grants, trivially "dominated"). Positive
/// control: the same narrow admin CAN re-enable a dominated (disabled,
/// zero-grant) target. Mutation that must make this fail: delete the
/// `not_dominated` check from `set_user_status_route` (same guard,
/// same code path, both directions -- see this file's mutation-check
/// command for the disable direction above, which exercises this
/// identical guard).
#[tokio::test]
async fn enable_route_refuses_a_narrow_admin_reenabling_a_broader_disabled_admin_but_allows_a_dominated_target(
) {
    let (pool, _c) = test_pool().await;
    // A SECOND broad admin does the disabling, so the target ends up
    // disabled without ever tripping the self-action guard or the
    // last-active-admin lockout (broad2 remains active and admin:* the
    // whole time).
    let broad = seed_local_user(&pool, "reenable-broad-admin", "correct-horse-battery-116").await;
    grant(&pool, &broad, "admin", "admin:*").await;
    let broad2 =
        seed_local_user(&pool, "reenable-broad-admin-2", "correct-horse-battery-117").await;
    grant(&pool, &broad2, "admin", "admin:*").await;
    let narrow = seed_local_user(&pool, "reenable-narrow-admin", "correct-horse-battery-118").await;
    grant(&pool, &narrow, "admin", "admin:users").await;
    let plain_disabled =
        seed_local_user(&pool, "reenable-plain-user", "correct-horse-battery-119").await;
    let _ = plain_disabled;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let broad2_token = login(
        &client,
        addr,
        "reenable-broad-admin-2",
        "correct-horse-battery-117",
    )
    .await;

    // Disable both targets via broad2 (a dominating actor), before the
    // narrow admin ever gets involved.
    let d1 = disable(&client, addr, &broad2_token, "reenable-broad-admin").await;
    assert_eq!(d1.status(), reqwest::StatusCode::OK);
    let d2 = disable(&client, addr, &broad2_token, "reenable-plain-user").await;
    assert_eq!(d2.status(), reqwest::StatusCode::OK);
    assert_eq!(status_of(&pool, "reenable-broad-admin").await, "disabled");
    assert_eq!(status_of(&pool, "reenable-plain-user").await, "disabled");

    let narrow_token = login(
        &client,
        addr,
        "reenable-narrow-admin",
        "correct-horse-battery-118",
    )
    .await;

    // The assertion under test: the narrow admin cannot re-enable the
    // disabled BROAD admin.
    let refused = enable(&client, addr, &narrow_token, "reenable-broad-admin").await;
    assert_eq!(refused.status(), reqwest::StatusCode::FORBIDDEN);
    let body = refused.text().await.unwrap();
    assert!(
        body.contains("admin") && body.contains("admin:*"),
        "403 body must name the specific uncovered grant: {body}"
    );
    assert_eq!(
        status_of(&pool, "reenable-broad-admin").await,
        "disabled",
        "a refused enable must leave the target disabled"
    );

    // Positive control: the same narrow admin CAN re-enable a dominated
    // (disabled, zero-grant) target.
    let allowed = enable(&client, addr, &narrow_token, "reenable-plain-user").await;
    assert_eq!(allowed.status(), reqwest::StatusCode::OK);
    assert_eq!(status_of(&pool, "reenable-plain-user").await, "active");
}

/// Guard (c), exercised directly at the store layer
/// (`kubeclaw_store::rbac::set_user_status`): disabling the LAST active
/// user holding `admin:*` is refused (`LastActiveAdminLockout`), status
/// unchanged. Positive control: with a second admin:* holder present, the
/// same call succeeds.
///
/// Not exercised through the HTTP route here: guard (a) (self-disable
/// refused, tested above) and guard (b) (dominating an `admin:*`-holding
/// target requires the actor to ALSO hold `admin:*`, per `kubeclaw_policy`'s
/// `SUPERUSER` containment rule) together mean that whenever a route call
/// legitimately reaches this guard, the actor is a DIFFERENT, still-active
/// admin:* holder -- so "at least one other active holder remains" is
/// always true and this guard can never actually fire through a single,
/// honest, sequential route call. It is a real guard, not dead code: it
/// protects a direct store-level caller (this test; a future migration or
/// bootstrap script) and closes the genuine race `set_user_status`'s own
/// doc comment describes (two DIFFERENT admin:* holders disabling each
/// other at once, via two different `user:<username>` locks -- serialized
/// against each other only by this guard's own fixed
/// `admin-lockout-guard` advisory lock).
#[tokio::test]
async fn set_user_status_refuses_disabling_the_last_active_admin_holder() {
    let (pool, _c) = test_pool().await;
    let solo = seed_local_user(&pool, "store-lockout-solo", "correct-horse-battery-108").await;
    grant(&pool, &solo, "admin", "admin:*").await;

    let refused = kubeclaw_store::rbac::set_user_status(&pool, "store-lockout-solo", false).await;
    assert!(
        refused
            .as_ref()
            .err()
            .and_then(|e| e.downcast_ref::<kubeclaw_store::rbac::LastActiveAdminLockout>())
            .is_some(),
        "disabling the sole active admin:* holder must be refused: {refused:?}"
    );
    assert_eq!(status_of(&pool, "store-lockout-solo").await, "active");

    // Positive control: with a SECOND admin:* holder present, the same
    // call succeeds.
    let second = seed_local_user(&pool, "store-lockout-second", "correct-horse-battery-109").await;
    grant(&pool, &second, "admin", "admin:*").await;
    let allowed = kubeclaw_store::rbac::set_user_status(&pool, "store-lockout-solo", false).await;
    assert!(allowed.is_ok(), "{allowed:?}");
    assert_eq!(status_of(&pool, "store-lockout-solo").await, "disabled");
}

/// Companion to the store-level test above: disabling a user who does NOT
/// hold `admin:*` must never trip the lockout guard, even in an install
/// with zero `admin:*` holders at all (the actor here holds only
/// `admin:users`) -- the guard's own doc comment fix (an earlier version
/// checked this unconditionally, refusing every disable whenever no
/// admin:* holder existed).
#[tokio::test]
async fn disable_route_never_trips_the_admin_lockout_guard_for_a_non_admin_target() {
    let (pool, _c) = test_pool().await;
    let actor = seed_local_user(&pool, "no-admin-star-actor", "correct-horse-battery-110").await;
    grant(&pool, &actor, "admin", "admin:users").await;
    let _target = seed_local_user(&pool, "no-admin-star-target", "correct-horse-battery-111").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(
        &client,
        addr,
        "no-admin-star-actor",
        "correct-horse-battery-110",
    )
    .await;

    let resp = disable(&client, addr, &token, "no-admin-star-target").await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert_eq!(status_of(&pool, "no-admin-star-target").await, "disabled");
}

/// Idempotency (S3-T4 brief): disabling an already-disabled user, or
/// enabling an already-active one, is a no-op 200, not an error -- disable/
/// enable are desired-state verbs. Full round trip: disable, disable again
/// (no-op), enable, enable again (no-op).
#[tokio::test]
async fn disable_and_enable_are_idempotent_and_round_trip() {
    let (pool, _c) = test_pool().await;
    let root = seed_local_user(&pool, "roundtrip-root", "correct-horse-battery-111").await;
    grant(&pool, &root, "admin", "admin:*").await;
    let _target = seed_local_user(&pool, "roundtrip-target", "correct-horse-battery-112").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "roundtrip-root", "correct-horse-battery-111").await;

    let d1 = disable(&client, addr, &token, "roundtrip-target").await;
    assert_eq!(d1.status(), reqwest::StatusCode::OK);
    assert_eq!(status_of(&pool, "roundtrip-target").await, "disabled");

    let d2 = disable(&client, addr, &token, "roundtrip-target").await;
    assert_eq!(
        d2.status(),
        reqwest::StatusCode::OK,
        "disabling an already-disabled user must be a no-op, not an error"
    );
    assert_eq!(status_of(&pool, "roundtrip-target").await, "disabled");

    let e1 = enable(&client, addr, &token, "roundtrip-target").await;
    assert_eq!(e1.status(), reqwest::StatusCode::OK);
    assert_eq!(status_of(&pool, "roundtrip-target").await, "active");

    let e2 = enable(&client, addr, &token, "roundtrip-target").await;
    assert_eq!(
        e2.status(),
        reqwest::StatusCode::OK,
        "enabling an already-active user must be a no-op, not an error"
    );
    assert_eq!(status_of(&pool, "roundtrip-target").await, "active");
}

/// Unknown username: 404 on both routes.
#[tokio::test]
async fn disable_and_enable_on_an_unknown_username_are_404() {
    let (pool, _c) = test_pool().await;
    let root = seed_local_user(&pool, "notfound-root", "correct-horse-battery-113").await;
    grant(&pool, &root, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "notfound-root", "correct-horse-battery-113").await;

    let d = disable(&client, addr, &token, "does-not-exist").await;
    assert_eq!(d.status(), reqwest::StatusCode::NOT_FOUND);
    let e = enable(&client, addr, &token, "does-not-exist").await;
    assert_eq!(e.status(), reqwest::StatusCode::NOT_FOUND);
}

// -- channel-turn refusal (S3-T4 design decision 4) --

#[derive(Default)]
struct RecordingSink {
    ended: Mutex<Option<(String, Option<String>)>>,
}

#[async_trait::async_trait]
impl OutboundSink for RecordingSink {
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
        text: &str,
        error: Option<String>,
        _rich: kubeclaw_coordinator::turn::OutboundRich,
    ) -> anyhow::Result<RouteOutcome> {
        *self.ended.lock().unwrap() = Some((text.to_string(), error));
        Ok(RouteOutcome::Delivered)
    }
}

async fn insert_channel(pool: &PgPool, id: &str) {
    let ty = format!("{id}-type");
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ($1, $2, 'brokered', 'none', '{}'::jsonb)",
    )
    .bind(&ty)
    .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
    .execute(pool)
    .await
    .expect("insert channel_manifest");
    sqlx::query(
        "INSERT INTO channel_instance (id, type, config, credential_ref) \
         VALUES ($1, $2, '{}'::jsonb, NULL)",
    )
    .bind(id)
    .bind(&ty)
    .execute(pool)
    .await
    .expect("insert channel_instance");
}

fn turn_deps(pool: PgPool, llm: FakeLlm, sink: Arc<RecordingSink>) -> TurnDeps {
    TurnDeps {
        services: Default::default(),
        usage: Default::default(),
        egress_tag_grace: Default::default(),
        background: std::sync::Arc::new(
            kubeclaw_coordinator::task::background::BackgroundJobs::new(
                kubeclaw_coordinator::config::BackgroundConfig::default(),
            ),
        ),
        pool: pool.clone(),
        policy: Arc::new(SqlPolicyEngine::new(pool)),
        llm: Arc::new(llm),
        jobs: Arc::new(FakeJobRunner::new(HashMap::new())),
        outbound: sink,
        builtins: vec![],
        capabilities: Arc::new(FakeCapability::new(vec![], HashMap::new())),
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
    }
}

/// (S3-T4 design decision 4) A disabled principal's channel turn is
/// refused with the exact `quota::ANONYMOUS_DENIED_MESSAGE` "not permitted"
/// text and NEVER reaches the LLM -- `FakeLlm::scripted(vec![])` panics if
/// `complete` is ever called, so a bug that let the turn proceed would fail
/// this test loudly rather than silently. Positive control, in the same
/// test: re-enabling the same principal lets their NEXT turn reach the LLM
/// and get a real reply.
#[tokio::test]
async fn a_disabled_principals_turn_is_refused_not_permitted_and_never_reaches_the_llm() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-disable").await;
    let alice_id = Uuid::new_v4();
    sqlx::query(r#"INSERT INTO "user" (id, username, status) VALUES ($1, $2, 'active')"#)
        .bind(alice_id)
        .bind("turn-disable-alice")
        .execute(&pool)
        .await
        .expect("insert user");
    let alice = PrincipalId(alice_id);

    let conv = load_or_create_conversation(&pool, "chan-disable", "thread-1")
        .await
        .expect("load_or_create");

    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(alice_id)
        .execute(&pool)
        .await
        .expect("disable alice");

    // Never actually called -- see this test's own doc comment.
    let sink = Arc::new(RecordingSink::default());
    let deps = turn_deps(pool.clone(), FakeLlm::scripted(vec![]), sink.clone());
    let ctx = TurnContext {
        started_via: None,
        kind: kubeclaw_coordinator::turn::TurnKind::Inbound,
        native_identity: None,
        native_message_id: None,
        origin: Default::default(),
        conversation: conv,
        principal: alice,
        channel_instance: "chan-disable".to_string(),
        conversation_ref: "thread-1".to_string(),
        turn_id: TurnId("t-disabled-1".to_string()),
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        run_turn(&deps, ctx, Some("hi".to_string()), Vec::new()),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn");

    let (final_text, error) = sink
        .ended
        .lock()
        .unwrap()
        .clone()
        .expect("send_end was called");
    assert_eq!(final_text, "");
    assert_eq!(error.as_deref(), Some(ANONYMOUS_DENIED_MESSAGE));

    // `PrincipalDisabled`'s own Display must be exactly that text -- proves
    // `run_turn`'s wire rendering and the type's own text can never drift
    // apart.
    assert_eq!(PrincipalDisabled.to_string(), ANONYMOUS_DENIED_MESSAGE);

    // Positive control: re-enable, then the SAME principal's next turn
    // reaches the LLM and gets a real reply.
    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE id = $1"#)
        .bind(alice_id)
        .execute(&pool)
        .await
        .expect("re-enable alice");

    let sink2 = Arc::new(RecordingSink::default());
    let llm = FakeLlm::scripted(vec![vec![
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("hello again".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]]);
    let deps2 = turn_deps(pool.clone(), llm, sink2.clone());
    let ctx2 = TurnContext {
        started_via: None,
        kind: kubeclaw_coordinator::turn::TurnKind::Inbound,
        native_identity: None,
        native_message_id: None,
        origin: Default::default(),
        conversation: conv,
        principal: alice,
        channel_instance: "chan-disable".to_string(),
        conversation_ref: "thread-1".to_string(),
        turn_id: TurnId("t-disabled-2".to_string()),
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        run_turn(&deps2, ctx2, Some("hi again".to_string()), Vec::new()),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn");

    let (final_text2, error2) = sink2
        .ended
        .lock()
        .unwrap()
        .clone()
        .expect("send_end was called");
    assert_eq!(
        final_text2, "hello again",
        "re-enabled principal's next turn must get a real reply from the model"
    );
    assert_eq!(error2, None);
}
