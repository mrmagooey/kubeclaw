//! `GET /admin/tasks`, `GET /admin/tasks/:id`, `POST /admin/tasks/:id/cancel` (G5b spec §11.2).
mod common;

use common::{create_task_row, http_login, spawn_admin_server};
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::seed_admin;
use kubeclaw_store::task;
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{
    grant_role_verb, insert_channel, insert_local_user, insert_user,
};
use serde_json::{json, Value};
use sqlx::PgPool;

/// A task of `echo` on the admin tests' channel `chan-a` (the shared `common::create_task_row`).
async fn task_for(pool: &PgPool, who: uuid::Uuid, conv_ref: &str, ext: &str) -> task::TaskRow {
    create_task_row(
        pool,
        PrincipalId(who),
        "chan-a",
        conv_ref,
        "echo",
        ext,
        None,
    )
    .await
}

#[tokio::test]
async fn admin_tasks_require_their_own_grant() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    insert_channel(&pool, "chan-a", "none").await;
    let t = task_for(&pool, alice, "c1", "t-1").await;
    let quota_admin = insert_local_user(&pool, "quota-admin", "pw-quota-admin").await;
    grant_role_verb(
        &pool,
        "user",
        &quota_admin.to_string(),
        "admin",
        "admin:quota",
    )
    .await;
    let task_admin = insert_local_user(&pool, "task-admin", "pw-task-admin").await;
    grant_role_verb(
        &pool,
        "user",
        &task_admin.to_string(),
        "admin",
        "admin:tasks",
    )
    .await;
    seed_admin(&pool, "root", "pw-root-admin-1").await.unwrap();
    let addr = spawn_admin_server(pool.clone()).await;
    let c = reqwest::Client::new();
    let urls = [
        format!("http://{addr}/admin/tasks"),
        format!("http://{addr}/admin/tasks/{}", t.id.0),
    ];
    for url in &urls {
        assert_eq!(
            c.get(url).send().await.unwrap().status(),
            401,
            "no token: {url}"
        );
        let wrong = http_login(addr, "quota-admin", "pw-quota-admin").await;
        assert_eq!(
            c.get(url)
                .bearer_auth(&wrong)
                .send()
                .await
                .unwrap()
                .status(),
            403,
            "wrong grant: {url}"
        );
    }
    let wrong = http_login(addr, "quota-admin", "pw-quota-admin").await;
    assert_eq!(
        c.post(format!("{}/cancel", urls[1]))
            .bearer_auth(&wrong)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    // Positive controls: the dedicated grant and the bootstrap admin's admin:* both work (mutation 25).
    for (user, pw) in [("task-admin", "pw-task-admin"), ("root", "pw-root-admin-1")] {
        let tok = http_login(addr, user, pw).await;
        for url in &urls {
            assert_eq!(
                c.get(url).bearer_auth(&tok).send().await.unwrap().status(),
                200,
                "{user} {url}"
            );
        }
    }
}

