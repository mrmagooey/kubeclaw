//! `GET /admin/schedules` and `DELETE /admin/schedules/:id` (G2 spec §5.2).
mod common;

use common::{http_login, shared_log_buf, spawn_admin_server};
use kubeclaw_store::schedule::Trigger;
use kubeclaw_store::seed_admin;
use kubeclaw_test_support::fixtures::{
    grant_role_verb, insert_local_user, insert_schedule, insert_user,
};
use serde_json::Value;

fn trig() -> Trigger {
    Trigger::Cron("0 0 * * * *".into())
}

#[tokio::test]
async fn admin_schedules_require_their_own_grant() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    insert_schedule(&pool, alice, "chan-a", "conv-1", "p", trig()).await;
    // A user who can administer quotas but not schedules.
    let quota_admin = insert_local_user(&pool, "quota-admin", "pw-quota-admin").await;
    grant_role_verb(
        &pool,
        "user",
        &quota_admin.to_string(),
        "admin",
        "admin:quota",
    )
    .await;
    let sched_admin = insert_local_user(&pool, "sched-admin", "pw-sched-admin").await;
    grant_role_verb(
        &pool,
        "user",
        &sched_admin.to_string(),
        "admin",
        "admin:schedules",
    )
    .await;
    seed_admin(&pool, "root", "pw-root-admin-1").await.unwrap();
    let addr = spawn_admin_server(pool.clone()).await;
    let c = reqwest::Client::new();
    let url = format!("http://{addr}/admin/schedules");

    // No token: 401.
    assert_eq!(c.get(&url).send().await.unwrap().status(), 401);
    // Wrong grant: 403 (positive controls follow).
    let t = http_login(addr, "quota-admin", "pw-quota-admin").await;
    assert_eq!(
        c.get(&url).bearer_auth(&t).send().await.unwrap().status(),
        403
    );
    let t_del = http_login(addr, "quota-admin", "pw-quota-admin").await;
    assert_eq!(
        c.post(format!("{url}/{}/cancel", uuid::Uuid::new_v4()))
            .bearer_auth(&t_del)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    // The dedicated grant and the bootstrap admin's `admin:*` both work.
    let t = http_login(addr, "sched-admin", "pw-sched-admin").await;
    assert_eq!(
        c.get(&url).bearer_auth(&t).send().await.unwrap().status(),
        200
    );
    let t = http_login(addr, "root", "pw-root-admin-1").await;
    assert_eq!(
        c.get(&url).bearer_auth(&t).send().await.unwrap().status(),
        200
    );
}

#[tokio::test]
async fn list_shape_filters_pagination_and_validation() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    let bob = insert_user(&pool, "bob", None, "active").await;
    let mut ids = Vec::new();
    for i in 0..5 {
        let owner = if i % 2 == 0 { alice } else { bob };
        let id = insert_schedule(
            &pool,
            owner,
            "chan-a",
            &format!("conv-{i}"),
            &format!("payload-{i}"),
            trig(),
        )
        .await;
        sqlx::query(
            "UPDATE schedule SET created_at = now() - make_interval(mins => $2::int) WHERE id = $1",
        )
        .bind(id.0)
        .bind(100 - i)
        .execute(&pool)
        .await
        .unwrap();
        ids.push(id);
    }
    seed_admin(&pool, "root", "pw-root-admin-1").await.unwrap();
    let addr = spawn_admin_server(pool.clone()).await;
    let t = http_login(addr, "root", "pw-root-admin-1").await;
    let c = reqwest::Client::new();
    let get = |q: &str| {
        let req = c
            .get(format!("http://{addr}/admin/schedules{q}"))
            .bearer_auth(&t);
        async move { req.send().await.unwrap() }
    };

    let body: Value = get("").await.json().await.unwrap();
    assert!(body["next_cursor"].is_null());
    let rows = body["items"].as_array().unwrap();
    assert_eq!(rows.len(), 5);
    let first = &rows[0];
    assert_eq!(first["id"], ids[4].0.to_string());
    for key in [
        "user",
        "channel_instance",
        "conversation_ref",
        "trigger",
        "next_fire_at",
        "payload",
        "status",
        "failed_reason",
        "pending_delivery",
        "created_at",
        "cancelled_at",
        "cancelled_by",
    ] {
        assert!(first.get(key).is_some(), "missing {key}");
    }
    assert_eq!(first["status"], "active");
    assert_eq!(
        first["trigger"],
        serde_json::json!({ "cron": "0 0 * * * *" })
    );
    assert_eq!(
        first["payload"], "payload-4",
        "the admin view is not truncated"
    );

    // principal filter (username) + pagination with has_more.
    let bobs: Value = get("?user=bob").await.json().await.unwrap();
    assert_eq!(bobs["items"].as_array().unwrap().len(), 2);
    assert!(bobs["items"]
        .as_array()
        .unwrap()
        .iter()
        .all(|s| s["user"]["username"] == "bob"));
    // Three pages of 2/2/1 return every row exactly once, newest first.
    let mut seen: Vec<String> = Vec::new();
    let mut cursor: Option<String> = None;
    let mut sizes = Vec::new();
    loop {
        let q = match &cursor {
            Some(c) => format!("?limit=2&cursor={c}"),
            None => "?limit=2".to_string(),
        };
        let page: Value = get(&q).await.json().await.unwrap();
        let items = page["items"].as_array().unwrap();
        sizes.push(items.len());
        seen.extend(items.iter().map(|r| r["id"].as_str().unwrap().to_string()));
        match page["next_cursor"].as_str() {
            Some(c) => cursor = Some(c.to_string()),
            None => break,
        }
    }
    assert_eq!(sizes, vec![2, 2, 1]);
    let expected: Vec<String> = ids.iter().rev().map(|i| i.0.to_string()).collect();
    assert_eq!(seen, expected);

    // validation / 404
    assert_eq!(get("?limit=0").await.status(), 400);
    assert_eq!(get("?limit=501").await.status(), 400);
    assert_eq!(get("?cursor=%21%21").await.status(), 400);
    assert_eq!(get("?user=nobody").await.status(), 404);
    assert_eq!(
        get("?limit=500").await.status(),
        200,
        "positive control for the bound"
    );
}

