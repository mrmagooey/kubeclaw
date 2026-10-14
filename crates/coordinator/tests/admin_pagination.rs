//! The admin list envelope (`{"items": [...], "next_cursor": ...}`, `limit`, `cursor`) on every list endpoint, keyset
//! paging that returns each row exactly once, the bounds on `limit`, and the optional body of the service-token routes
//! (forgejo #26, #33, #35).
mod common;

use common::{http_login, shared_log_buf, spawn_admin_server};
use kubeclaw_store::seed_admin;
use kubeclaw_test_support::fixtures::insert_user;
use serde_json::Value;
use sqlx::PgPool;

/// Every admin list route, with the grant the seeded `root` admin already holds through `admin:*`.
const LIST_ROUTES: &[&str] = &[
    "/admin/users",
    "/admin/identities",
    "/admin/registry/tools",
    "/admin/registry/capabilities",
    "/admin/registry/channels",
    "/admin/channel-instances",
    "/admin/roles",
    "/admin/bindings",
    "/admin/quota",
    "/admin/secrets",
    "/admin/services",
    "/admin/schedules",
    "/admin/tasks",
    "/admin/turns",
    "/admin/groups",
    "/admin/audit/authz",
];

async fn setup() -> (
    PgPool,
    kubeclaw_test_support::Guard,
    std::net::SocketAddr,
    String,
) {
    shared_log_buf();
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    seed_admin(&pool, "root", "pw-root-admin-1").await.unwrap();
    let addr = spawn_admin_server(pool.clone()).await;
    let token = http_login(addr, "root", "pw-root-admin-1").await;
    (pool, g, addr, token)
}

