//! `POST /admin/agent-runs/:id/cancel` (cycle D part 2, finding C-08): the operator's cancel of an agent run, with the semantics of the
//! owner's `POST /v1/agent-runs/:id/cancel`, its guard (`admin admin:agent_runs`) and its audit rows; and the removal of the three
//! cancel-by-DELETE routes (`/admin/tasks/:id`, `/admin/turns/:turn_id`, `/admin/schedules/:id`), whose POST replacements are driven by
//! `admin_tasks.rs`, `admin_turns.rs` and `admin_schedules.rs`.

mod common;

use common::activity_world;
use common::approvals_world::{seed_password, PASSWORD};
use common::delegated_http as dh;
use common::{grant_role, http_login, insert_user};
use serde_json::Value;

async fn user(aw: &activity_world::AW, name: &str, verb: &str, resource: &str) -> String {
    let p = insert_user(&aw.w.pool, name).await;
    seed_password(&aw.w.pool, p).await;
    if !verb.is_empty() {
        grant_role(&aw.w.pool, "user", &p.0.to_string(), verb, resource).await;
    }
    http_login(aw.w.addr, name, PASSWORD).await
}

async fn post(aw: &activity_world::AW, token: Option<&str>, path: &str) -> (u16, Value) {
    let mut req = aw.w.http.post(format!("http://{}{path}", aw.w.addr));
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    let resp = req.send().await.unwrap();
    let status = resp.status().as_u16();
    (status, resp.json().await.unwrap_or(Value::Null))
}

#[tokio::test]
async fn an_operator_cancels_an_agent_run_idempotently_and_it_is_audited() {
    let aw = activity_world::world().await;
    let pool = &aw.w.pool;
    let (run, _approval) = dh::park_run_rows(pool, "alice", "cancel-me").await;
    let root = user(&aw, "root2", "admin", "admin:*").await;
    let root_id: uuid::Uuid =
        sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = 'root2'"#)
            .fetch_one(pool)
            .await
            .unwrap();

    let (status, v) = post(&aw, Some(&root), &format!("/admin/agent-runs/{run}/cancel")).await;
    assert_eq!(status, 202, "{v}");
    assert_eq!(
        (v["id"].as_str(), v["kind"].as_str()),
        (Some(run.to_string().as_str()), Some("agent_run")),
        "{v}"
    );
    assert_eq!(
        v["user"]["username"], "alice",
        "the operator object names the owner: {v}"
    );
    assert!(
        v["profile_snapshot"].is_object(),
        "the operator object, not the owner's: {v}"
    );
    let (task_status, by): (String, Option<String>) =
        sqlx::query_as("SELECT status, cancelled_by FROM task WHERE id = $1")
            .bind(run)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(
        (task_status.as_str(), by),
        ("cancelled", Some(format!("admin:{root_id}")))
    );
    // Audited: the task's row and the run's own row, both naming the operator.
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT resource, verb FROM authz_audit WHERE principal = $1 AND resource = $2",
    )
    .bind(root_id)
    .bind(format!("agent_run:{run}"))
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![(format!("agent_run:{run}"), "admin".to_string())]
    );

    // Idempotent: the same run, unchanged, 200.
    let (status, again) = post(&aw, Some(&root), &format!("/admin/agent-runs/{run}/cancel")).await;
    assert_eq!(status, 200, "{again}");
    assert_eq!(again["id"], v["id"]);

    // Unknown 404, malformed 400, no credential 401.
    assert_eq!(
        post(
            &aw,
            Some(&root),
            &format!("/admin/agent-runs/{}/cancel", uuid::Uuid::new_v4())
        )
        .await
        .0,
        404
    );
    let (status, bad) = post(&aw, Some(&root), "/admin/agent-runs/not-a-uuid/cancel").await;
    assert_eq!(
        (status, bad["code"].as_str(), bad["field"].as_str()),
        (400, Some("invalid_id"), Some("id"))
    );
    assert_eq!(
        post(&aw, None, &format!("/admin/agent-runs/{run}/cancel"))
            .await
            .0,
        401
    );
}

#[tokio::test]
async fn the_cancel_needs_admin_on_agent_runs_not_read_and_not_the_owners_session() {
    let aw = activity_world::world().await;
    let (run, _) = dh::park_run_rows(&aw.w.pool, "alice", "guard").await;
    let path = format!("/admin/agent-runs/{run}/cancel");
    let reader = user(&aw, "reader", "read", "admin:agent_runs").await;
    let nobody = user(&aw, "nobody", "", "").await;
    for (who, token) in [
        ("reader (read only)", reader.as_str()),
        ("nobody", nobody.as_str()),
        ("the owner", aw.w.token.as_str()),
    ] {
        let (status, v) = post(&aw, Some(token), &path).await;
        assert_eq!(
            (status, v["code"].as_str()),
            (403, Some("forbidden")),
            "{who}: {v}"
        );
    }
    let still: String = sqlx::query_scalar("SELECT status FROM task WHERE id = $1")
        .bind(run)
        .fetch_one(&aw.w.pool)
        .await
        .unwrap();
    assert_eq!(still, "running", "a refused cancel changed nothing");
    // Positive control: the grant makes it work.
    let admin = user(&aw, "agent-admin", "admin", "admin:agent_runs").await;
    assert_eq!(post(&aw, Some(&admin), &path).await.0, 202);
}

#[tokio::test]
async fn the_three_old_cancel_deletes_are_405_and_the_post_replacements_are_routes() {
    let aw = activity_world::world().await;
    let root = user(&aw, "root3", "admin", "admin:*").await;
    let id = uuid::Uuid::new_v4();
    for (delete_path, cancel_path) in [
        (
            format!("/admin/tasks/{id}"),
            format!("/admin/tasks/{id}/cancel"),
        ),
        (
            format!("/admin/turns/{id}"),
            format!("/admin/turns/{id}/cancel"),
        ),
        (
            format!("/admin/schedules/{id}"),
            format!("/admin/schedules/{id}/cancel"),
        ),
    ] {
        let resp =
            aw.w.http
                .delete(format!("http://{}{delete_path}", aw.w.addr))
                .bearer_auth(&root)
                .send()
                .await
                .unwrap();
        assert_eq!(resp.status().as_u16(), 405, "DELETE {delete_path}");
        // The replacement answers an unknown id as a JSON 404, not a 405.
        let (status, v) = post(&aw, Some(&root), &cancel_path).await;
        assert_eq!(
            (status, v["code"].as_str()),
            (404, Some("not_found")),
            "POST {cancel_path}: {v}"
        );
    }
}
