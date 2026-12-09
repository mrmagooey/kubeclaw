//! Forgejo #22: every admin handler answers failures with one JSON body,
//! `{"code","message","field"?,"required_permission"?}` -- except the
//! deliberate bare 401 on `POST /v1/session`.

mod common;

use common::{admin_error, grant_role, http_login, spawn_admin_server};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

const PW: &str = "correct-horse-battery-22";

async fn local_user(pool: &PgPool, username: &str) -> Uuid {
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
    .bind(&hash)
    .fetch_one(pool)
    .await
    .unwrap()
}

struct World {
    addr: std::net::SocketAddr,
    http: reqwest::Client,
    admin: String,
    nobody: String,
    _guard: kubeclaw_test_support::Guard,
}

impl World {
    async fn new() -> Self {
        let (pool, guard) = kubeclaw_test_support::fresh_db().await;
        let admin = local_user(&pool, "root").await;
        grant_role(&pool, "user", &admin.to_string(), "admin", "admin:*").await;
        local_user(&pool, "nobody").await;
        let addr = spawn_admin_server(pool).await;
        Self {
            addr,
            http: reqwest::Client::new(),
            admin: http_login(addr, "root", PW).await,
            nobody: http_login(addr, "nobody", PW).await,
            _guard: guard,
        }
    }
    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }
}

#[tokio::test]
async fn a_missing_grant_is_a_403_that_names_the_required_permission() {
    let w = World::new().await;
    for (path, perm) in [
        ("/admin/users", "admin:users"),
        ("/admin/roles", "admin:roles"),
        ("/admin/bindings", "admin:roles"),
        ("/admin/quota", "admin:quota"),
        ("/admin/secrets", "admin:secrets"),
        ("/admin/services", "admin:services"),
        ("/admin/tasks", "admin:tasks"),
        ("/admin/approvals", "admin:approvals"),
        ("/admin/groups", "admin:groups"),
        ("/admin/audit/authz", "admin:audit"),
        ("/admin/egress-events", "admin:audit"),
    ] {
        let r = w
            .http
            .get(w.url(path))
            .bearer_auth(&w.nobody)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 403, "{path}");
        let e = admin_error(r).await;
        assert_eq!(e["code"], "forbidden", "{path}");
        assert_eq!(e["required_permission"], perm, "{path}: {e}");
        assert!(e["message"].as_str().unwrap().contains(perm), "{path}: {e}");
    }
    // Positive control: the granted admin gets through the same routes.
    let r = w
        .http
        .get(w.url("/admin/users"))
        .bearer_auth(&w.admin)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
}

#[tokio::test]
async fn a_missing_or_bad_token_is_a_json_401_but_login_stays_bare() {
    let w = World::new().await;
    let r = w.http.get(w.url("/admin/users")).send().await.unwrap();
    assert_eq!(r.status(), 401);
    assert_eq!(admin_error(r).await["code"], "unauthorized");
    let r = w
        .http
        .get(w.url("/admin/users"))
        .bearer_auth("not-a-token")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    assert_eq!(admin_error(r).await["code"], "unauthorized");

    // The deliberate exception: a failed login has no body at all.
    let r = w
        .http
        .post(w.url("/v1/session"))
        .json(&json!({ "type": "local", "username": "root", "password": "wrong" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    assert_eq!(r.text().await.unwrap(), "");
}

#[tokio::test]
async fn malformed_json_names_the_field_serde_reports_and_never_echoes_values() {
    let w = World::new().await;
    // A wrong type on a named field: the field path is reported, the offending value is not.
    let r = w
        .http
        .put(w.url("/admin/roles/some-role"))
        .bearer_auth(&w.admin)
        .json(&json!({ "permissions": 12345678901234u64 }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let e = admin_error(r).await;
    assert_eq!(e["code"], "invalid_body");
    assert_eq!(e["field"], "permissions", "{e}");
    assert!(!e.to_string().contains("12345678901234"), "{e}");

    // A missing field.
    let r = w
        .http
        .post(w.url("/admin/users"))
        .bearer_auth(&w.admin)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let e = admin_error(r).await;
    assert_eq!(e["code"], "missing_field");
    assert!(e["field"].is_string(), "a missing field is named: {e}");

    // Not JSON at all: a distinct code, no field.
    let r = w
        .http
        .put(w.url("/admin/roles/some-role"))
        .bearer_auth(&w.admin)
        .header("content-type", "application/json")
        .body("{ nope")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let e = admin_error(r).await;
    assert_eq!(e["code"], "invalid_json");
    assert!(e.get("field").is_none(), "{e}");
}

#[tokio::test]
async fn an_invalid_verb_is_a_400_json_naming_the_permission_index() {
    let w = World::new().await;
    let r = w
        .http
        .put(w.url("/admin/roles/some-role"))
        .bearer_auth(&w.admin)
        .json(&json!({ "permissions": [
            { "verb": "invoke", "resource": "tool:y" },
            { "verb": "frobnicate", "resource": "tool:y" }
        ] }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let e = admin_error(r).await;
    assert_eq!(e["code"], "invalid_verb");
    assert_eq!(e["field"], "permissions[1].verb");
    assert!(
        !e["message"].as_str().unwrap().contains("frobnicate"),
        "a message never echoes a request value"
    );
}

#[tokio::test]
async fn not_found_and_conflict_answer_json_with_a_human_message() {
    let w = World::new().await;
    for path in [
        "/admin/roles/ghost",
        "/admin/registry/tools/ghost",
        "/admin/registry/capabilities/ghost",
        "/admin/registry/channels/ghost",
        "/admin/channel-instances/ghost",
    ] {
        let r = w
            .http
            .get(w.url(path))
            .bearer_auth(&w.admin)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 404, "{path}");
        let e = admin_error(r).await;
        assert_eq!(e["code"], "not_found", "{path}");
        assert!(
            e["message"]
                .as_str()
                .is_some_and(|m| m.starts_with("no such") && !m.contains("ghost")),
            "{path}"
        );
    }
    // An unknown username in a filter is a 404 that names the filter field.
    let r = w
        .http
        .get(w.url("/admin/tasks?user=ghost"))
        .bearer_auth(&w.admin)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    let e: Value = admin_error(r).await;
    assert_eq!(e["field"], "user");
    assert!(!e["message"].as_str().unwrap().contains("ghost"));
}
