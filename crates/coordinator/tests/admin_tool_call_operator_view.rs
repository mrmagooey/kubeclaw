//! Operators never see the arguments or the output of a direct tool call (review fix of cycle D): `GET /admin/agent-runs`,
//! `GET /admin/agent-runs/:id`, `POST /admin/agent-runs/:id/cancel` and `/admin/tasks*` carry the tool's NAME and withhold the task
//! text, the result and everything else derived from them; the owner's `/v1/tool-calls/:id` shows them. Also: the operator's cancel of
//! a foreground run is `409 foreground_run` and writes no audit row, and an erased user is the unresolved reference.

mod common;

use common::activity_world;
use common::approvals_world::{seed_password, PASSWORD};
use common::delegated_http as dh;
use common::{grant_role, http_login, insert_user};
use kubeclaw_store::agent_run::{self, NewRun, RunStatus, StartedBy, TOOL_CALL_PROFILE};
use kubeclaw_store::registry::API_CHANNEL_INSTANCE;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

const ARG_MARKER: &str = "ARGMARKER-7f3a";
const OUT_MARKER: &str = "OUTMARKER-91c2";

async fn user(aw: &activity_world::AW, name: &str, verb: &str, resource: &str) -> String {
    let p = insert_user(&aw.w.pool, name).await;
    seed_password(&aw.w.pool, p).await;
    if !verb.is_empty() {
        grant_role(&aw.w.pool, "user", &p.0.to_string(), verb, resource).await;
    }
    http_login(aw.w.addr, name, PASSWORD).await
}

async fn call(
    aw: &activity_world::AW,
    method: &str,
    token: &str,
    path: &str,
) -> (u16, Value, String) {
    let url = format!("http://{}{path}", aw.w.addr);
    let req = match method {
        "POST" => aw.w.http.post(url),
        _ => aw.w.http.get(url),
    };
    let resp = req.bearer_auth(token).send().await.unwrap();
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap();
    (
        status,
        serde_json::from_str(&text).unwrap_or(Value::Null),
        text,
    )
}

/// A direct tool call of `owner` (a `running` task, a run of the reserved profile) with markers in the arguments, the task
/// description and the result preview. A foreground run when `foreground`.
async fn seed_call(pool: &PgPool, owner: &str, foreground: bool, ended: bool) -> Uuid {
    kubeclaw_store::registry::ensure_api_channel(pool)
        .await
        .unwrap();
    let principal = dh::uid(pool, owner).await;
    let conv: Uuid = sqlx::query_scalar(
        "INSERT INTO conversation (channel_instance_id, conversation_ref, owner_principal) VALUES ($1, $2, $3) RETURNING id",
    )
    .bind(API_CHANNEL_INSTANCE)
    .bind(Uuid::new_v4().to_string())
    .bind(principal)
    .fetch_one(pool)
    .await
    .unwrap();
    let run = Uuid::new_v4();
    let task_id = (!foreground).then_some(run);
    if !foreground {
        sqlx::query(
            "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
                conversation_ref, conversation_id, origin_turn_id, description, status, delivery_status, deadline_at, ended_at, \
                result_is_error, result_preview, result_content) \
             VALUES ($1, 'agent', $6, $2, $2, $3, $4, 'ref', $5, 't1', $7, \
                CASE WHEN $9 THEN 'completed' ELSE 'running' END, CASE WHEN $9 THEN 'pending' ELSE 'none' END, \
                now() + interval '1 hour', CASE WHEN $9 THEN now() END, CASE WHEN $9 THEN false END, \
                CASE WHEN $9 THEN $8 END, CASE WHEN $9 THEN to_jsonb($8::text) END)",
        )
        .bind(run)
        .bind(format!("agent:{run}"))
        .bind(principal)
        .bind(API_CHANNEL_INSTANCE)
        .bind(conv)
        .bind(TOOL_CALL_PROFILE)
        .bind(format!("subagent {TOOL_CALL_PROFILE}: {ARG_MARKER}"))
        .bind(OUT_MARKER)
        .bind(ended)
        .execute(pool)
        .await
        .unwrap();
    }
    let new = NewRun {
        id: Some(run),
        profile: TOOL_CALL_PROFILE.into(),
        mode: if foreground {
            "foreground"
        } else {
            "background"
        }
        .into(),
        principal,
        conversation_id: conv,
        channel_instance_id: API_CHANNEL_INSTANCE.into(),
        conversation_ref: "ref".into(),
        parent_turn_id: "t1".into(),
        parent_tool_use_id: "tu1".into(),
        task_id,
        status: if foreground {
            RunStatus::Running
        } else {
            RunStatus::Pending
        },
        profile_snapshot: json!({"name": TOOL_CALL_PROFILE}),
        effective_tools: json!(["http_get"]),
        model: None,
        task_text: kubeclaw_coordinator::llm::direct::direct_task(
            "http_get",
            &json!({"path": ARG_MARKER}),
        ),
        chain_depth: 0,
        attachments: vec![],
        started_by: StartedBy::Api,
        started_via: None,
        approval_reachable: false,
        run_depth: 0,
        parent_run_id: None,
        api_key: None,
    };
    agent_run::insert(pool, &new, Uuid::new_v4(), Duration::from_secs(60), None)
        .await
        .unwrap();
    let preview = json!({"is_error": false, "text": OUT_MARKER}).to_string();
    sqlx::query("UPDATE agent_run SET result_preview = $2, status = CASE WHEN $3 THEN 'completed' ELSE status END, ended_at = CASE WHEN $3 THEN now() END WHERE id = $1")
        .bind(run)
        .bind(preview)
        .bind(ended)
        .execute(pool)
        .await
        .unwrap();
    run
}

