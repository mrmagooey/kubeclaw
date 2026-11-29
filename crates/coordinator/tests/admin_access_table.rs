//! The admin access table (spec 2026-11-29-v2-central-admin-authz, A8): every route in
//! `kubeclaw_coordinator::admin::route_table()` is exercised against the real admin router.

mod common;

use common::{grant_role, http_login, spawn_admin_server};
use kubeclaw_coordinator::admin::access::Access;
use kubeclaw_coordinator::admin::{route_table, RouteSpec};
use reqwest::Method;
use std::collections::BTreeSet;

const PW: &str = "correct-horse-battery-22";

/// A concrete path for a route template: `:id`-like segments get the nil UUID, others `x`.
pub fn concrete_path(template: &str) -> String {
    template
        .split('/')
        .map(|seg| match seg.strip_prefix(':') {
            Some("id" | "turn_id") => "00000000-0000-0000-0000-000000000000".to_string(),
            Some(_) => "x".to_string(),
            None => seg.to_string(),
        })
        .collect::<Vec<_>>()
        .join("/")
}

pub fn method_of(spec: &RouteSpec) -> Method {
    Method::from_bytes(spec.method.as_str().as_bytes()).unwrap()
}

/// Sends `spec`'s method to its concrete path, with an empty JSON body on body-carrying methods.
pub async fn call(
    http: &reqwest::Client,
    addr: std::net::SocketAddr,
    spec: &RouteSpec,
    token: Option<&str>,
) -> reqwest::Response {
    let url = format!("http://{addr}{}", concrete_path(spec.path));
    let mut req = http.request(method_of(spec), url);
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    if matches!(spec.method.as_str(), "POST" | "PUT" | "PATCH") {
        req = req.json(&serde_json::json!({}));
    }
    req.send().await.unwrap()
}

struct World {
    addr: std::net::SocketAddr,
    http: reqwest::Client,
    admin: String,
    _guard: kubeclaw_test_support::Guard,
}

async fn world() -> World {
    use argon2::password_hash::rand_core::OsRng;
    use argon2::password_hash::{PasswordHasher, SaltString};
    let (pool, guard) = kubeclaw_test_support::fresh_db().await;
    let salt = SaltString::generate(&mut OsRng);
    let hash = argon2::Argon2::default()
        .hash_password(PW.as_bytes(), &salt)
        .unwrap()
        .to_string();
    let id: uuid::Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status, password_hash) VALUES ('root', 'active', $1) RETURNING id"#,
    )
    .bind(&hash)
    .fetch_one(&pool)
    .await
    .unwrap();
    grant_role(&pool, "user", &id.to_string(), "admin", "admin:*").await;
    let addr = spawn_admin_server(pool).await;
    World {
        addr,
        http: reqwest::Client::new(),
        admin: http_login(addr, "root", PW).await,
        _guard: guard,
    }
}

#[test]
fn the_table_has_no_duplicates_and_includes_the_v1_routes() {
    let table = route_table();
    let mut seen = BTreeSet::new();
    for s in &table {
        assert!(
            seen.insert((s.method.to_string(), s.path)),
            "duplicate {} {}",
            s.method,
            s.path
        );
    }
    for (m, p) in [
        ("GET", "/v1/approvals"),
        ("GET", "/v1/approvals/:id"),
        ("POST", "/v1/approvals/:id/decision"),
        ("GET", "/v1/approvals/events"),
        ("GET", "/v1/activity/turns"),
        ("GET", "/v1/activity/turns/:turn_id"),
        ("GET", "/v1/activity/events"),
    ] {
        assert!(seen.contains(&(m.to_string(), p)), "table lacks {m} {p}");
    }
    let public: Vec<_> = table
        .iter()
        .filter(|s| s.access == Access::Public)
        .collect();
    assert_eq!(public.len(), 1);
    assert_eq!(public[0].path, "/authenticate");
}

#[tokio::test]
async fn every_non_public_route_answers_401_without_credentials() {
    let w = world().await;
    for spec in route_table().iter().filter(|s| s.access != Access::Public) {
        let r = call(&w.http, w.addr, spec, None).await;
        assert_eq!(r.status(), 401, "{} {}", spec.method, spec.path);
    }
}

#[tokio::test]
async fn every_route_is_served_for_a_superuser() {
    let w = world().await;
    // Logout revokes the session, so it goes last.
    let mut table = route_table();
    table.sort_by_key(|s| s.path == "/admin/logout");
    for spec in &table {
        let token = (spec.access != Access::Public).then_some(w.admin.as_str());
        let r = call(&w.http, w.addr, spec, token).await;
        let status = r.status();
        assert_ne!(status, 405, "{} {} is not served", spec.method, spec.path);
        if status == 404 {
            let text = r.text().await.unwrap();
            let v: serde_json::Value = serde_json::from_str(&text).unwrap_or_else(|_| {
                panic!(
                    "{} {}: unrouted 404 (body {text:?})",
                    spec.method, spec.path
                )
            });
            assert!(
                v["code"].is_string(),
                "{} {}: 404 is not an AdminError: {text}",
                spec.method,
                spec.path
            );
        }
    }
}

#[tokio::test]
async fn unknown_paths_are_404_and_unlisted_methods_are_405_with_allow() {
    let w = world().await;
    let r = w
        .http
        .get(format!("http://{}/admin/nope", w.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    let r = w
        .http
        .get(format!("http://{}/nope", w.addr))
        .bearer_auth(&w.admin)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);

    for token in [None, Some(w.admin.as_str())] {
        let mut req = w.http.patch(format!("http://{}/admin/users", w.addr));
        if let Some(t) = token {
            req = req.bearer_auth(t);
        }
        let r = req.send().await.unwrap();
        assert_eq!(r.status(), 405);
        let allow = r
            .headers()
            .get("allow")
            .expect("Allow header")
            .to_str()
            .unwrap()
            .to_string();
        for m in ["GET", "POST"] {
            assert!(allow.contains(m), "Allow {allow:?} lacks {m}");
        }
    }
    // /healthz stays outside the access middleware.
    let r = w
        .http
        .get(format!("http://{}/healthz", w.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
}
