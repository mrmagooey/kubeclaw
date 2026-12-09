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
    "/admin/egress-events",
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
        // The audit log lists its own reads, and since 401/403 precede validation (central admin authz, A7) the rejected
        // `limit` calls of the earlier routes are audited too: ask for the largest page so this is still the last one.
        let first = if *route == "/admin/audit/authz" { format!("{route}?limit=500") } else { route.to_string() };
        let (status, v) = get(addr, &token, &first).await;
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
        .map(|m| m["user"]["username"].as_str().unwrap())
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
    assert_eq!(r.status(), 201, "{}", r.text().await.unwrap());
    // Empty body with a JSON content type.
    let r = c
        .post(&url)
        .bearer_auth(&token)
        .header("content-type", "application/json")
        .body("")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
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

fn ids(pages: &[Vec<Value>], key: &str) -> Vec<String> {
    pages
        .iter()
        .flatten()
        .map(|r| r[key].as_str().unwrap().to_string())
        .collect()
}

/// Tasks, schedules and services share one `created_at`, so only the `id` tie-break orders them: a walk by 2 must
/// still return every row exactly once, in exactly that order (tasks and schedules newest-first = id DESC, services
/// oldest-first = id ASC).
#[tokio::test]
async fn keyset_lists_with_identical_created_at_page_each_row_once_in_tie_break_order() {
    use common::{create_task_row, seed_service, SeedService};
    use kubeclaw_store::conversation::load_or_create_conversation;
    use kubeclaw_store::schedule::Trigger;
    use kubeclaw_store::PrincipalId;
    use kubeclaw_test_support::fixtures::{insert_channel, insert_schedule};

    let (pool, _g, addr, token) = setup().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    insert_channel(&pool, "chan-a", "none").await;
    load_or_create_conversation(&pool, "chan-a", "c1")
        .await
        .unwrap();
    for i in 0..5 {
        create_task_row(
            &pool,
            PrincipalId(alice),
            "chan-a",
            "c1",
            "echo",
            &format!("t-{i}"),
            None,
        )
        .await;
        insert_schedule(
            &pool,
            alice,
            "chan-a",
            &format!("conv-{i}"),
            "p",
            Trigger::Cron("0 0 * * * *".into()),
        )
        .await;
        seed_service(
            &pool,
            &SeedService {
                id: uuid::Uuid::new_v4(),
                name: &format!("svc-{i}"),
                owner: Some(alice),
                scope: "per_user",
                status: "active",
                shared_secret: None,
            },
        )
        .await;
    }
    sqlx::query(
        "UPDATE task SET created_at = '2026-01-01T00:00:00Z', deadline_at = '2026-01-01T01:00:00Z'",
    )
    .execute(&pool)
    .await
    .unwrap();
    for table in ["schedule", "service"] {
        sqlx::query(&format!(
            "UPDATE {table} SET created_at = '2026-01-01T00:00:00Z'"
        ))
        .execute(&pool)
        .await
        .unwrap();
    }
    for (path, descending) in [
        ("/admin/tasks", true),
        ("/admin/schedules", true),
        ("/admin/services", false),
    ] {
        let pages = walk(addr, &token, path, 2).await;
        assert_eq!(
            pages.iter().map(Vec::len).collect::<Vec<_>>(),
            vec![2, 2, 1],
            "{path}"
        );
        let got = ids(&pages, "id");
        let mut expected = got.clone();
        expected.sort();
        if descending {
            expected.reverse();
        }
        assert_eq!(
            got, expected,
            "{path}: ordered by id within equal timestamps"
        );
        let mut uniq = got.clone();
        uniq.dedup();
        assert_eq!(uniq.len(), 5, "{path}: each row once");
        assert_eq!(
            got,
            ids(&walk(addr, &token, path, 500).await, "id"),
            "{path}: same as unpaged"
        );
    }
}

