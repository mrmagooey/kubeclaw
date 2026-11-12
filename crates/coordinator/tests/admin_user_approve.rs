mod common;
use kubeclaw_test_support::fixtures::{grant_role_verb, insert_local_user, insert_user};
use serde_json::Value;
use sqlx::PgPool;

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) { kubeclaw_test_support::fresh_db().await }

async fn token(c: &reqwest::Client, addr: std::net::SocketAddr, user: &str, pw: &str) -> String {
    c.post(format!("http://{addr}/authenticate")).json(&serde_json::json!({"type":"local","username":user,"password":pw}))
        .send().await.unwrap().json::<Value>().await.unwrap()["token"].as_str().unwrap().to_string()
}
async fn post(c: &reqwest::Client, addr: std::net::SocketAddr, t: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let mut r = c.post(format!("http://{addr}{path}")).bearer_auth(t);
    if let Some(b) = body { r = r.json(&b); }
    let resp = r.send().await.unwrap();
    (resp.status().as_u16(), resp.json::<Value>().await.unwrap_or(Value::Null))
}
async fn insert_cap(pool: &PgPool, name: &str) {
    let hooks: Vec<String> = ["kubeclaw/on_principal_disabled", "kubeclaw/on_principal_enabled", "kubeclaw/on_principal_erased"]
        .iter().map(|h| h.to_string()).collect();
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks) VALUES ($1, $2, $3, '{}'::text[], $4)")
        .bind(name).bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64))).bind(format!("http://{name}:8080/mcp")).bind(&hooks)
        .execute(pool).await.unwrap();
}
async fn events(pool: &PgPool, username: &str) -> Vec<String> {
    sqlx::query_scalar(r#"SELECT o.event FROM principal_lifecycle_outbox o JOIN "user" u ON u.id = o.principal WHERE u.username = $1 ORDER BY o.id"#)
        .bind(username).fetch_all(pool).await.unwrap()
}
async fn audit(pool: &PgPool, username: &str) -> Vec<(Option<uuid::Uuid>, String, String, String)> {
    sqlx::query_as("SELECT principal, verb, verdict, reason FROM authz_audit WHERE resource = $1 ORDER BY id")
        .bind(format!("user:{username}")).fetch_all(pool).await.unwrap()
}
async fn root_id(pool: &PgPool) -> uuid::Uuid {
    sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = 'root'"#).fetch_one(pool).await.unwrap()
}

async fn setup() -> (PgPool, kubeclaw_test_support::Guard, std::net::SocketAddr, reqwest::Client, String) {
    let (pool, g) = test_pool().await;
    let admin = insert_local_user(&pool, "root", "correct horse battery").await;
    grant_role_verb(&pool, "user", &admin.to_string(), "admin", "admin:*").await;
    let addr = common::spawn_admin_server(pool.clone()).await;
    let c = reqwest::Client::new();
    let t = token(&c, addr, "root", "correct horse battery").await;
    (pool, g, addr, c, t)
}

#[tokio::test]
async fn approve_activates_a_pending_user_and_rejects_every_other_case() {
    let (pool, _g, addr, c, t) = setup().await;
    insert_user(&pool, "newbie", None, "pending").await;
    insert_cap(&pool, "hooks").await;
    let (s, body) = post(&c, addr, &t, "/admin/users/newbie/approve", None).await;
    assert_eq!((s, body["status"].as_str()), (200, Some("active")));
    // The acting admin reaches the store, and the approve fires on_principal_enabled (positive control for the reject check).
    let root = root_id(&pool).await;
    assert_eq!(audit(&pool, "newbie").await, vec![(Some(root), "admin".into(), "allow".into(), "approve".into())]);
    assert_eq!(events(&pool, "newbie").await, ["enabled"]);
    let (s, body) = post(&c, addr, &t, "/admin/users/newbie/approve", None).await;
    assert_eq!((s, body["code"].as_str()), (409, Some("user_not_pending")), "second approve: no longer pending");
    let (s, _) = post(&c, addr, &t, "/admin/users/nobody/approve", None).await;
    assert_eq!(s, 404);
    let (s, body) = post(&c, addr, &t, "/admin/users/root/approve", None).await;
    assert_eq!((s, body["code"].as_str()), (409, Some("cannot_approve_self")));
}

#[tokio::test]
async fn enable_on_pending_is_user_pending_and_disable_is_the_reject() {
    let (pool, _g, addr, c, t) = setup().await;
    insert_user(&pool, "held", None, "pending").await;
    insert_cap(&pool, "hooks").await;
    let root = root_id(&pool).await;
    let (s, body) = post(&c, addr, &t, "/admin/users/held/enable", None).await;
    assert_eq!((s, body["code"].as_str()), (409, Some("user_pending")));
    let (s, body) = post(&c, addr, &t, "/admin/users/held/disable", None).await;
    assert_eq!((s, body["status"].as_str()), (200, Some("disabled")));
    assert_eq!(audit(&pool, "held").await, vec![(Some(root), "admin".into(), "allow".into(), "disable;from=pending".into())]);
    assert!(events(&pool, "held").await.is_empty(), "a reject fires no on_principal_disabled");
    let (s, body) = post(&c, addr, &t, "/admin/users/held/enable", None).await;
    assert_eq!((s, body["status"].as_str()), (200, Some("active")), "enable after reject is allowed");
    assert_eq!(events(&pool, "held").await, ["enabled"]);
    let reasons: Vec<String> = audit(&pool, "held").await.into_iter().map(|r| r.3).collect();
    assert_eq!(reasons, ["disable;from=pending", "enable"]);
    assert_eq!(audit(&pool, "held").await[1].0, Some(root), "the enable row names the acting admin");
}

#[tokio::test]
async fn approve_is_dominance_guarded_like_enable() {
    let (pool, _g, addr, c, _t) = setup().await;
    let narrow = insert_local_user(&pool, "narrow", "correct horse battery").await;
    grant_role_verb(&pool, "user", &narrow.to_string(), "admin", "admin:users").await;
    let target = insert_user(&pool, "powerful", None, "pending").await;
    grant_role_verb(&pool, "user", &target.to_string(), "invoke", "tool:secret").await;
    let t = token(&c, addr, "narrow", "correct horse battery").await;
    let (s, body) = post(&c, addr, &t, "/admin/users/powerful/approve", None).await;
    assert_eq!((s, body["code"].as_str()), (403, Some("escalation_refused")));
    let st: String = sqlx::query_scalar(r#"SELECT status FROM "user" WHERE username = 'powerful'"#).fetch_one(&pool).await.unwrap();
    assert_eq!(st, "pending");
}

#[tokio::test]
async fn an_api_key_cannot_be_created_for_a_pending_user_and_erase_needs_a_reject_first() {
    let (pool, _g, addr, c, t) = setup().await;
    insert_user(&pool, "pk", None, "pending").await;
    let (s, body) = post(&c, addr, &t, "/admin/users/pk/api-keys", Some(serde_json::json!({"name": "k"}))).await;
    assert_eq!((s, body["code"].as_str()), (409, Some("user_pending")));
    let keys: i64 = sqlx::query_scalar("SELECT count(*) FROM admin_api_key").fetch_one(&pool).await.unwrap();
    assert_eq!(keys, 0);
    let (s, body) = post(&c, addr, &t, "/admin/users/pk/erase", None).await;
    assert_eq!((s, body["code"].as_str()), (409, Some("user_not_disabled")));
    assert!(body["message"].as_str().unwrap().contains("reject"));
    post(&c, addr, &t, "/admin/users/pk/disable", None).await;
    let (s, _) = post(&c, addr, &t, "/admin/users/pk/erase", None).await;
    assert_eq!(s, 200, "after the reject, erase proceeds");
}
