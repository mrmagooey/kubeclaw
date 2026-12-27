//! `GET /admin/tasks/:id/tree`: a task with its child tasks and their runs.
mod common;

use std::time::Duration;

use common::{create_task_row, http_login, spawn_admin_server};
use kubeclaw_store::agent_run::{self, NewRun, RunStatus, StartedBy, TOOL_CALL_PROFILE};
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::seed_admin;
use kubeclaw_store::task;
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{
    grant_role_verb, insert_channel, insert_local_user, insert_user,
};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    alice: Uuid,
    conv: Uuid,
    addr: std::net::SocketAddr,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    insert_channel(&pool, "chan-a", "none").await;
    let conv = load_or_create_conversation(&pool, "chan-a", "c1")
        .await
        .unwrap()
        .0;
    seed_admin(&pool, "root", "pw-root-admin-1").await.unwrap();
    let addr = spawn_admin_server(pool.clone()).await;
    World {
        pool,
        _g: g,
        alice,
        conv,
        addr,
    }
}

impl World {
    async fn root_task(&self, ext: &str) -> task::TaskRow {
        create_task_row(
            &self.pool,
            PrincipalId(self.alice),
            "chan-a",
            "c1",
            "echo",
            ext,
            None,
        )
        .await
    }

    /// A child task of `parent` (profile `profile`) with a run of the same id; the run is omitted when `with_run` is false.
    async fn child(
        &self,
        parent: Uuid,
        profile: &str,
        status: &str,
        with_run: bool,
        age_secs: i64,
    ) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
             conversation_ref, conversation_id, origin_turn_id, description, status, deadline_at, parent_task_id, created_at) \
             VALUES ($1, 'agent', $2, $3, $3, $4, 'chan-a', 'c1', $5, 't0', 'child', 'running', now() + interval '1 hour', $6, \
             now() - make_interval(secs => $7))",
        )
        .bind(id)
        .bind(profile)
        .bind(format!("agent:{id}"))
        .bind(self.alice)
        .bind(self.conv)
        .bind(parent)
        .bind(age_secs as f64)
        .execute(&self.pool)
        .await
        .unwrap();
        let end = match status {
            "running" => None,
            "cancelled" => Some("status = 'cancelled', cancelled_by = 'admin:root'"),
            "completed" => Some("status = 'completed', result_preview = 'done', result_is_error = false, delivery_status = 'pending'"),
            other => panic!("status {other}"),
        };
        if let Some(set) = end {
            sqlx::query(&format!(
                "UPDATE task SET {set}, ended_at = now() WHERE id = $1"
            ))
            .bind(id)
            .execute(&self.pool)
            .await
            .unwrap();
        }
        if with_run {
            let new = NewRun {
                id: Some(id),
                profile: profile.into(),
                mode: "background".into(),
                principal: self.alice,
                conversation_id: self.conv,
                channel_instance_id: "chan-a".into(),
                conversation_ref: "c1".into(),
                parent_turn_id: "t0".into(),
                parent_tool_use_id: "tu".into(),
                task_id: Some(id),
                status: RunStatus::Pending,
                profile_snapshot: serde_json::json!({"name": profile}),
                effective_tools: serde_json::json!([]),
                model: None,
                task_text: "do it".into(),
                chain_depth: 0,
                attachments: vec![],
                started_by: StartedBy::Api,
                started_via: None,
                approval_reachable: true,
                run_depth: 0,
                parent_run_id: None,
                api_key: None,
            };
            agent_run::insert(
                &self.pool,
                &new,
                Uuid::new_v4(),
                Duration::from_secs(60),
                None,
            )
            .await
            .unwrap();
        }
        id
    }

    async fn get(&self, user: &str, pw: &str, path: &str) -> (u16, Value) {
        let tok = http_login(self.addr, user, pw).await;
        let r = reqwest::Client::new()
            .get(format!("http://{}{path}", self.addr))
            .bearer_auth(tok)
            .send()
            .await
            .unwrap();
        (
            r.status().as_u16(),
            r.json::<Value>().await.unwrap_or(Value::Null),
        )
    }

    async fn root_get(&self, path: &str) -> (u16, Value) {
        self.get("root", "pw-root-admin-1", path).await
    }
}