#[tokio::test]
async fn list_shape_filters_pagination_get_with_content_and_delete() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    let bob = insert_user(&pool, "bob", None, "active").await;
    insert_channel(&pool, "chan-a", "none").await;
    let conv = load_or_create_conversation(&pool, "chan-a", "c1")
        .await
        .unwrap();
    let a1 = task_for(&pool, alice, "c1", "a-1").await;
    let a2 = task_for(&pool, alice, "c1", "a-2").await;
    let b1 = task_for(&pool, bob, "c1", "b-1").await;
    task::complete_task(
        &pool,
        "capability",
        "echo",
        "a-2",
        &json!([{"type":"text","text":"the result"}]),
        false,
        task::ResultFiltered::None,
    )
    .await
    .unwrap();
    seed_admin(&pool, "root", "pw-root-admin-1").await.unwrap();
    let addr = spawn_admin_server(pool.clone()).await;
    let tok = http_login(addr, "root", "pw-root-admin-1").await;
    let c = reqwest::Client::new();
    let get = |path: String| {
        let (c, tok) = (c.clone(), tok.clone());
        async move {
            let r = c
                .get(format!("http://{addr}{path}"))
                .bearer_auth(&tok)
                .send()
                .await
                .unwrap();
            (
                r.status().as_u16(),
                r.json::<Value>().await.unwrap_or(Value::Null),
            )
        }
    };
    let (s, v) = get("/admin/tasks".into()).await;
    assert_eq!(s, 200);
    assert_eq!(v["items"].as_array().unwrap().len(), 3);
    assert!(v["next_cursor"].is_null());
    let first = &v["items"][0];
    for k in [
        "id",
        "source",
        "capability",
        "external_id",
        "user",
        "channel_instance",
        "conversation_ref",
        "origin_turn_id",
        "description",
        "status",
        "delivery",
        "delivery_attempts",
        "created_at",
        "deadline_at",
        "ended_at",
        "delivered_at",
        "cancelled_by",
        "result_is_error",
        "result_preview",
        "nested_calls",
    ] {
        assert!(first.get(k).is_some(), "missing {k}: {first}");
    }
    assert!(
        first.get("result_content").is_none(),
        "the list never carries raw content"
    );
    // Filters.
    let (_, v) = get("/admin/tasks?user=bob".into()).await;
    assert_eq!(v["items"].as_array().unwrap().len(), 1);
    assert_eq!(v["items"][0]["id"], b1.id.0.to_string());
    assert_eq!(v["items"][0]["user"]["username"], "bob");
    let (_, v) = get("/admin/tasks?status=completed".into()).await;
    assert_eq!(v["items"].as_array().unwrap().len(), 1);
    assert_eq!(v["items"][0]["result_preview"], "the result");
    assert_eq!(get("/admin/tasks?user=nobody".into()).await.0, 404);
    assert_eq!(get("/admin/tasks?status=bogus".into()).await.0, 400);
    assert_eq!(get("/admin/tasks?limit=0".into()).await.0, 400);
    assert_eq!(get("/admin/tasks?limit=501".into()).await.0, 400);
    assert_eq!(get("/admin/tasks?cursor=%21%21".into()).await.0, 400);
    let (_, v) = get("/admin/tasks?limit=2".into()).await;
    assert_eq!(v["items"].as_array().unwrap().len(), 2);
    assert!(v["next_cursor"].is_string());
    // Ordering (newest first): created a1, a2, b1 => b1, a2, a1; keyset paging follows below.
    let (_, v) = get("/admin/tasks".into()).await;
    let order: Vec<&str> = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        order,
        vec![
            b1.id.0.to_string(),
            a2.id.0.to_string(),
            a1.id.0.to_string()
        ]
    );
    // Keyset paging, one row per page: every row exactly once, newest first, a null cursor at the end.
    let mut seen = Vec::new();
    let mut path = "/admin/tasks?limit=1".to_string();
    loop {
        let (st, v) = get(path.clone()).await;
        assert_eq!(st, 200);
        seen.push(v["items"][0]["id"].as_str().unwrap().to_string());
        match v["next_cursor"].as_str() {
            Some(c) => path = format!("/admin/tasks?limit=1&cursor={c}"),
            None => break,
        }
    }
    assert_eq!(
        seen,
        vec![
            b1.id.0.to_string(),
            a2.id.0.to_string(),
            a1.id.0.to_string()
        ]
    );
    // GET by id: the raw content while retained; 400 for a non-UUID; 404 empty for an unknown id.
    let (s, v) = get(format!("/admin/tasks/{}", a2.id.0)).await;
    assert_eq!(
        (s, v["result_content"].clone()),
        (200, json!([{"type":"text","text":"the result"}]))
    );
    assert_eq!(get("/admin/tasks/not-a-uuid".into()).await.0, 400);
    assert_eq!(
        get(format!("/admin/tasks/{}", uuid::Uuid::new_v4()))
            .await
            .0,
        404
    );
    // After delivery the raw content is gone and the preview stays.
    task::inject_result(&pool, a2.id, conv, &json!([]), &json!([]), None, None)
        .await
        .unwrap();
    let (_, v) = get(format!("/admin/tasks/{}", a2.id.0)).await;
    assert!(v["result_content"].is_null());
    assert_eq!(v["result_preview"], "the result");
    assert!(v["result_pruned_at"].is_null(), "null normally: {v}");
    // After a retention prune of an undeliverable task: content cleared, preview kept, result_pruned_at set (list and GET alike).
    let a3 = task_for(&pool, alice, "c1", "t-prune").await;
    task::complete_task(&pool, "capability", "echo", "t-prune", &json!([{"type":"text","text":"old result"}]), false, task::ResultFiltered::None)
        .await
        .unwrap();
    let (s, v) = get(format!("/admin/tasks/{}", a3.id.0)).await;
    assert_eq!((s, v["result_pruned_at"].is_null()), (200, true));
    sqlx::query("UPDATE task SET delivery_status = 'undeliverable', ended_at = now() - interval '40 days' WHERE id = $1")
        .bind(a3.id.0)
        .execute(&pool)
        .await
        .unwrap();
    let n = kubeclaw_store::retention::prune_task_results_batch(&pool, std::time::Duration::from_secs(30 * 86400), 10).await.unwrap();
    assert_eq!(n, 1);
    let (_, v) = get(format!("/admin/tasks/{}", a3.id.0)).await;
    assert!(v["result_content"].is_null());
    assert_eq!(v["result_preview"], "old result");
    assert!(v["result_pruned_at"].as_str().is_some(), "{v}");
    // POST cancel: running => cancelled; again => the same task unchanged; finished => its actual status; unknown 404; malformed 400.
    let del = |id: String| {
        let (c, tok) = (c.clone(), tok.clone());
        async move {
            let r = c
                .post(format!("http://{addr}/admin/tasks/{id}/cancel"))
                .bearer_auth(&tok)
                .send()
                .await
                .unwrap();
            (
                r.status().as_u16(),
                r.json::<Value>().await.unwrap_or(Value::Null),
            )
        }
    };
    let (s, v) = del(a1.id.0.to_string()).await;
    assert_eq!((s, v["status"].clone(), v["id"].clone()), (200, json!("cancelled"), json!(a1.id.0.to_string())));
    let root: uuid::Uuid = sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = 'root'"#)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        task::get_task(&pool, a1.id)
            .await
            .unwrap()
            .unwrap()
            .cancelled_by,
        Some(format!("admin:{root}"))
    );
    let (_, v) = del(a1.id.0.to_string()).await;
    assert_eq!(v["status"], json!("cancelled"));
    assert_eq!(v["cancelled_by"]["id"], json!(root.to_string()));
    let (_, v) = del(a2.id.0.to_string()).await;
    assert_eq!(v["status"], json!("completed"));
    assert_eq!(del(uuid::Uuid::new_v4().to_string()).await.0, 404);
    assert_eq!(del("nope".into()).await.0, 400);
    // The admin cancel is audited under the task resource, naming the operator.
    let audit: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE resource = $1 AND reason LIKE $2",
    )
    .bind(format!("task:{}", a1.id.0))
    .bind(format!("task cancelled by admin {root}%"))
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(audit, 1);
}