async fn get(addr: std::net::SocketAddr, token: &str, path: &str) -> (u16, Value) {
    let r = reqwest::Client::new()
        .get(format!("http://{addr}{path}"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    (
        r.status().as_u16(),
        r.json::<Value>().await.unwrap_or(Value::Null),
    )
}

/// Walks `path` with `limit` per page; returns each page's items.
async fn walk(addr: std::net::SocketAddr, token: &str, path: &str, limit: u32) -> Vec<Vec<Value>> {
    let sep = if path.contains('?') { '&' } else { '?' };
    let mut pages = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut p = format!("{path}{sep}limit={limit}");
        if let Some(c) = &cursor {
            p.push_str(&format!("&cursor={c}"));
        }
        let (status, v) = get(addr, token, &p).await;
        assert_eq!(status, 200, "{p}: {v}");
        pages.push(v["items"].as_array().expect("items array").clone());
        match v["next_cursor"].as_str() {
            Some(c) => cursor = Some(c.to_string()),
            None => return pages,
        }
        assert!(pages.len() < 50, "runaway paging on {path}");
    }
}

#[tokio::test]
async fn every_list_route_answers_the_envelope_and_enforces_the_limit_and_cursor_rules() {
    let (_pool, _g, addr, token) = setup().await;
    for route in LIST_ROUTES {
        let (status, v) = get(addr, &token, route).await;
        assert_eq!(status, 200, "{route}: {v}");
        assert!(v["items"].is_array(), "{route}: {v}");
        assert!(
            v.as_object().unwrap().contains_key("next_cursor") && v["next_cursor"].is_null(),
            "{route}: next_cursor is present and null on the last page: {v}"
        );
        assert_eq!(
            v.as_object().unwrap().len(),
            2,
            "{route}: only items + next_cursor"
        );

        for bad in ["0", "501", "-1", "abc"] {
            let (status, v) = get(addr, &token, &format!("{route}?limit={bad}")).await;
            assert_eq!(status, 400, "{route} limit={bad}");
            assert!(v["code"].is_string(), "{route}: JSON error body: {v}");
        }
        let (status, v) = get(addr, &token, &format!("{route}?limit=0")).await;
        assert_eq!(
            (status, v["field"].as_str()),
            (400, Some("limit")),
            "{route}"
        );
        let (status, v) = get(addr, &token, &format!("{route}?cursor=%21%21")).await;
        assert_eq!(
            (status, v["field"].as_str()),
            (400, Some("cursor")),
            "{route}"
        );
        let (status, _) = get(addr, &token, &format!("{route}?limit=500")).await;
        assert_eq!(status, 200, "{route} limit=500 is the maximum");
    }
}

#[tokio::test]
async fn users_roles_groups_bindings_and_identities_page_through_every_row_exactly_once() {
    let (pool, _g, addr, token) = setup().await;
    for i in 0..6 {
        let name = format!("user-{i}");
        insert_user(&pool, &name, None, "active").await;
        sqlx::query(r#"INSERT INTO "group" (name) VALUES ($1)"#)
            .bind(format!("group-{i}"))
            .execute(&pool)
            .await
            .unwrap();
        let role_id: uuid::Uuid =
            sqlx::query_scalar("INSERT INTO role (name) VALUES ($1) RETURNING id")
                .bind(format!("role-{i}"))
                .fetch_one(&pool)
                .await
                .unwrap();
        sqlx::query(
            "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
        )
        .bind(role_id)
        .bind(&name)
        .execute(&pool)
        .await
        .unwrap();
        kubeclaw_store::identity::link_identity(&pool, "channel:dev", &format!("s-{i}"), &name)
            .await
            .unwrap();
    }
    for path in [
        "/admin/users",
        "/admin/roles",
        "/admin/groups",
        "/admin/bindings",
        "/admin/identities",
    ] {
        let all = &walk(addr, &token, path, 500).await;
        assert_eq!(all.len(), 1, "{path}: one page at the maximum limit");
        let all = &all[0];
        assert!(all.len() >= 6, "{path}: {all:?}");

        let pages = walk(addr, &token, path, 4).await;
        let paged: Vec<Value> = pages.iter().flatten().cloned().collect();
        assert!(pages.len() >= 2, "{path}: more than one page of 4");
        assert!(
            pages[..pages.len() - 1].iter().all(|p| p.len() == 4),
            "{path}"
        );
        assert_eq!(
            &paged, all,
            "{path}: paged rows equal the unpaged listing, each once, same order"
        );
    }
}

#[tokio::test]
async fn group_members_page_too() {
    let (pool, _g, addr, token) = setup().await;
    sqlx::query(r#"INSERT INTO "group" (name) VALUES ('crew')"#)
        .execute(&pool)
        .await
        .unwrap();
    for i in 0..5 {
        insert_user(&pool, &format!("m-{i}"), None, "active").await;
        let (status, _) = (
            reqwest::Client::new()
                .put(format!("http://{addr}/admin/groups/crew/members/m-{i}"))
                .bearer_auth(&token)
                .send()
                .await
                .unwrap()
                .status()
                .as_u16(),
            (),
        );
        assert_eq!(status, 201);
    }
    let pages = walk(addr, &token, "/admin/groups/crew/members", 2).await;
    assert_eq!(
        pages.iter().map(Vec::len).collect::<Vec<_>>(),
        vec![2, 2, 1]
    );
    let names: Vec<&str> = pages
        .iter()
        .flatten()
        .map(|m| m["username"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["m-0", "m-1", "m-2", "m-3", "m-4"]);
}

#[tokio::test]
async fn service_token_mint_and_rotate_accept_no_body_no_content_type_or_an_empty_body() {
    let (pool, _g, addr, token) = setup().await;
    let digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    let c = reqwest::Client::new();
    let put = c
        .put(format!("http://{addr}/admin/registry/capabilities/rag"))
        .bearer_auth(&token)
        .json(&serde_json::json!({"name": "rag", "image": format!("ghcr.io/x/rag@sha256:{digest}"),
            "endpoint": "http://x:8080/mcp", "credentials": [], "hooks": [], "uses": {"llm": true}}))
        .send()
        .await
        .unwrap();
    assert_eq!(put.status(), 201);
    let _ = pool;
    let url = format!("http://{addr}/admin/registry/capabilities/rag/service-token");
    // No body, no content type.
    let r = c.post(&url).bearer_auth(&token).send().await.unwrap();
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());
    // Empty body with a JSON content type.
    let r = c
        .post(&url)
        .bearer_auth(&token)
        .header("content-type", "application/json")
        .body("")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    // Rotate, bodiless.
    let r = c
        .post(format!("{url}/rotate"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert!(r.json::<Value>().await.unwrap()["token"].is_string());
    // A present but malformed body is still refused (control).
    let r = c
        .post(&url)
        .bearer_auth(&token)
        .header("content-type", "application/json")
        .body("{nope")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    assert_eq!(r.json::<Value>().await.unwrap()["code"], "invalid_json");
}