#[tokio::test]
async fn the_tree_lists_the_task_its_children_and_their_runs() {
    let w = world().await;
    let root = w.root_task("t-1").await;
    let a = w.child(root.id.0, "general", "running", true, 20).await;
    let b = w.child(root.id.0, "general", "completed", true, 10).await;
    sqlx::query("UPDATE task SET progress_note = 'halfway', progress_at = now() WHERE id = $1")
        .bind(a)
        .execute(&w.pool)
        .await
        .unwrap();
    let (st, v) = w
        .root_get(&format!("/admin/tasks/{}/tree", root.id.0))
        .await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["task"]["id"], root.id.0.to_string());
    assert_eq!(v["truncated"], false);
    let kids = v["children"].as_array().unwrap();
    assert_eq!(kids.len(), 2, "{v}");
    assert_eq!(kids[0]["task_id"], a.to_string(), "oldest first");
    assert_eq!(kids[0]["run_id"], a.to_string());
    assert_eq!(kids[0]["kind"], "agent_run");
    assert_eq!(kids[0]["profile"], "general");
    assert_eq!(kids[0]["status"], "running");
    assert_eq!(kids[0]["run_status"], "pending");
    assert_eq!(kids[0]["progress"], "halfway");
    assert!(kids[0]["progress_at"].is_string());
    assert_eq!(kids[1]["task_id"], b.to_string());
    assert_eq!(kids[1]["status"], "completed");
    assert!(kids[1]["progress"].is_null());
}

#[tokio::test]
async fn a_child_shows_cancel_reason_and_progress() {
    let w = world().await;
    let root = w.root_task("t-1").await;
    let c = w.child(root.id.0, "general", "cancelled", true, 20).await;
    sqlx::query("UPDATE task SET cancel_reason = 'cancelled', ended_at = now() WHERE id = $1")
        .bind(c)
        .execute(&w.pool)
        .await
        .unwrap();
    let r = w.child(root.id.0, "general", "running", false, 10).await;
    sqlx::query("UPDATE task SET progress_note = 'working', progress_at = now() WHERE id = $1")
        .bind(r)
        .execute(&w.pool)
        .await
        .unwrap();
    let (_, v) = w
        .root_get(&format!("/admin/tasks/{}/tree", root.id.0))
        .await;
    let kids = v["children"].as_array().unwrap();
    assert_eq!(kids[0]["cancel_reason"], "cancelled", "{v}");
    assert!(kids[0]["ended_at"].is_string());
    assert!(kids[1]["cancel_reason"].is_null());
    assert_eq!(kids[1]["progress"], "working");
    assert!(
        kids[1]["run_id"].is_null() && kids[1]["run_status"].is_null(),
        "a child without a run: {v}"
    );
}

#[tokio::test]
async fn a_tool_call_child_omits_progress() {
    let w = world().await;
    let root = w.root_task("t-1").await;
    let t = w
        .child(root.id.0, TOOL_CALL_PROFILE, "running", true, 20)
        .await;
    sqlx::query("UPDATE task SET progress_note = 'secret args', progress_at = now() WHERE id = $1")
        .bind(t)
        .execute(&w.pool)
        .await
        .unwrap();
    let (_, v) = w
        .root_get(&format!("/admin/tasks/{}/tree", root.id.0))
        .await;
    let kid = &v["children"][0];
    assert_eq!(kid["kind"], "tool_call", "{v}");
    assert!(
        kid.get("progress").is_none() && kid.get("progress_at").is_none(),
        "{kid}"
    );
    assert!(!v.to_string().contains("secret args"));
}

#[tokio::test]
async fn children_are_capped_at_256_and_truncated_is_true() {
    let w = world().await;
    let over = w.root_task("over").await;
    let exact = w.root_task("exact").await;
    for (parent, n) in [(over.id.0, 257), (exact.id.0, 256)] {
        sqlx::query(
            "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
             conversation_ref, conversation_id, origin_turn_id, description, status, deadline_at, parent_task_id, created_at) \
             SELECT s.id, 'agent', 'general', 'agent:' || s.id::text, 'agent:' || s.id::text, $2, 'chan-a', 'c1', $3, \
             't0', 'child', 'running', now() + interval '1 hour', $1, now() - make_interval(secs => (1000 - s.g)::float8) \
             FROM (SELECT gen_random_uuid() AS id, g FROM generate_series(1, $4::int) g) s",
        )
        .bind(parent)
        .bind(w.alice)
        .bind(w.conv)
        .bind(n)
        .execute(&w.pool)
        .await
        .unwrap();
    }
    let (st, v) = w
        .root_get(&format!("/admin/tasks/{}/tree", over.id.0))
        .await;
    assert_eq!(st, 200);
    let kids = v["children"].as_array().unwrap();
    assert_eq!((kids.len(), v["truncated"].as_bool()), (256, Some(true)));
    let times: Vec<&str> = kids
        .iter()
        .map(|k| k["created_at"].as_str().unwrap())
        .collect();
    assert!(times.windows(2).all(|p| p[0] <= p[1]), "oldest first");
    let (_, v) = w
        .root_get(&format!("/admin/tasks/{}/tree", exact.id.0))
        .await;
    assert_eq!(
        (
            v["children"].as_array().unwrap().len(),
            v["truncated"].as_bool()
        ),
        (256, Some(false))
    );
}