#[tokio::test]
async fn the_admin_task_json_shows_the_group_or_null() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    insert_channel(&pool, "chan-a", "none").await;
    let conv = load_or_create_conversation(&pool, "chan-a", "c1").await.unwrap();
    let a = task_for(&pool, alice, "c1", "g-1").await;
    let b = task_for(&pool, alice, "c1", "g-2").await;
    let lone = task_for(&pool, alice, "c1", "g-3").await;
    let out = kubeclaw_store::task_group::join_group(&pool, PrincipalId(alice), "chan-a", "c1", conv, &[a.id, b.id], 3600)
        .await
        .unwrap();
    let kubeclaw_store::task_group::JoinOutcome::Joined { group } = out else { panic!("{out:?}") };
    seed_admin(&pool, "root", "pw-root-admin-1").await.unwrap();
    let addr = spawn_admin_server(pool.clone()).await;
    let tok = http_login(addr, "root", "pw-root-admin-1").await;
    let get = |id: uuid::Uuid| {
        let (tok, c) = (tok.clone(), reqwest::Client::new());
        async move {
            c.get(format!("http://{addr}/admin/tasks/{id}")).bearer_auth(tok).send().await.unwrap().json::<Value>().await.unwrap()
        }
    };
    assert_eq!(get(a.id.0).await["group"], group.to_string());
    assert_eq!(get(b.id.0).await["group"], group.to_string());
    assert!(get(lone.id.0).await["group"].is_null(), "positive control: an ungrouped task shows null");
}

#[tokio::test]
async fn admin_tasks_parent_filter_and_view() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    insert_channel(&pool, "chan-a", "none").await;
    let conv = load_or_create_conversation(&pool, "chan-a", "c1").await.unwrap();
    let parent = task_for(&pool, alice, "c1", "parent-1").await;
    let other = task_for(&pool, alice, "c1", "parent-2").await;
    let child = |parent: &task::TaskRow| {
        let (pool, id) = (pool.clone(), uuid::Uuid::new_v4());
        let parent = parent.id.0;
        async move {
            sqlx::query(
                "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
                 conversation_ref, conversation_id, origin_turn_id, description, deadline_at, parent_task_id) \
                 VALUES ($1, 'agent', 'general', $2, $2, $3, 'chan-a', 'c1', $4, 't0', 'child', now() + interval '1 hour', $5)",
            )
            .bind(id)
            .bind(format!("agent:{id}"))
            .bind(alice)
            .bind(conv.0)
            .bind(parent)
            .execute(&pool)
            .await
            .unwrap();
            id
        }
    };
    let kid = child(&parent).await;
    let _other_kid = child(&other).await;
    seed_admin(&pool, "root", "pw-root-admin-1").await.unwrap();
    let addr = spawn_admin_server(pool.clone()).await;
    let tok = http_login(addr, "root", "pw-root-admin-1").await;
    let get = |path: String| {
        let (tok, c) = (tok.clone(), reqwest::Client::new());
        async move {
            let r = c.get(format!("http://{addr}{path}")).bearer_auth(tok).send().await.unwrap();
            (r.status().as_u16(), r.json::<Value>().await.unwrap())
        }
    };
    let (st, v) = get(format!("/admin/tasks?parent_task={}", parent.id.0)).await;
    assert_eq!(st, 200, "{v}");
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{v}");
    assert_eq!(items[0]["id"], kid.to_string());
    let want = json!({"id": parent.id.0.to_string(), "external_id": "parent-1"});
    assert_eq!(items[0]["parent_task"], want);
    let (_, one) = get(format!("/admin/tasks/{kid}")).await;
    assert_eq!(one["parent_task"], want, "the detail view shows the parent too");
    let (_, v) = get("/admin/tasks".into()).await;
    let parent_json = v["items"].as_array().unwrap().iter().find(|i| i["id"] == parent.id.0.to_string()).unwrap();
    assert!(parent_json["parent_task"].is_null(), "a task that is not a child shows null: {parent_json}");
    let (st, v) = get("/admin/tasks?parent_task=nope".into()).await;
    assert_eq!((st, v["code"].as_str(), v["field"].as_str()), (400, Some("invalid_id"), Some("parent_task")), "{v}");
}