fn assert_clean(what: &str, text: &str) {
    for marker in [ARG_MARKER, OUT_MARKER] {
        assert!(!text.contains(marker), "{what} leaks {marker}: {text}");
    }
}

#[tokio::test]
async fn operators_see_the_tool_name_but_never_the_arguments_or_the_output_of_a_direct_call() {
    let aw = activity_world::world().await;
    let owner_token = user(&aw, "carol", "", "").await;
    let run = seed_call(&aw.w.pool, "carol", false, true).await;
    let root = user(&aw, "root-tc", "admin", "admin:*").await;

    // The owner sees both, so the markers are real.
    let (status, _, text) = call(&aw, "GET", &owner_token, &format!("/v1/tool-calls/{run}")).await;
    assert_eq!(status, 200, "{text}");
    assert!(
        text.contains(ARG_MARKER) && text.contains(OUT_MARKER),
        "the owner sees both: {text}"
    );

    // The list.
    let (status, v, text) = call(&aw, "GET", &root, "/admin/agent-runs?user=carol").await;
    assert_eq!(status, 200, "{text}");
    assert_clean("the operator list", &text);
    let item = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == run.to_string())
        .expect("the call is listed");
    assert_eq!(
        (item["kind"].as_str(), item["tool"].as_str()),
        (Some("tool_call"), Some("http_get"))
    );
    for key in ["task", "result_preview", "result", "attachments"] {
        assert!(item.get(key).is_none(), "{key} is withheld: {item}");
    }

    // The full view and the cancel's answer.
    let (status, v, text) = call(&aw, "GET", &root, &format!("/admin/agent-runs/{run}")).await;
    assert_eq!(status, 200, "{text}");
    assert_clean("the operator full view", &text);
    assert_eq!(v["tool"], "http_get");
    for key in ["task", "result_preview", "result", "attachments"] {
        assert!(v.get(key).is_none(), "{key} is withheld: {v}");
    }
    // The task routes of the same run (the task row holds the description and the result preview).
    let (status, _, text) = call(&aw, "GET", &root, "/admin/tasks?user=carol").await;
    assert_eq!(status, 200, "{text}");
    assert_clean("the operator task list", &text);
    let (status, _, text) = call(&aw, "GET", &root, &format!("/admin/tasks/{run}")).await;
    assert_eq!(status, 200, "{text}");
    assert_clean("the operator task view", &text);
    let (status, _, text) = call(
        &aw,
        "POST",
        &root,
        &format!("/admin/agent-runs/{run}/cancel"),
    )
    .await;
    assert_eq!(status, 200, "an ended call: unchanged: {text}");
    assert_clean("the operator run cancel", &text);
    let (status, _, text) = call(&aw, "POST", &root, &format!("/admin/tasks/{run}/cancel")).await;
    assert_eq!(status, 200, "{text}");
    assert_clean("the operator task cancel", &text);
}

#[tokio::test]
async fn an_operator_cannot_cancel_a_foreground_run_and_no_audit_row_claims_it() {
    let aw = activity_world::world().await;
    let _ = user(&aw, "dave", "", "").await;
    let run = seed_call(&aw.w.pool, "dave", true, false).await;
    let root = user(&aw, "root-fg", "admin", "admin:*").await;
    let (status, v, text) = call(
        &aw,
        "POST",
        &root,
        &format!("/admin/agent-runs/{run}/cancel"),
    )
    .await;
    assert_eq!(
        (status, v["code"].as_str(), v["turn_id"].as_str()),
        (409, Some("foreground_run"), Some("t1")),
        "{text}"
    );
    assert!(
        v["message"]
            .as_str()
            .unwrap()
            .contains("/admin/turns/:turn_id/cancel"),
        "{text}"
    );
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1")
        .bind(format!("agent_run:{run}"))
        .fetch_one(&aw.w.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0, "a refused cancel is not audited");
    // A background run: the first cancel is audited, the repeat (200, unchanged) is not.
    let bg = seed_call(&aw.w.pool, "dave", false, false).await;
    let count = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM authz_audit WHERE resource = $1")
            .bind(format!("agent_run:{bg}"))
            .fetch_one(&aw.w.pool)
            .await
            .unwrap()
    };
    let path = format!("/admin/agent-runs/{bg}/cancel");
    assert_eq!(call(&aw, "POST", &root, &path).await.0, 202);
    assert_eq!(count().await, 1);
    assert_eq!(call(&aw, "POST", &root, &path).await.0, 200);
    assert_eq!(
        count().await,
        1,
        "a cancel that changed nothing writes no row"
    );
}

