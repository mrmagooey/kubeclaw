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
    let (s, body) = post(&c, addr, &t, "/admin/users/newbie/approve", None).await;
    assert_eq!((s, body["status"].as_str()), (200, Some("active")));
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
    let (s, body) = post(&c, addr, &t, "/admin/users/held/enable", None).await;
    assert_eq!((s, body["code"].as_str()), (409, Some("user_pending")));
    let (s, body) = post(&c, addr, &t, "/admin/users/held/disable", None).await;
    assert_eq!((s, body["status"].as_str()), (200, Some("disabled")));
    let reason: String = sqlx::query_scalar("SELECT reason FROM authz_audit WHERE resource = 'user:held'").fetch_one(&pool).await.unwrap();
    assert_eq!(reason, "disable;from=pending");
    let (s, body) = post(&c, addr, &t, "/admin/users/held/enable", None).await;
    assert_eq!((s, body["status"].as_str()), (200, Some("active")), "enable after reject is allowed");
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