#[tokio::test]
async fn the_admin_task_view_shows_budget_and_spent() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    insert_channel(&pool, "chan-a", "none").await;
    let both = task_for(&pool, alice, "c1", "b-both").await;
    let one = task_for(&pool, alice, "c1", "b-one").await;
    let plain = task_for(&pool, alice, "c1", "b-none").await;
    let job = common::create_job_row(&pool, PrincipalId(alice), "chan-a", "c1", "scan", None).await;
    for (id, tokens, cost, st, sc) in [(both.id.0, Some(1000_i64), Some(2000_i64), 7_i64, 9_i64), (one.id.0, Some(500), None, 3, 0)] {
        sqlx::query("UPDATE task SET budget_tokens = $2, budget_cost_microusd = $3, spent_tokens = $4, spent_cost_microusd = $5 WHERE id = $1")
            .bind(id)
            .bind(tokens)
            .bind(cost)
            .bind(st)
            .bind(sc)
            .execute(&pool)
            .await
            .unwrap();
    }
    seed_admin(&pool, "root", "pw-root-admin-1").await.unwrap();
    let addr = spawn_admin_server(pool.clone()).await;
    let tok = http_login(addr, "root", "pw-root-admin-1").await;
    let c = reqwest::Client::new();
    let get = |path: String| {
        let (tok, c) = (tok.clone(), c.clone());
        async move { c.get(format!("http://{addr}{path}")).bearer_auth(tok).send().await.unwrap().json::<Value>().await.unwrap() }
    };
    let v = get(format!("/admin/tasks/{}", both.id.0)).await;
    assert_eq!(v["budget"], json!({"tokens": 1000, "cost_microusd": 2000}));
    assert_eq!(v["spent"], json!({"tokens": 7, "cost_microusd": 9}));
    let v = get(format!("/admin/tasks/{}", one.id.0)).await;
    assert_eq!(v["budget"], json!({"tokens": 500, "cost_microusd": null}), "one member NULL stays null");
    assert_eq!(v["spent"], json!({"tokens": 3, "cost_microusd": 0}));
    for id in [plain.id.0, job.id.0] {
        let v = get(format!("/admin/tasks/{id}")).await;
        assert!(v["budget"].is_null() && v["spent"].is_null(), "{v}");
        assert!(v.as_object().unwrap().contains_key("budget") && v.as_object().unwrap().contains_key("spent"), "the members are present as null");
    }
    // The list items are the same object.
    let list = get("/admin/tasks?limit=50".to_string()).await;
    let item = list["items"].as_array().unwrap().iter().find(|i| i["id"] == both.id.0.to_string()).expect("listed");
    assert_eq!(item["budget"], json!({"tokens": 1000, "cost_microusd": 2000}));
    assert_eq!(item["spent"], json!({"tokens": 7, "cost_microusd": 9}));
}

/// A running `kubeclaw-tool-call` task: a direct tool call's task.
async fn tool_call_task(pool: &PgPool, who: uuid::Uuid, ext: &str) -> task::TaskRow {
    let t = task_for(pool, who, "c1", ext).await;
    sqlx::query("UPDATE task SET source = 'agent', capability = $2, external_id = 'agent:' || id::text, external_key = 'agent:' || id::text, progress_note = 'half way', progress_at = now() WHERE id = $1")
        .bind(t.id.0)
        .bind(kubeclaw_store::agent_run::TOOL_CALL_PROFILE)
        .execute(pool)
        .await
        .unwrap();
    t
}

struct Tasks {
    addr: std::net::SocketAddr,
    tok: String,
    c: reqwest::Client,
}

