//! The usage admin API (docs/specs/2026-12-01-v2-usage-budgets.md section 8): `PUT|GET /admin/usage/budgets`,
//! `GET|DELETE /admin/usage/budgets/:subject_kind/:subject/:metric/:period`, `GET /admin/usage`, `GET /admin/usage/calls`.
//! Real Postgres and the real admin router; usage rows are written through the store's `record_at`.

mod common;

use chrono::{Duration, Utc};
use common::{grant_role, http_login, insert_channel, insert_user};
use kubeclaw_broker::{Catalog, KeyRing};
use kubeclaw_coordinator::usage::{ModelPrices, UsageSettings};
use kubeclaw_coordinator::{admin_router, AdminState, ConnectionRegistry, LocalAuthenticator};
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::usage::{record_at, Row, Source};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

const PW: &str = "correct-horse-battery-22";

struct World {
    pool: PgPool,
    addr: std::net::SocketAddr,
    http: reqwest::Client,
    admin: String,
    reader: String,
    plain: String,
    alice: Uuid,
    bob: Uuid,
    _guard: kubeclaw_test_support::Guard,
}

async fn spawn(pool: &PgPool, prices: &str, models: &[&str]) -> std::net::SocketAddr {
    let state = AdminState::new(
        Arc::new(LocalAuthenticator::new(pool.clone())),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        pool.clone(),
        Arc::new(Catalog::default()),
        Arc::new(ConnectionRegistry::new()),
        KeyRing::generate("k1"),
        Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
        kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
        kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
    )
    .with_usage(Arc::new(UsageSettings {
        prices: ModelPrices::parse(prices).unwrap(),
        deployment_models: models.iter().map(|m| m.to_string()).collect(),
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = admin_router(Arc::new(state));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

async fn seed_login(pool: &PgPool, username: &str) -> Uuid {
    use argon2::password_hash::rand_core::OsRng;
    use argon2::password_hash::{PasswordHasher, SaltString};
    let salt = SaltString::generate(&mut OsRng);
    let hash = argon2::Argon2::default()
        .hash_password(PW.as_bytes(), &salt)
        .unwrap()
        .to_string();
    sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status, password_hash) VALUES ($1, 'active', $2) RETURNING id"#,
    )
    .bind(username)
    .bind(hash)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn world() -> World {
    common::shared_log_buf();
    let (pool, guard) = kubeclaw_test_support::fresh_db().await;
    let root = seed_login(&pool, "root").await;
    grant_role(&pool, "user", &root.to_string(), "admin", "admin:usage").await;
    let reader = seed_login(&pool, "reader").await;
    grant_role(&pool, "user", &reader.to_string(), "read", "admin:usage").await;
    seed_login(&pool, "plain").await;
    let alice = insert_user(&pool, "alice").await.0;
    let bob = insert_user(&pool, "bob").await.0;
    let addr = spawn(&pool, "m1=1,2,0,0", &["m1"]).await;
    World {
        admin: http_login(addr, "root", PW).await,
        reader: http_login(addr, "reader", PW).await,
        plain: http_login(addr, "plain", PW).await,
        pool,
        addr,
        http: reqwest::Client::new(),
        alice,
        bob,
        _guard: guard,
    }
}

async fn call(
    w: &World,
    method: reqwest::Method,
    path: &str,
    token: Option<&str>,
    body: Option<&Value>,
) -> (u16, Value) {
    call_at(w, w.addr, method, path, token, body).await
}

async fn call_at(
    w: &World,
    addr: std::net::SocketAddr,
    method: reqwest::Method,
    path: &str,
    token: Option<&str>,
    body: Option<&Value>,
) -> (u16, Value) {
    let mut r = w.http.request(method, format!("http://{addr}{path}"));
    // Sessions are per server (each has its own key ring): a second server needs its own login.
    let other;
    let token = match token {
        Some(_) if addr != w.addr => {
            other = http_login(addr, "root", PW).await;
            Some(other.as_str())
        }
        t => t,
    };
    if let Some(t) = token {
        r = r.bearer_auth(t);
    }
    if let Some(b) = body {
        r = r.json(b);
    }
    let resp = r.send().await.unwrap();
    let status = resp.status().as_u16();
    (status, resp.json().await.unwrap_or(Value::Null))
}

async fn put(w: &World, body: Value) -> (u16, Value) {
    call(
        w,
        reqwest::Method::PUT,
        "/admin/usage/budgets",
        Some(&w.admin),
        Some(&body),
    )
    .await
}

async fn get(w: &World, path: &str) -> (u16, Value) {
    call(w, reqwest::Method::GET, path, Some(&w.admin), None).await
}

async fn delete(w: &World, path: &str) -> (u16, Value) {
    call(w, reqwest::Method::DELETE, path, Some(&w.admin), None).await
}

#[allow(clippy::too_many_arguments)]
async fn rec(
    pool: &PgPool,
    principal: Uuid,
    channel: Option<&str>,
    source: Source,
    model: &str,
    tokens: (i64, i64, i64, i64),
    cost: Option<i64>,
    at: chrono::DateTime<Utc>,
) {
    record_at(
        pool,
        &Row {
            principal,
            channel_instance_id: channel.map(String::from),
            conversation_id: None,
            turn_id: None,
            agent_run_id: None,
            source,
            via: None,
            model: model.to_string(),
            input_tokens: tokens.0,
            cache_creation_tokens: tokens.1,
            cache_read_tokens: tokens.2,
            output_tokens: tokens.3,
            cost_microusd: cost,
        },
        Some(at),
    )
    .await
    .unwrap();
}

/// alice: a turn on `chan-a` (175 budget tokens, 0.25 USD) and an unpriced gateway call (15 tokens); bob (in group `eng`): an agent
/// run (220 tokens, 0.50 USD). A 2-day-old compaction of carol's (no budgets), for the `day` grouping.
async fn seed_usage(w: &World) {
    insert_channel(&w.pool, "chan-a").await;
    let carol = insert_user(&w.pool, "carol").await.0;
    sqlx::query(r#"INSERT INTO "group" (name) VALUES ('eng')"#)
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query(r#"INSERT INTO group_member (group_id, user_id) SELECT id, $1 FROM "group" WHERE name = 'eng'"#)
        .bind(w.bob)
        .execute(&w.pool)
        .await
        .unwrap();
    let now = Utc::now();
    rec(
        &w.pool,
        w.alice,
        Some("chan-a"),
        Source::Turn,
        "m1",
        (100, 10, 1000, 50),
        Some(250_000),
        now,
    )
    .await;
    rec(
        &w.pool,
        w.alice,
        None,
        Source::Gateway,
        "m2",
        (10, 0, 0, 5),
        None,
        now,
    )
    .await;
    rec(
        &w.pool,
        w.bob,
        None,
        Source::Agent,
        "m1",
        (200, 0, 0, 20),
        Some(500_000),
        now,
    )
    .await;
    rec(
        &w.pool,
        carol,
        None,
        Source::Compaction,
        "m1",
        (1, 1, 1, 1),
        Some(10),
        now - Duration::days(2),
    )
    .await;
}

fn tokens_put(subject: Value, period: &str, limit: i64) -> Value {
    json!({"subject": subject, "metric": "tokens", "period": period, "limit": limit})
}

#[tokio::test]
async fn authentication_and_grant_come_before_validation() {
    let w = world().await;
    let garbage = json!({"nonsense": true});
    let routes = [
        ("PUT", "/admin/usage/budgets"),
        ("GET", "/admin/usage/budgets"),
        ("GET", "/admin/usage/budgets/user/alice/tokens/day"),
        ("DELETE", "/admin/usage/budgets/user/alice/tokens/day"),
        ("GET", "/admin/usage?from_date=garbage"),
        ("GET", "/admin/usage/calls?limit=0"),
    ];
    for (m, p) in routes {
        let m = reqwest::Method::from_bytes(m.as_bytes()).unwrap();
        let body = (m == reqwest::Method::PUT).then_some(&garbage);
        let (s, _) = call(&w, m.clone(), p, None, body).await;
        assert_eq!(s, 401, "{m} {p} without a credential");
        let (s, v) = call(&w, m.clone(), p, Some(&w.plain), body).await;
        assert_eq!(s, 403, "{m} {p} without a grant: {v}");
        assert_eq!(v["required_permission"], "admin:usage", "{m} {p}");
    }
}

#[tokio::test]
async fn a_read_grant_reads_but_cannot_write() {
    let w = world().await;
    seed_usage(&w).await;
    let body = tokens_put(json!({"user": "alice"}), "day", 1000);
    assert_eq!(put(&w, body.clone()).await.0, 201);
    for p in [
        "/admin/usage/budgets",
        "/admin/usage/budgets/user/alice/tokens/day",
        "/admin/usage",
        "/admin/usage/calls",
    ] {
        let (s, v) = call(&w, reqwest::Method::GET, p, Some(&w.reader), None).await;
        assert_eq!(s, 200, "{p}: {v}");
    }
    let (s, v) = call(
        &w,
        reqwest::Method::PUT,
        "/admin/usage/budgets",
        Some(&w.reader),
        Some(&body),
    )
    .await;
    assert_eq!((s, v["required_verb"].as_str()), (403, Some("admin")));
    let (s, _) = call(
        &w,
        reqwest::Method::DELETE,
        "/admin/usage/budgets/user/alice/tokens/day",
        Some(&w.reader),
        None,
    )
    .await;
    assert_eq!(s, 403);
    assert_eq!(
        get(&w, "/admin/usage/budgets/user/alice/tokens/day")
            .await
            .0,
        200,
        "the budget survived"
    );
}

#[tokio::test]
async fn put_creates_updates_and_logs_and_names_the_subject() {
    let w = world().await;
    insert_channel(&w.pool, "chan-a").await;
    sqlx::query(r#"INSERT INTO "group" (name) VALUES ('eng')"#)
        .execute(&w.pool)
        .await
        .unwrap();
    for subject in [
        json!({"user": "alice"}),
        json!({"group": "eng"}),
        json!({"channel_instance": "chan-a"}),
    ] {
        let (s, v) = put(&w, tokens_put(subject.clone(), "month", 5000)).await;
        assert_eq!(s, 201, "{v}");
        assert_eq!(v["subject"], subject);
        assert_eq!(
            (v["metric"].as_str(), v["period"].as_str()),
            (Some("tokens"), Some("month"))
        );
        assert_eq!(
            (
                v["limit"].clone(),
                v["spent"].clone(),
                v["unpriced_calls"].clone()
            ),
            (json!(5000), json!(0), json!(0))
        );
        assert!(
            v["resets_at"]
                .as_str()
                .unwrap()
                .ends_with("-01T00:00:00.000Z"),
            "{v}"
        );
        let (s, v) = put(&w, tokens_put(subject.clone(), "month", 7000)).await;
        assert_eq!((s, v["limit"].clone()), (200, json!(7000)), "{v}");
    }
    // a user can be named by id as well
    let (s, v) = put(
        &w,
        tokens_put(json!({"user": w.bob.to_string()}), "day", 10),
    )
    .await;
    assert_eq!((s, v["subject"].clone()), (201, json!({"user": "bob"})));
    // the anonymous principal is a user row
    assert_eq!(
        put(&w, tokens_put(json!({"user": "anonymous"}), "day", 10))
            .await
            .0,
        201
    );
    let logs = String::from_utf8(common::shared_log_buf().lock().unwrap().clone()).unwrap();
    assert!(logs.contains("admin usage budget set"), "{logs}");
}

#[tokio::test]
async fn put_refuses_bad_requests_and_unknown_subjects() {
    let w = world().await;
    let ok = json!({"user": "alice"});
    let bad_bodies = [
        (
            json!({"subject": {}, "metric": "tokens", "period": "day", "limit": 1}),
            "invalid_subject",
        ),
        (
            json!({"subject": {"user": "alice", "group": "eng"}, "metric": "tokens", "period": "day", "limit": 1}),
            "invalid_subject",
        ),
        (
            json!({"subject": ok, "metric": "bytes", "period": "day", "limit": 1}),
            "invalid_metric",
        ),
        (
            json!({"subject": ok, "metric": "tokens", "period": "week", "limit": 1}),
            "invalid_period",
        ),
        (
            json!({"subject": ok, "metric": "tokens", "period": "day", "limit": 0}),
            "invalid_limit",
        ),
        (
            json!({"subject": ok, "metric": "tokens", "period": "day", "limit": -5}),
            "invalid_limit",
        ),
        (
            json!({"subject": ok, "metric": "tokens", "period": "day", "limit": 1.5}),
            "invalid_limit",
        ),
        (
            json!({"subject": ok, "metric": "tokens", "period": "day", "limit": "10"}),
            "invalid_limit",
        ),
        (
            json!({"subject": ok, "metric": "cost_usd", "period": "day", "limit": 5}),
            "invalid_limit",
        ),
        (
            json!({"subject": ok, "metric": "cost_usd", "period": "day", "limit": "0"}),
            "invalid_limit",
        ),
        (
            json!({"subject": ok, "metric": "cost_usd", "period": "day", "limit": "0.0000001"}),
            "invalid_limit",
        ),
        (
            json!({"subject": ok, "metric": "cost_usd", "period": "day", "limit": "-1"}),
            "invalid_limit",
        ),
        (
            json!({"subject": ok, "metric": "cost_usd", "period": "day", "limit": "1e3"}),
            "invalid_limit",
        ),
    ];
    for (body, code) in bad_bodies {
        let (s, v) = put(&w, body.clone()).await;
        assert_eq!((s, v["code"].as_str()), (400, Some(code)), "{body}: {v}");
    }
    let (s, v) = put(&w, json!({"subject": {"user": "alice"}})).await;
    assert_eq!(s, 400, "a missing field is a 400: {v}");
    for (subject, field) in [
        (json!({"user": "nobody"}), "user"),
        (json!({"group": "nogroup"}), "group"),
        (json!({"channel_instance": "nochan"}), "channel_instance"),
    ] {
        let (s, v) = put(&w, tokens_put(subject.clone(), "day", 5)).await;
        assert_eq!(
            (s, v["field"].as_str()),
            (404, Some(field)),
            "{subject}: {v}"
        );
    }
    assert_eq!(
        get(&w, "/admin/usage/budgets").await.1["items"],
        json!([]),
        "nothing was stored"
    );
}

#[tokio::test]
async fn cost_budgets_use_exact_decimals() {
    let w = world().await;
    let cost = |limit: &str| json!({"subject": {"user": "alice"}, "metric": "cost_usd", "period": "month", "limit": limit});
    let (s, v) = put(&w, cost("25.50")).await;
    assert_eq!(
        (s, v["limit"].clone(), v["spent"].clone()),
        (201, json!("25.50"), json!("0.00")),
        "{v}"
    );
    let (s, v) = put(&w, cost("0.000001")).await;
    assert_eq!((s, v["limit"].clone()), (200, json!("0.000001")), "{v}");
    let (_, v) = put(&w, cost("3")).await;
    assert_eq!(v["limit"], json!("3.00"));
    let micro: i64 =
        sqlx::query_scalar("SELECT limit_value FROM usage_budget WHERE metric = 'cost_usd'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(micro, 3_000_000);
}

#[tokio::test]
async fn a_cost_budget_needs_every_callable_model_priced() {
    let w = world().await;
    // The deployment lists an unpriced model.
    let bad = spawn(&w.pool, "m1=1,2,0,0", &["m1", "m-extra"]).await;
    let cost =
        json!({"subject": {"user": "alice"}, "metric": "cost_usd", "period": "day", "limit": "1"});
    let (s, v) = call_at(
        &w,
        bad,
        reqwest::Method::PUT,
        "/admin/usage/budgets",
        Some(&w.admin),
        Some(&cost),
    )
    .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (422, Some("unpriced_models")),
        "{v}"
    );
    assert_eq!(
        v["message"],
        "cost budgets need a price for every model the deployment can call; no price for: m-extra"
    );
    // A token budget needs no prices.
    let tokens = tokens_put(json!({"user": "alice"}), "day", 5);
    let (s, _) = call_at(
        &w,
        bad,
        reqwest::Method::PUT,
        "/admin/usage/budgets",
        Some(&w.admin),
        Some(&tokens),
    )
    .await;
    assert_eq!(s, 201);
    // A stored agent profile's own model counts.
    kubeclaw_store::agent_profile::put(
        &w.pool,
        &kubeclaw_store::agent_profile::AgentProfile {
            name: "p".into(),
            description: "d".into(),
            system_prompt: "s".into(),
            model: Some("m-profile".into()),
            tools: vec![],
            max_iterations: 5,
            max_output_tokens: None,
            timeout_seconds: 60,
            default_deadline_seconds: 60,
            modes: kubeclaw_store::agent_profile::AgentMode::Both,
            thinking_budget_tokens: None,
            updated_at: Utc::now(),
        },
    )
    .await
    .unwrap();
    let (s, v) = put(&w, cost.clone()).await;
    assert_eq!(s, 422, "{v}");
    assert!(
        v["message"]
            .as_str()
            .unwrap()
            .ends_with("no price for: m-profile"),
        "{v}"
    );
    // Priced: both models have prices, so the same request succeeds.
    let ok = spawn(
        &w.pool,
        "m1=1,2,0,0;m-extra=1,1,0,0;m-profile=1,1,0,0",
        &["m1", "m-extra"],
    )
    .await;
    let (s, v) = call_at(
        &w,
        ok,
        reqwest::Method::PUT,
        "/admin/usage/budgets",
        Some(&w.admin),
        Some(&cost),
    )
    .await;
    assert_eq!((s, v["limit"].clone()), (201, json!("1.00")), "{v}");
}

#[tokio::test]
async fn list_and_show_report_spend_unpriced_calls_and_reset() {
    let w = world().await;
    seed_usage(&w).await;
    for body in [
        tokens_put(json!({"user": "alice"}), "day", 1000),
        tokens_put(json!({"group": "eng"}), "month", 1000),
        tokens_put(json!({"channel_instance": "chan-a"}), "day", 100),
        json!({"subject": {"user": "alice"}, "metric": "cost_usd", "period": "month", "limit": "10"}),
    ] {
        assert_eq!(put(&w, body).await.0, 201);
    }
    let (s, v) = get(&w, "/admin/usage/budgets").await;
    assert_eq!(s, 200);
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 4, "{v}");
    assert!(v["next_cursor"].is_null());
    let find = |subject: Value, metric: &str, period: &str| {
        items
            .iter()
            .find(|b| b["subject"] == subject && b["metric"] == metric && b["period"] == period)
            .unwrap_or_else(|| panic!("no budget {subject} {metric} {period} in {v}"))
            .clone()
    };
    // alice: 100 + 10 + 50 uncached/cache-write/output of the turn and 10 + 5 of the gateway call; cache_read excluded
    let a = find(json!({"user": "alice"}), "tokens", "day");
    assert_eq!(
        (a["spent"].clone(), a["limit"].clone()),
        (json!(175), json!(1000)),
        "{a}"
    );
    assert_eq!(a["unpriced_calls"], 1);
    assert_eq!(
        find(json!({"group": "eng"}), "tokens", "month")["spent"],
        220
    );
    assert_eq!(
        find(json!({"channel_instance": "chan-a"}), "tokens", "day")["spent"],
        160
    );
    let c = find(json!({"user": "alice"}), "cost_usd", "month");
    assert_eq!(
        (
            c["spent"].clone(),
            c["limit"].clone(),
            c["unpriced_calls"].clone()
        ),
        (json!("0.25"), json!("10.00"), json!(1))
    );
    // one budget, with the same figures
    let (s, one) = get(&w, "/admin/usage/budgets/user/alice/tokens/day").await;
    assert_eq!((s, one["spent"].clone()), (200, json!(175)), "{one}");
    let (s, one) = get(
        &w,
        "/admin/usage/budgets/channel_instance/chan-a/tokens/day",
    )
    .await;
    assert_eq!(
        (s, one["subject"].clone()),
        (200, json!({"channel_instance": "chan-a"}))
    );
    // paging walks the list
    let (_, p1) = get(&w, "/admin/usage/budgets?limit=3").await;
    assert_eq!(p1["items"].as_array().unwrap().len(), 3);
    let (_, p2) = get(
        &w,
        &format!(
            "/admin/usage/budgets?limit=3&cursor={}",
            p1["next_cursor"].as_str().unwrap()
        ),
    )
    .await;
    assert_eq!(p2["items"].as_array().unwrap().len(), 1);
    assert!(p2["next_cursor"].is_null());
    assert_eq!(get(&w, "/admin/usage/budgets?cursor=%21").await.0, 400);
}

#[tokio::test]
async fn item_routes_validate_the_path_and_delete_removes() {
    let w = world().await;
    let svc = insert_user(&w.pool, "svc:docs").await;
    assert_eq!(
        put(&w, tokens_put(json!({"user": "svc:docs"}), "day", 9))
            .await
            .0,
        201
    );
    let _ = svc;
    // the colon in a service principal's name goes through the path (encoded or not)
    for path in [
        "/admin/usage/budgets/user/svc:docs/tokens/day",
        "/admin/usage/budgets/user/svc%3Adocs/tokens/day",
    ] {
        let (s, v) = get(&w, path).await;
        assert_eq!(
            (s, v["subject"].clone()),
            (200, json!({"user": "svc:docs"})),
            "{path}"
        );
    }
    for (path, field) in [
        ("/admin/usage/budgets/team/x/tokens/day", "subject_kind"),
        ("/admin/usage/budgets/user/alice/bytes/day", "metric"),
        ("/admin/usage/budgets/user/alice/tokens/week", "period"),
    ] {
        for method in [reqwest::Method::GET, reqwest::Method::DELETE] {
            let (s, v) = call(&w, method.clone(), path, Some(&w.admin), None).await;
            assert_eq!(
                (s, v["field"].as_str()),
                (400, Some(field)),
                "{method} {path}: {v}"
            );
        }
    }
    // absent: 404 for GET, 204 for DELETE (the repeat of a delete), also for an unknown subject
    for path in [
        "/admin/usage/budgets/user/alice/tokens/day",
        "/admin/usage/budgets/user/nobody/tokens/day",
        "/admin/usage/budgets/group/nogroup/tokens/day",
    ] {
        assert_eq!(get(&w, path).await.0, 404, "GET {path}");
        assert_eq!(delete(&w, path).await.0, 204, "DELETE {path}");
    }
    let path = "/admin/usage/budgets/user/svc%3Adocs/tokens/day";
    assert_eq!(delete(&w, path).await.0, 204);
    assert_eq!(get(&w, path).await.0, 404);
    assert_eq!(
        delete(&w, path).await.0,
        404,
        "a second delete finds nothing"
    );
    let logs = String::from_utf8(common::shared_log_buf().lock().unwrap().clone()).unwrap();
    assert!(logs.contains("admin usage budget removed"), "{logs}");
}

fn rows_by_key(v: &Value) -> std::collections::BTreeMap<String, Value> {
    v["rows"]
        .as_array()
        .unwrap_or_else(|| panic!("no rows in {v}"))
        .iter()
        .map(|r| (r["key"].as_str().unwrap().to_string(), r.clone()))
        .collect()
}

#[tokio::test]
async fn the_report_groups_filters_and_validates() {
    let w = world().await;
    seed_usage(&w).await;
    let today = Utc::now().date_naive();
    let from = (today - Duration::days(5)).to_string();
    let q = |extra: &str| format!("/admin/usage?from_date={from}&to_date={today}{extra}");

    let (s, v) = get(&w, &q("")).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(
        (
            v["from_date"].clone(),
            v["to_date"].clone(),
            v["group_by"].clone()
        ),
        (json!(from), json!(today.to_string()), json!("user"))
    );
    let r = rows_by_key(&v);
    let alice = &r["alice"];
    assert_eq!(
        (
            alice["tokens"].clone(),
            alice["input_tokens"].clone(),
            alice["cache_creation_tokens"].clone(),
            alice["cache_read_tokens"].clone(),
            alice["output_tokens"].clone()
        ),
        (json!(175), json!(110), json!(10), json!(1000), json!(55)),
        "{alice}"
    );
    assert_eq!(
        (
            alice["calls"].clone(),
            alice["unpriced_calls"].clone(),
            alice["cost_usd"].clone()
        ),
        (json!(2), json!(1), json!("0.25"))
    );
    assert_eq!(r["bob"]["cost_usd"], "0.50");
    // tokens descending
    assert_eq!(v["rows"][0]["key"], "bob");

    let (_, v) = get(&w, &q("&group_by=group")).await;
    assert_eq!(
        rows_by_key(&v).keys().collect::<Vec<_>>(),
        ["eng"],
        "only users in a group appear: {v}"
    );
    assert_eq!(v["rows"][0]["tokens"], 220);
    let (_, v) = get(&w, &q("&group_by=channel_instance")).await;
    assert_eq!(
        rows_by_key(&v).keys().cloned().collect::<Vec<_>>(),
        ["", "chan-a"],
        "{v}"
    );
    let (_, v) = get(&w, &q("&group_by=model")).await;
    assert_eq!(
        rows_by_key(&v).keys().cloned().collect::<Vec<_>>(),
        ["m1", "m2"]
    );
    let (_, v) = get(&w, &q("&group_by=source")).await;
    assert_eq!(
        rows_by_key(&v).keys().cloned().collect::<Vec<_>>(),
        ["agent", "compaction", "gateway", "turn"]
    );
    let (_, v) = get(&w, &q("&group_by=day")).await;
    let days: Vec<_> = v["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["key"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        days,
        [(today - Duration::days(2)).to_string(), today.to_string()],
        "ascending: {v}"
    );

    // filters
    let (_, v) = get(&w, &q("&group_by=model&user=alice")).await;
    assert_eq!(rows_by_key(&v)["m1"]["calls"], 1);
    let (_, v) = get(&w, &q("&user=alice&source=turn")).await;
    assert_eq!(v["rows"].as_array().unwrap().len(), 1);
    let (_, v) = get(&w, &q("&group=eng")).await;
    assert_eq!(rows_by_key(&v).keys().collect::<Vec<_>>(), ["bob"]);
    let (_, v) = get(&w, &q("&channel_instance=chan-a")).await;
    assert_eq!(rows_by_key(&v).keys().collect::<Vec<_>>(), ["alice"]);
    let (_, v) = get(&w, &q("&model=m2")).await;
    assert_eq!(v["rows"][0]["cost_usd"], "0.00");
    // the default range is the current month: today's rows are in it
    let (s, v) = get(&w, "/admin/usage").await;
    assert_eq!(s, 200);
    assert!(rows_by_key(&v).contains_key("bob"));

    for (query, code) in [
        ("from_date=2026-13-01", "invalid_date"),
        ("to_date=nope", "invalid_date"),
        ("from_date=2026-12-02&to_date=2026-12-01", "invalid_range"),
        ("from_date=2024-01-01&to_date=2026-12-01", "range_too_long"),
        ("group_by=channel-instance", "invalid_group_by"),
        ("source=cron", "invalid_source"),
    ] {
        let (s, v) = get(&w, &format!("/admin/usage?{query}")).await;
        assert_eq!((s, v["code"].as_str()), (400, Some(code)), "{query}: {v}");
    }
    // exactly 400 days is allowed
    let (s, _) = get(&w, "/admin/usage?from_date=2026-01-01&to_date=2027-02-04").await;
    assert_eq!(s, 200);
}

#[tokio::test]
async fn calls_page_newest_first_with_a_cursor_and_filters() {
    let w = world().await;
    insert_channel(&w.pool, "chan-a").await;
    let t0 = Utc::now() - Duration::hours(1);
    for i in 0..5i64 {
        let (who, chan, src) = if i % 2 == 0 {
            (w.alice, Some("chan-a"), Source::Turn)
        } else {
            (w.bob, None, Source::Gateway)
        };
        rec(
            &w.pool,
            who,
            chan,
            src,
            "m1",
            (i + 1, 0, 0, 1),
            (i != 3).then_some(i * 1000),
            t0 + Duration::minutes(i),
        )
        .await;
    }
    // the same instant twice: the cursor must still separate the pair
    rec(
        &w.pool,
        w.bob,
        None,
        Source::Gateway,
        "m1",
        (9, 0, 0, 9),
        Some(1),
        t0 + Duration::minutes(4),
    )
    .await;

    let mut seen = Vec::new();
    let mut cursor = String::new();
    let mut pages = 0;
    loop {
        let (s, v) = get(&w, &format!("/admin/usage/calls?limit=2{cursor}")).await;
        assert_eq!(s, 200, "{v}");
        pages += 1;
        for r in v["items"].as_array().unwrap() {
            seen.push(r.clone());
        }
        match v["next_cursor"].as_str() {
            Some(c) => cursor = format!("&cursor={c}"),
            None => break,
        }
    }
    assert_eq!((seen.len(), pages), (6, 3));
    let ids: Vec<i64> = seen.iter().map(|r| r["id"].as_i64().unwrap()).collect();
    let mut dedup = ids.clone();
    dedup.sort_unstable();
    dedup.dedup();
    assert_eq!(dedup.len(), 6, "no row twice: {ids:?}");
    let stamps: Vec<&str> = seen
        .iter()
        .map(|r| r["created_at"].as_str().unwrap())
        .collect();
    assert!(
        stamps.windows(2).all(|p| p[0] >= p[1]),
        "newest first: {stamps:?}"
    );
    let first = &seen[0];
    assert_eq!(first["user"]["username"], "bob");
    for k in [
        "id",
        "created_at",
        "user",
        "channel_instance",
        "conversation_id",
        "turn_id",
        "agent_run_id",
        "source",
        "via",
        "model",
        "input_tokens",
        "cache_creation_tokens",
        "cache_read_tokens",
        "output_tokens",
        "cost_usd",
    ] {
        assert!(first.get(k).is_some(), "row lacks `{k}`: {first}");
    }
    // an unpriced call has cost null; a priced one a decimal string
    let by_input = |n: i64| {
        seen.iter()
            .find(|r| r["input_tokens"] == n)
            .unwrap()
            .clone()
    };
    assert!(by_input(4)["cost_usd"].is_null());
    assert_eq!(by_input(3)["cost_usd"], "0.002");
    assert_eq!(by_input(1)["channel_instance"], "chan-a");

    let (_, v) = get(&w, "/admin/usage/calls?user=alice").await;
    assert_eq!(v["items"].as_array().unwrap().len(), 3);
    let (_, v) = get(&w, "/admin/usage/calls?channel_instance=chan-a&source=turn").await;
    assert_eq!(v["items"].as_array().unwrap().len(), 3);
    let (_, v) = get(&w, "/admin/usage/calls?model=nope").await;
    assert_eq!(v["items"], json!([]));
    let from = (t0 + Duration::minutes(3)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let to = (t0 + Duration::minutes(4)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let (_, v) = get(&w, &format!("/admin/usage/calls?since={from}&until={to}")).await;
    assert_eq!(
        v["items"].as_array().unwrap().len(),
        1,
        "since inclusive, until exclusive: {v}"
    );
    for (q, code) in [
        ("limit=0", "invalid_limit"),
        ("limit=501", "invalid_limit"),
        ("cursor=%21", "invalid_cursor"),
        ("since=yesterday", "invalid_since"),
        (
            "since=2026-12-02T00:00:00Z&until=2026-12-01T00:00:00Z",
            "invalid_range",
        ),
        ("source=cron", "invalid_source"),
    ] {
        let (s, v) = get(&w, &format!("/admin/usage/calls?{q}")).await;
        assert_eq!((s, v["code"].as_str()), (400, Some(code)), "{q}: {v}");
    }
}