#[tokio::test]
async fn a_reference_to_an_erased_user_is_the_unresolved_form() {
    let aw = activity_world::world().await;
    let _ = user(&aw, "erin", "", "").await;
    let run = seed_call(&aw.w.pool, "erin", false, true).await;
    let root = user(&aw, "root-er", "admin", "admin:*").await;
    let id = dh::uid(&aw.w.pool, "erin").await;
    sqlx::query(r#"UPDATE "user" SET erased_at = now() WHERE id = $1"#)
        .bind(id)
        .execute(&aw.w.pool)
        .await
        .unwrap();
    let (status, v2, text) = call(&aw, "GET", &root, "/admin/agent-runs").await;
    assert_eq!(status, 200, "{text}");
    let item = v2["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == run.to_string())
        .expect("listed");
    assert_eq!(
        item["user"],
        json!({"id": id, "username": null, "integration": false}),
        "{item}"
    );
}

#[tokio::test]
async fn an_erased_user_in_the_audit_rows_is_the_unresolved_form() {
    let aw = activity_world::world().await;
    let _ = user(&aw, "fay", "", "").await;
    let id = dh::uid(&aw.w.pool, "fay").await;
    let resource = format!("probe:{}", Uuid::new_v4());
    sqlx::query("INSERT INTO authz_audit (principal, resource, verb, verdict, reason) VALUES ($1, $2, 'read', 'allow', 'x')")
        .bind(id)
        .bind(&resource)
        .execute(&aw.w.pool)
        .await
        .unwrap();
    sqlx::query(r#"UPDATE "user" SET erased_at = now() WHERE id = $1"#)
        .bind(id)
        .execute(&aw.w.pool)
        .await
        .unwrap();
    let root = user(&aw, "root-au", "admin", "admin:*").await;
    let (status, v, text) = call(
        &aw,
        "GET",
        &root,
        &format!("/admin/audit/authz?resource={resource}"),
    )
    .await;
    assert_eq!(status, 200, "{text}");
    let item = &v["items"][0];
    assert_eq!(
        item["user"],
        json!({"id": id, "username": null, "integration": false}),
        "{text}"
    );
}

/// docs/specs/2027-01-01-v2-task-bound-tool-calls.md D1: an operator sees the bound task of a task-bound call with its id and the
/// subject as a full user reference (with the username); an unbound call carries both keys as `null`.
#[tokio::test]
async fn an_operator_sees_the_bound_task_and_the_subject_of_a_bound_call() {
    let aw = activity_world::world().await;
    user(&aw, "kim", "", "").await;
    user(&aw, "sam", "", "").await;
    let bound = seed_call(&aw.w.pool, "kim", false, true).await;
    let unbound = seed_call(&aw.w.pool, "kim", false, true).await;
    let sam = dh::uid(&aw.w.pool, "sam").await;
    let task = Uuid::new_v4();
    sqlx::query(
        "UPDATE agent_run SET subject_principal = $2, bound_task_id = $3, bound_task_capability = 'echo', \
            bound_task_external_id = 'Eng-1' WHERE id = $1",
    )
    .bind(bound)
    .bind(sam)
    .bind(task)
    .execute(&aw.w.pool)
    .await
    .unwrap();
    let root = user(&aw, "root-bt", "admin", "admin:*").await;
    let (status, v, text) = call(&aw, "GET", &root, &format!("/admin/agent-runs/{bound}")).await;
    assert_eq!(status, 200, "{text}");
    assert_eq!(
        v["bound_task"],
        json!({"id": task, "capability": "echo", "external_id": "Eng-1"})
    );
    assert_eq!(
        (v["subject"]["id"].clone(), v["subject"]["username"].clone()),
        (json!(sam), json!("sam"))
    );
    let (status, v, text) = call(&aw, "GET", &root, "/admin/agent-runs?user=kim").await;
    assert_eq!(status, 200, "{text}");
    let items = v["items"].as_array().unwrap();
    let find = |id: Uuid| {
        items
            .iter()
            .find(|i| i["id"] == id.to_string())
            .unwrap()
            .clone()
    };
    assert_eq!(find(bound)["subject"]["username"], "sam");
    let plain = find(unbound);
    assert_eq!(
        (plain["bound_task"].clone(), plain["subject"].clone()),
        (Value::Null, Value::Null)
    );
}