impl Tasks {
    async fn get(&self, path: &str) -> Value {
        self.c.get(format!("http://{}{path}", self.addr)).bearer_auth(&self.tok).send().await.unwrap().json().await.unwrap()
    }
    async fn cancel(&self, id: uuid::Uuid) -> Value {
        self.c.post(format!("http://{}/admin/tasks/{id}/cancel", self.addr)).bearer_auth(&self.tok).send().await.unwrap().json().await.unwrap()
    }
}

async fn tasks_world(pool: &PgPool) -> Tasks {
    seed_admin(pool, "root", "pw-root-admin-1").await.unwrap();
    let addr = spawn_admin_server(pool.clone()).await;
    let tok = http_login(addr, "root", "pw-root-admin-1").await;
    Tasks { addr, tok, c: reqwest::Client::new() }
}

#[tokio::test]
async fn the_admin_task_view_shows_progress_and_cancel_reason() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    insert_channel(&pool, "chan-a", "none").await;
    let noted = task_for(&pool, alice, "c1", "p-noted").await;
    let quiet = task_for(&pool, alice, "c1", "p-quiet").await;
    let timed = task_for(&pool, alice, "c1", "p-timed").await;
    sqlx::query("UPDATE task SET progress_note = 'indexing 40%', progress_at = '2026-12-01T10:00:00Z' WHERE id = $1")
        .bind(noted.id.0)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE task SET status = 'timed_out', delivery_status = 'pending', ended_at = now() WHERE id = $1").bind(timed.id.0).execute(&pool).await.unwrap();
    let w = tasks_world(&pool).await;

    let v = w.get(&format!("/admin/tasks/{}", noted.id.0)).await;
    assert_eq!(v["progress"], "indexing 40%", "{v}");
    assert_eq!(v["progress_at"], "2026-12-01T10:00:00.000Z", "{v}");
    let list = w.get("/admin/tasks?limit=50").await;
    let item = |id: uuid::Uuid| list["items"].as_array().unwrap().iter().find(|i| i["id"] == id.to_string()).expect("listed").clone();
    assert_eq!(item(noted.id.0)["progress"], "indexing 40%");
    assert_eq!(item(noted.id.0)["progress_at"], "2026-12-01T10:00:00.000Z");
    let v = w.get(&format!("/admin/tasks/{}", quiet.id.0)).await;
    assert!(v["progress"].is_null() && v["progress_at"].is_null(), "{v}");
    assert!(v.as_object().unwrap().contains_key("progress") && v.as_object().unwrap().contains_key("progress_at"), "present as null");
    assert!(v["cancel_reason"].is_null(), "{v}");

    // The cancel answer carries the progress, the stored reason and the cancelling user as a reference object.
    let v = w.cancel(noted.id.0).await;
    assert_eq!(v["status"], "cancelled", "{v}");
    assert_eq!(v["progress"], "indexing 40%", "{v}");
    assert_eq!(v["cancel_reason"], "cancelled", "{v}");
    assert!(v["cancelled_by"].is_object(), "cancelled_by stays a user reference object: {v}");
    let v = w.get(&format!("/admin/tasks/{}", noted.id.0)).await;
    assert_eq!(v["cancel_reason"], "cancelled");
    assert!(v["cancelled_by"].is_object(), "{v}");

    // A timed-out task carries no cancel reason.
    let v = w.get(&format!("/admin/tasks/{}", timed.id.0)).await;
    assert_eq!(v["status"], "timed_out");
    assert!(v["cancel_reason"].is_null(), "{v}");
}

#[tokio::test]
async fn a_tool_call_task_omits_progress_keys() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    insert_channel(&pool, "chan-a", "none").await;
    let t = tool_call_task(&pool, alice, "tc-1").await;
    let w = tasks_world(&pool).await;
    let list = w.get("/admin/tasks?limit=50").await;
    let listed = list["items"].as_array().unwrap().iter().find(|i| i["id"] == t.id.0.to_string()).expect("listed").clone();
    let detail = w.get(&format!("/admin/tasks/{}", t.id.0)).await;
    let cancelled = w.cancel(t.id.0).await;
    for v in [&listed, &detail, &cancelled] {
        let m = v.as_object().unwrap();
        for k in ["progress", "progress_at", "description", "result_preview", "result_content"] {
            assert!(!m.contains_key(k), "a tool call's task omits {k}: {v}");
        }
        assert!(m.contains_key("cancel_reason"), "{v}");
    }
    assert_eq!(cancelled["cancel_reason"], "cancelled", "{cancelled}");
}

