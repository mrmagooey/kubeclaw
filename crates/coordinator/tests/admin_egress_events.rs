//! `GET /admin/egress-events` (docs/specs/2026-12-09-v2-egress-visibility.md V7): grant `admin:audit`, filters, keyset cursor, strict query.
//! Fixture helpers are copied from `admin_audit.rs` (each file under `tests/` is its own crate).

use kubeclaw_broker::{Catalog, KeyRing};
use kubeclaw_coordinator::{admin_router, AdminState, ConnectionRegistry, LocalAuthenticator};
use kubeclaw_policy::SqlPolicyEngine;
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

async fn get(
    client: &reqwest::Client,
    addr: std::net::SocketAddr,
    token: &str,
    query: &str,
) -> reqwest::Response {
    client
        .get(format!("http://{addr}/admin/egress-events{query}"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
}

#[allow(clippy::too_many_arguments)]
async fn seed(
    pool: &PgPool,
    scope: &str,
    dest: &str,
    reason: &str,
    principal: Option<Uuid>,
    turn: Option<&str>,
    tool: Option<&str>,
    last_seen_ago_days: i32,
) {
    sqlx::query(
        "INSERT INTO egress_event (source, scope, entry, dest, reason, principal, turn_id, tool, count, first_seen, last_seen) \
         VALUES ('broker', $1, 'web', $2, $3, $4, $5, $6, 3, now() - make_interval(days => $7 + 1), now() - make_interval(days => $7))",
    )
    .bind(scope)
    .bind(dest)
    .bind(reason)
    .bind(principal)
    .bind(turn)
    .bind(tool)
    .bind(last_seen_ago_days)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn admin_lists_egress_events_with_filters_and_cursor() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "eg-admin", "correct-horse-battery-1").await;
    grant(&pool, &admin, "read", "admin:audit").await;
    let alice = seed_local_user(&pool, "eg-alice", "correct-horse-battery-2").await;
    seed(
        &pool,
        "turn:t1",
        "a.example:443",
        "deny_list",
        Some(alice.0),
        Some("t1"),
        Some("fetch"),
        5,
    )
    .await;
    seed(
        &pool,
        "turn:t1",
        "b.example:443",
        "dns_failed",
        Some(alice.0),
        Some("t1"),
        Some("fetch"),
        3,
    )
    .await;
    seed(
        &pool,
        "principal:x",
        "c.example:80",
        "dial_failed",
        Some(alice.0),
        None,
        None,
        1,
    )
    .await;
    seed(
        &pool,
        "unattributed",
        "d.example:443",
        "deny_list",
        None,
        None,
        None,
        0,
    )
    .await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "eg-admin", "correct-horse-battery-1").await;

    let r = get(&client, addr, &token, "").await;
    assert_eq!(r.status(), reqwest::StatusCode::OK);
    let all: Value = r.json().await.unwrap();
    let items = all["items"].as_array().unwrap();
    let dests: Vec<&str> = items.iter().map(|i| i["dest"].as_str().unwrap()).collect();
    assert_eq!(
        dests,
        [
            "d.example:443",
            "c.example:80",
            "b.example:443",
            "a.example:443"
        ],
        "newest id first, the unattributed row included"
    );
    let first = &items[3];
    for key in [
        "id",
        "source",
        "entry",
        "dest",
        "reason",
        "workload",
        "user",
        "job_id",
        "turn_id",
        "call_id",
        "tool",
        "task_id",
        "agent_run_id",
        "count",
        "first_seen",
        "last_seen",
        "scope",
    ] {
        assert!(
            first.get(key).is_some(),
            "key {key} is always present: {first}"
        );
    }
    assert_eq!(
        (
            first["count"].as_i64(),
            first["user"]["username"].as_str(),
            first["tool"].as_str()
        ),
        (Some(3), Some("eg-alice"), Some("fetch"))
    );
    assert!(items[0]["user"].is_null(), "unattributed: no user");

    let names = |q: &str| {
        let (client, token) = (client.clone(), token.clone());
        let q = q.to_string();
        async move {
            let r = get(&client, addr, &token, &q).await;
            assert_eq!(r.status(), reqwest::StatusCode::OK, "{q}");
            let v: Value = r.json().await.unwrap();
            v["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| i["dest"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(names("?user=eg-alice").await.len(), 3, "by username");
    assert_eq!(
        names(&format!("?user={}", alice.0)).await.len(),
        3,
        "by user id"
    );
    assert_eq!(names("?turn=t1").await, ["b.example:443", "a.example:443"]);
    assert_eq!(names("?tool=fetch").await.len(), 2);
    assert_eq!(
        names("?reason=deny_list").await,
        ["d.example:443", "a.example:443"]
    );
    assert_eq!(names("?source=broker").await.len(), 4);
    assert!(names("?source=cni").await.is_empty());
    let since = (chrono::Utc::now() - chrono::Duration::days(2))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    assert_eq!(
        names(&format!("?since={since}")).await,
        ["d.example:443", "c.example:80"],
        "last_seen at or after since"
    );

    // Keyset cursor: two pages of two, no overlap.
    let p1: Value = get(&client, addr, &token, "?limit=2")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(p1["items"].as_array().unwrap().len(), 2);
    let cursor = p1["next_cursor"].as_str().expect("a next page").to_string();
    let p2: Value = get(&client, addr, &token, &format!("?limit=2&cursor={cursor}"))
        .await
        .json()
        .await
        .unwrap();
    let d2: Vec<&str> = p2["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["dest"].as_str().unwrap())
        .collect();
    assert_eq!(d2, ["b.example:443", "a.example:443"]);
    assert!(p2["next_cursor"].is_null());

    // Strict query and filter validation.
    for (q, code) in [
        ("?bogus=1", "unknown_parameter"),
        ("?reason=nope", "invalid_reason"),
        ("?source=nope", "invalid_source"),
        ("?since=yesterday", "invalid_since"),
    ] {
        let r = get(&client, addr, &token, q).await;
        assert_eq!(r.status(), reqwest::StatusCode::BAD_REQUEST, "{q}");
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["code"], code, "{q}: {v}");
    }
    assert_eq!(
        get(&client, addr, &token, "?user=nobody").await.status(),
        reqwest::StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn non_admin_is_refused() {
    let (pool, _c) = test_pool().await;
    let bob = seed_local_user(&pool, "eg-bob", "correct-horse-battery-3").await;
    // Holding other admin grants is no help: only `admin:audit` opens the route.
    grant(&pool, &bob, "admin", "admin:users").await;
    seed(
        &pool,
        "unattributed",
        "d.example:443",
        "deny_list",
        None,
        None,
        None,
        0,
    )
    .await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "eg-bob", "correct-horse-battery-3").await;
    let r = get(&client, addr, &token, "").await;
    assert_eq!(r.status(), reqwest::StatusCode::FORBIDDEN);
    let body = r.text().await.unwrap();
    assert!(
        !body.contains("d.example"),
        "no row content in the refusal: {body}"
    );
    let r = client
        .get(format!("http://{addr}/admin/egress-events"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), reqwest::StatusCode::UNAUTHORIZED);
}