#[tokio::test]
async fn a_tree_needs_both_grants() {
    let w = world().await;
    let root = w.root_task("t-1").await;
    for (name, resources) in [
        ("only-tasks", vec!["admin:tasks"]),
        ("only-runs", vec!["admin:agent_runs"]),
        ("both", vec!["admin:tasks", "admin:agent_runs"]),
    ] {
        let id = insert_local_user(&w.pool, name, &format!("pw-{name}-123456")).await;
        for res in resources {
            grant_role_verb(&w.pool, "user", &id.to_string(), "admin", res).await;
        }
    }
    let path = format!("/admin/tasks/{}/tree", root.id.0);
    assert_eq!(
        w.get("only-tasks", "pw-only-tasks-123456", &path).await.0,
        403
    );
    assert_eq!(
        w.get("only-runs", "pw-only-runs-123456", &path).await.0,
        403
    );
    assert_eq!(w.get("both", "pw-both-123456", &path).await.0, 200);
    let unknown = format!("/admin/tasks/{}/tree", Uuid::new_v4());
    assert_eq!(
        w.get("only-tasks", "pw-only-tasks-123456", &unknown)
            .await
            .0,
        403,
        "the second grant is checked before any row is read"
    );
    assert_eq!(w.get("both", "pw-both-123456", &unknown).await.0, 404);
}

#[tokio::test]
async fn an_unknown_id_is_404_and_a_malformed_one_400() {
    let w = world().await;
    let (st, _) = w
        .root_get(&format!("/admin/tasks/{}/tree", Uuid::new_v4()))
        .await;
    assert_eq!(st, 404);
    let (st, v) = w.root_get("/admin/tasks/nope/tree").await;
    assert_eq!((st, v["code"].as_str()), (400, Some("invalid_id")), "{v}");
}

#[tokio::test]
async fn a_job_task_a_child_run_task_and_a_tool_call_task_as_root_have_no_children() {
    let w = world().await;
    let root = w.root_task("t-1").await;
    let run_child = w.child(root.id.0, "general", "running", true, 5).await;
    let tool = w
        .child(root.id.0, TOOL_CALL_PROFILE, "running", true, 4)
        .await;
    let job = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
         conversation_ref, conversation_id, origin_turn_id, description, deadline_at) \
         VALUES ($1, 'job', 'jobs', $2, $2, $3, 'chan-a', 'c1', $4, 't0', 'a job', now() + interval '1 hour')",
    )
    .bind(job)
    .bind(format!("job:{job}"))
    .bind(w.alice)
    .bind(w.conv)
    .execute(&w.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE task SET progress_note = 'note', progress_at = now() WHERE id = $1")
        .bind(tool)
        .execute(&w.pool)
        .await
        .unwrap();
    for id in [job, run_child, tool] {
        let (st, v) = w.root_get(&format!("/admin/tasks/{id}/tree")).await;
        assert_eq!(st, 200, "{v}");
        assert_eq!(
            (
                v["children"].as_array().map(Vec::len),
                v["truncated"].as_bool()
            ),
            (Some(0), Some(false)),
            "{v}"
        );
    }
    let (_, v) = w.root_get(&format!("/admin/tasks/{tool}/tree")).await;
    for k in ["description", "result_preview", "progress", "progress_at"] {
        assert!(v["task"].get(k).is_none(), "{k} withheld: {v}");
    }
}

#[tokio::test]
async fn a_root_task_object_equals_the_task_detail_object_without_result_content() {
    let w = world().await;
    let root = w.root_task("t-1").await;
    let (_, tree) = w
        .root_get(&format!("/admin/tasks/{}/tree", root.id.0))
        .await;
    let (_, mut detail) = w.root_get(&format!("/admin/tasks/{}", root.id.0)).await;
    assert!(detail
        .as_object_mut()
        .unwrap()
        .remove("result_content")
        .is_some());
    assert_eq!(tree["task"], detail);
}

#[tokio::test]
async fn the_tree_of_a_filtered_listed_task_is_the_same_object() {
    let w = world().await;
    let root = w.root_task("t-1").await;
    w.child(root.id.0, "general", "running", true, 5).await;
    let (st, list) = w
        .get("root", "pw-root-admin-1", "/admin/tasks?capability=echo")
        .await;
    assert_eq!(st, 200, "{list}");
    let item = list["items"][0].clone();
    assert_eq!(item["id"], root.id.0.to_string());
    let (st, tree) = w
        .get(
            "root",
            "pw-root-admin-1",
            &format!("/admin/tasks/{}/tree", root.id.0),
        )
        .await;
    assert_eq!(st, 200, "{tree}");
    let task = &tree["task"];
    let (a, b) = (item.as_object().unwrap(), task.as_object().unwrap());
    for k in a.keys() {
        assert!(b.contains_key(k), "the tree's task lacks {k}");
        assert_eq!(a[k], b[k], "{k}");
    }
    for k in b.keys().filter(|k| !a.contains_key(*k)) {
        assert_eq!(k, "result_content", "the detail adds only result_content");
    }
}