#[tokio::test]
async fn the_task_list_and_detail_have_the_same_keys() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    insert_channel(&pool, "chan-a", "none").await;
    let t = task_for(&pool, alice, "c1", "k-1").await;
    let w = tasks_world(&pool).await;
    let list = w.get("/admin/tasks?limit=50").await;
    let item = list["items"].as_array().unwrap().iter().find(|i| i["id"] == t.id.0.to_string()).unwrap().clone();
    let detail = w.get(&format!("/admin/tasks/{}", t.id.0)).await;
    let keys = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<std::collections::BTreeSet<_>>();
    let mut want = keys(&item);
    want.insert("result_content".to_string());
    assert_eq!(keys(&detail), want, "the detail is the list item plus result_content");
    for k in ["progress", "progress_at", "cancel_reason"] {
        assert!(keys(&item).contains(k), "{k}");
    }
}

#[tokio::test]
async fn task_object_has_progress_and_cancel_reason_keys() {
    // The object is built by one function for every admin task view; the cancelled and the plain row both carry the three keys.
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    insert_channel(&pool, "chan-a", "none").await;
    let t = task_for(&pool, alice, "c1", "o-1").await;
    let w = tasks_world(&pool).await;
    let v = w.get(&format!("/admin/tasks/{}", t.id.0)).await;
    for k in ["progress", "progress_at", "cancel_reason"] {
        assert!(v.as_object().unwrap().contains_key(k), "{k}: {v}");
    }
}

#[tokio::test]
async fn task_object_has_both_new_keys_always() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    insert_channel(&pool, "chan-a", "none").await;
    let plain = task_for(&pool, alice, "c1", "n-plain").await;
    let tool = tool_call_task(&pool, alice, "n-tool").await;
    let w = tasks_world(&pool).await;
    let list = w.get("/admin/tasks?limit=50").await;
    for id in [plain.id.0, tool.id.0] {
        let item = list["items"].as_array().unwrap().iter().find(|i| i["id"] == id.to_string()).expect("listed").clone();
        let detail = w.get(&format!("/admin/tasks/{id}")).await;
        for v in [&item, &detail] {
            for k in ["cancelled_by_capability", "cancel_note"] {
                assert!(v.as_object().unwrap().contains_key(k), "{k}: {v}");
                assert!(v[k].is_null(), "{k}: {v}");
            }
        }
    }
    let cancelled = w.cancel(plain.id.0).await;
    for k in ["cancelled_by_capability", "cancel_note"] {
        assert!(cancelled[k].is_null() && cancelled.as_object().unwrap().contains_key(k), "{k}: {cancelled}");
    }
}

#[tokio::test]
async fn a_self_cancelled_task_shows_the_capability_and_the_note() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    insert_channel(&pool, "chan-a", "none").await;
    let mine = task_for(&pool, alice, "c1", "sc-1").await;
    let other = task_for(&pool, alice, "c1", "sc-2").await;
    let w = tasks_world(&pool).await;
    assert!(matches!(
        task::cancel_by_capability(&pool, "echo", "sc-1", Some("the plan changed"), task::ResultFiltered::None).await.unwrap(),
        task::CapabilityCancelOutcome::Cancelled(_)
    ));
    let list = w.get("/admin/tasks?limit=50").await;
    let item = |id: uuid::Uuid| list["items"].as_array().unwrap().iter().find(|i| i["id"] == id.to_string()).expect("listed").clone();
    let detail = w.get(&format!("/admin/tasks/{}", mine.id.0)).await;
    for v in [item(mine.id.0), detail] {
        assert_eq!(v["status"], "cancelled", "{v}");
        assert!(v["cancelled_by"].is_null(), "{v}");
        assert_eq!(v["cancelled_by_capability"], "echo", "{v}");
        assert_eq!(v["cancel_note"], "the plan changed", "{v}");
        assert_eq!(v["cancel_reason"], "cancelled", "{v}");
        assert_eq!(v["delivery"], "pending", "{v}");
    }
    let v = item(other.id.0);
    assert!(v["cancelled_by_capability"].is_null() && v["cancel_note"].is_null(), "{v}");
}

#[tokio::test]
async fn a_child_cancelled_through_the_agent_runs_route_reads_capability() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    insert_channel(&pool, "chan-a", "none").await;
    let parent = task_for(&pool, alice, "c1", "par-1").await;
    let child = task_for(&pool, alice, "c1", "child-1").await;
    sqlx::query("UPDATE task SET source = 'agent', capability = 'general', external_id = 'agent:' || id::text, external_key = 'agent:' || id::text, parent_task_id = $2 WHERE id = $1")
        .bind(child.id.0)
        .bind(parent.id.0)
        .execute(&pool)
        .await
        .unwrap();
    task::cancel_task_labelled(&pool, child.id, PrincipalId(alice), "capability:echo", "capability:echo")
        .await
        .unwrap();
    let w = tasks_world(&pool).await;
    let v = w.get(&format!("/admin/tasks/{}", child.id.0)).await;
    assert_eq!(v["cancelled_by_capability"], "echo", "{v}");
    assert!(v["cancel_note"].is_null() && v["cancelled_by"].is_null(), "{v}");
    assert_eq!(v["delivery"], "none", "{v}");
    let p = w.get(&format!("/admin/tasks/{}", parent.id.0)).await;
    assert!(p["cancelled_by_capability"].is_null() && p["status"] == "running", "{p}");
}