#[tokio::test]
async fn delete_cancels_idempotently_audits_the_operator_and_hides_from_the_default_list() {
    let buf = shared_log_buf();
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    let id = insert_schedule(&pool, alice, "chan-a", "conv-1", "p", trig()).await;
    let root = seed_admin(&pool, "root", "pw-root-admin-1").await.unwrap();
    let addr = spawn_admin_server(pool.clone()).await;
    let t = http_login(addr, "root", "pw-root-admin-1").await;
    let c = reqwest::Client::new();
    let del = |id: String| {
        let req = c
            .post(format!("http://{addr}/admin/schedules/{id}/cancel"))
            .bearer_auth(&t);
        async move { req.send().await.unwrap() }
    };

    let first = del(id.0.to_string()).await;
    assert_eq!(first.status(), 200);
    let first: Value = first.json().await.unwrap();
    assert_eq!(
        (first["id"].as_str(), first["status"].as_str()),
        (Some(id.0.to_string().as_str()), Some("cancelled")),
        "{first}"
    );
    assert_eq!(
        first["cancelled_by"]["id"],
        root.0.to_string(),
        "the operator who cancelled is a user reference"
    );
    // Cancelling again is the same schedule, unchanged, 200.
    let again = del(id.0.to_string()).await;
    assert_eq!(again.status(), 200);
    let second: Value = again.json().await.unwrap();
    assert_eq!(second, first);

    assert_eq!(del(uuid::Uuid::new_v4().to_string()).await.status(), 404);
    assert_eq!(del("not-a-uuid".to_string()).await.status(), 400);

    // Durable operator record + the log line.
    let by: String = sqlx::query_scalar("SELECT cancelled_by FROM schedule WHERE id = $1")
        .bind(id.0)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(by, format!("admin:{}", root.0));
    let logs = String::from_utf8_lossy(&buf.lock().unwrap()).to_string();
    let line = logs
        .lines()
        .find(|l| l.contains("admin schedule cancel") && l.contains(&id.0.to_string()))
        .unwrap_or_else(|| panic!("no audit line for the cancel in:\n{logs}"));
    assert!(
        line.contains(&root.0.to_string()),
        "the line names the operator: {line}"
    );
    assert!(
        line.contains("outcome=\"cancelled\"") || line.contains("outcome=cancelled"),
        "{line}"
    );

    // Hidden by default, shown with include_cancelled (positive control).
    let live: Value = c
        .get(format!("http://{addr}/admin/schedules"))
        .bearer_auth(&t)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(live["items"].as_array().unwrap().is_empty());
    let all: Value = c
        .get(format!(
            "http://{addr}/admin/schedules?include_cancelled=true"
        ))
        .bearer_auth(&t)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(all["items"][0]["status"], "cancelled");
    assert_eq!(all["items"][0]["cancelled_by"]["id"], root.0.to_string());
}