#[tokio::test]
async fn audit_pages_newest_first_and_a_filter_survives_the_cursor() {
    let (_pool, _g, addr, token) = setup().await;
    // Each of these writes an allow row for resource admin:users (the grant check).
    for _ in 0..6 {
        assert_eq!(get(addr, &token, "/admin/users").await.0, 200);
    }
    let path = "/admin/audit/authz?resource=admin:users&verdict=allow";
    let unpaged = walk(addr, &token, path, 500).await;
    let all = ids_i64(&unpaged);
    assert!(all.len() >= 6, "{all:?}");
    assert!(all.windows(2).all(|w| w[0] > w[1]), "newest first: {all:?}");
    let pages = walk(addr, &token, path, 2).await;
    assert!(pages[..pages.len() - 1].iter().all(|p| p.len() == 2));
    assert_eq!(
        ids_i64(&pages),
        all,
        "filter + cursor: same rows, each once"
    );
    assert!(pages
        .iter()
        .flatten()
        .all(|r| r["resource"] == "admin:users" && r["verdict"] == "allow"));
}

fn ids_i64(pages: &[Vec<Value>]) -> Vec<i64> {
    pages
        .iter()
        .flatten()
        .map(|r| r["id"].as_i64().unwrap())
        .collect()
}

#[tokio::test]
async fn identity_filters_and_cursor_compose() {
    let (pool, _g, addr, token) = setup().await;
    for (inst, subj, flagged) in [
        ("dev-a", "1", true),
        ("dev-a", "2", true),
        ("dev-a", "3", true),
        ("dev-a", "4", false),
        ("dev-b", "1", true),
    ] {
        let user = format!("u-{inst}-{subj}");
        insert_user(&pool, &user, None, "active").await;
        kubeclaw_store::identity::link_identity(&pool, &format!("channel:{inst}"), subj, &user)
            .await
            .unwrap();
        if flagged {
            kubeclaw_store::identity::mark_needs_relink(&pool, &format!("channel:{inst}"), subj)
                .await
                .unwrap();
        }
    }
    let pages = walk(
        addr,
        &token,
        "/admin/identities?needs_relink=true&channel_instance=dev-a",
        2,
    )
    .await;
    assert_eq!(pages.iter().map(Vec::len).collect::<Vec<_>>(), vec![2, 1]);
    assert_eq!(ids(&pages, "subject"), vec!["1", "2", "3"]);
    assert!(pages
        .iter()
        .flatten()
        .all(|r| r["provider"] == "channel:dev-a" && r["needs_relink"] == true));
    let healthy = walk(
        addr,
        &token,
        "/admin/identities?needs_relink=false&channel_instance=dev-a",
        1,
    )
    .await;
    assert_eq!(ids(&healthy, "subject"), vec!["4"]);
}

#[tokio::test]
async fn a_cursor_from_another_list_or_with_a_forged_timestamp_is_a_400_not_a_500() {
    use base64::Engine;
    let (_pool, _g, addr, token) = setup().await;
    for _ in 0..3 {
        get(addr, &token, "/admin/users").await;
    }
    let (_, audit) = get(addr, &token, "/admin/audit/authz?limit=1").await;
    let audit_cursor = audit["next_cursor"]
        .as_str()
        .expect("more audit rows")
        .to_string();
    for route in [
        "/admin/tasks",
        "/admin/schedules",
        "/admin/services",
        "/admin/identities",
        "/admin/users",
    ] {
        let sep = "?";
        let (status, v) = get(addr, &token, &format!("{route}{sep}cursor={audit_cursor}")).await;
        // The audit cursor holds one numeric element: only the single-element lists can even parse it, and users
        // treats it as a username (an empty page), never a 500.
        assert!(
            status == 400 || (route == "/admin/users" && status == 200),
            "{route}: {status} {v}"
        );
    }
    let forged = |micros: &str| {
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&[micros, &uuid::Uuid::new_v4().to_string()]).unwrap())
    };
    for route in ["/admin/tasks", "/admin/schedules", "/admin/services"] {
        for m in ["9223372036854775807", "-9223372036854775808"] {
            let (status, v) = get(addr, &token, &format!("{route}?cursor={}", forged(m))).await;
            assert_eq!(
                (status, v["field"].as_str()),
                (400, Some("cursor")),
                "{route} {m}"
            );
        }
    }
    // A two-part cursor on a one-part list is refused too.
    let two = forged("1");
    assert_eq!(
        get(addr, &token, &format!("/admin/users?cursor={two}"))
            .await
            .0,
        400
    );
}