/// A task row of any source on `chan-a` / `c1`; `capability` is the capability name, the tool or the profile.
async fn sourced_task(pool: &PgPool, who: uuid::Uuid, conv: uuid::Uuid, source: &str, capability: &str) -> uuid::Uuid {
    let id = uuid::Uuid::new_v4();
    let key = if source == "capability" { format!("ext-{id}") } else { format!("{source}:{id}") };
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
         conversation_ref, conversation_id, origin_turn_id, description, deadline_at) \
         VALUES ($1, $2, $3, $4, $4, $5, 'chan-a', 'c1', $6, 't0', 'd', now() + interval '1 hour')",
    )
    .bind(id)
    .bind(source)
    .bind(capability)
    .bind(key)
    .bind(who)
    .bind(conv)
    .execute(pool)
    .await
    .unwrap();
    id
}

impl Tasks {
    async fn status_get(&self, path: &str) -> (u16, Value) {
        let r = self.c.get(format!("http://{}{path}", self.addr)).bearer_auth(&self.tok).send().await.unwrap();
        (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
    }
    async fn ids(&self, path: &str) -> Vec<String> {
        let (s, v) = self.status_get(path).await;
        assert_eq!(s, 200, "{path}: {v}");
        v["items"].as_array().unwrap().iter().map(|i| i["id"].as_str().unwrap().to_string()).collect()
    }
}

struct Mixed {
    t: Tasks,
    cap_echo: uuid::Uuid,
    cap_other: uuid::Uuid,
    job: uuid::Uuid,
    agent_echo: uuid::Uuid,
    alice: uuid::Uuid,
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
}

async fn mixed() -> Mixed {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    let bob = insert_user(&pool, "bob", None, "active").await;
    insert_channel(&pool, "chan-a", "none").await;
    let conv = load_or_create_conversation(&pool, "chan-a", "c1").await.unwrap().0;
    let cap_echo = sourced_task(&pool, alice, conv, "capability", "echo").await;
    let cap_other = sourced_task(&pool, bob, conv, "capability", "other").await;
    let job = sourced_task(&pool, alice, conv, "job", "some-tool").await;
    // A profile named like the capability: it must not be listed under `capability=echo`.
    let agent_echo = sourced_task(&pool, alice, conv, "agent", "echo").await;
    let t = tasks_world(&pool).await;
    Mixed { t, cap_echo, cap_other, job, agent_echo, alice, pool, _g: g }
}

fn s(id: uuid::Uuid) -> String {
    id.to_string()
}

#[tokio::test]
async fn capability_filter_lists_only_capability_started_tasks_of_that_name() {
    let m = mixed().await;
    assert_eq!(m.t.ids("/admin/tasks?capability=echo").await, vec![s(m.cap_echo)]);
    assert_eq!(m.t.ids("/admin/tasks?capability=other").await, vec![s(m.cap_other)]);
    assert_eq!(m.t.ids("/admin/tasks?capability=echo&source=capability").await, vec![s(m.cap_echo)]);
}

#[tokio::test]
async fn source_filter() {
    let m = mixed().await;
    assert_eq!(m.t.ids("/admin/tasks?source=capability").await, vec![s(m.cap_other), s(m.cap_echo)]);
    assert_eq!(m.t.ids("/admin/tasks?source=job").await, vec![s(m.job)]);
    assert_eq!(m.t.ids("/admin/tasks?source=agent").await, vec![s(m.agent_echo)]);
    let all = m.t.ids("/admin/tasks").await;
    assert_eq!(all, vec![s(m.agent_echo), s(m.job), s(m.cap_other), s(m.cap_echo)]);
}

#[tokio::test]
async fn status_filter_is_still_the_stored_status() {
    let m = mixed().await;
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 hour' WHERE id = $1")
        .bind(m.cap_echo)
        .execute(&m.pool)
        .await
        .unwrap();
    let (_, v) = m.t.status_get(&format!("/admin/tasks/{}", m.cap_echo)).await;
    assert_eq!(v["status"], "running");
    assert!(m.t.ids("/admin/tasks?capability=echo&status=running").await.contains(&s(m.cap_echo)));
    assert!(m.t.ids("/admin/tasks?capability=echo&status=timed_out").await.is_empty());
}

#[tokio::test]
async fn conflicting_parameters_and_invalid_codes() {
    let m = mixed().await;
    let code = |path: &'static str| {
        let t = &m.t;
        async move {
            let (st, v) = t.status_get(path).await;
            (st, v["code"].as_str().map(str::to_string), v["field"].as_str().map(str::to_string))
        }
    };
    let want = |c: &str, f: Option<&str>| (400, Some(c.to_string()), f.map(str::to_string));
    assert_eq!(code("/admin/tasks?source=usage").await, want("invalid_source", Some("source")));
    assert_eq!(code("/admin/tasks?source=").await, want("invalid_source", Some("source")));
    assert_eq!(code("/admin/tasks?capability=Bad%20Name").await, want("invalid_capability", Some("capability")));
    assert_eq!(code("/admin/tasks?capability=").await, want("invalid_capability", Some("capability")));
    assert_eq!(code("/admin/tasks?capability=echo&source=job").await, want("conflicting_parameters", Some("capability")));
    assert_eq!(code("/admin/tasks?capability=echo&source=agent").await, want("conflicting_parameters", Some("capability")));
    assert_eq!(code("/admin/tasks?source=usage&capability=Bad%20Name").await, want("invalid_source", Some("source")));
    assert_eq!(code("/admin/tasks?status=nope&source=usage").await.1.as_deref(), Some("invalid_status"));
    // Validation precedes the user lookup: an unknown user with a bad source is a 400, not a 404.
    assert_eq!(code("/admin/tasks?user=nobody&source=usage").await, want("invalid_source", Some("source")));
    assert_eq!(code("/admin/tasks?user=nobody&capability=echo").await.0, 404);
}

#[tokio::test]
async fn the_filters_need_the_tasks_grant() {
    let m = mixed().await;
    let other = insert_local_user(&m.pool, "quota-admin", "pw-quota-admin").await;
    grant_role_verb(&m.pool, "user", &other.to_string(), "admin", "admin:quota").await;
    let tok = http_login(m.t.addr, "quota-admin", "pw-quota-admin").await;
    for q in ["capability=echo", "source=usage", "capability=Bad%20Name"] {
        let r = m.t.c.get(format!("http://{}/admin/tasks?{q}", m.t.addr)).bearer_auth(&tok).send().await.unwrap();
        assert_eq!(r.status(), 403, "{q}");
    }
}

#[tokio::test]
async fn erased_tasks_are_still_listed_by_the_admin_list() {
    let m = mixed().await;
    sqlx::query(
        "UPDATE task SET conversation_ref = 'erased:principal', cancelled_by = 'system:principal_erased', \
         status = 'cancelled', ended_at = now() WHERE id = $1",
    )
    .bind(m.cap_echo)
    .execute(&m.pool)
    .await
    .unwrap();
    for q in ["", "?capability=echo", "?source=capability"] {
        let (st, v) = m.t.status_get(&format!("/admin/tasks{q}")).await;
        assert_eq!(st, 200);
        let item = v["items"].as_array().unwrap().iter().find(|i| i["id"] == s(m.cap_echo)).unwrap_or_else(|| panic!("{q}: {v}"));
        assert_eq!(item["conversation_ref"], "erased:principal");
    }
}

#[tokio::test]
async fn an_unknown_well_formed_capability_is_an_empty_page() {
    let m = mixed().await;
    let (st, v) = m.t.status_get("/admin/tasks?capability=nobody_has_it").await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["items"], json!([]));
    assert!(v["next_cursor"].is_null());
}

#[tokio::test]
async fn capability_and_user_and_status_compose() {
    let m = mixed().await;
    assert_eq!(m.t.ids("/admin/tasks?capability=echo&user=alice&status=running").await, vec![s(m.cap_echo)]);
    assert!(m.t.ids("/admin/tasks?capability=echo&user=bob&status=running").await.is_empty());
    assert!(m.t.ids("/admin/tasks?capability=echo&user=alice&status=cancelled").await.is_empty());
}

#[tokio::test]
async fn paging_with_a_filter_follows_next_cursor() {
    let m = mixed().await;
    let conv: uuid::Uuid = sqlx::query_scalar("SELECT conversation_id FROM task WHERE id = $1")
        .bind(m.cap_echo)
        .fetch_one(&m.pool)
        .await
        .unwrap();
    let mut want = vec![m.cap_echo];
    for _ in 0..4 {
        want.insert(0, sourced_task(&m.pool, m.alice, conv, "capability", "echo").await);
    }
    let mut got = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let q = match &cursor {
            Some(c) => format!("/admin/tasks?capability=echo&limit=2&cursor={c}"),
            None => "/admin/tasks?capability=echo&limit=2".to_string(),
        };
        let (st, v) = m.t.status_get(&q).await;
        assert_eq!(st, 200, "{v}");
        got.extend(v["items"].as_array().unwrap().iter().map(|i| i["id"].as_str().unwrap().to_string()));
        match v["next_cursor"].as_str() {
            Some(c) => cursor = Some(c.to_string()),
            None => break,
        }
    }
    assert_eq!(got, want.into_iter().map(s).collect::<Vec<_>>());
}
