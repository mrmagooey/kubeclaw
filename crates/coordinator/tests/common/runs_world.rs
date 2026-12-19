//! Run rows for the run event stream and run approval tests (docs/specs/2026-12-06-v2-api-consistency.md O10): an API run or a direct tool
//! call written straight through the store (`pending`), parked on an approval the way the park transaction leaves it, and moved through
//! its statuses. The server polls these rows, so a test drives a run by writing them.

use std::time::Duration;

use kubeclaw_store::agent_run::{self, NewRun, RunStatus, StartedBy, TOOL_CALL_PROFILE};
use kubeclaw_store::registry::{self, API_CHANNEL_INSTANCE};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::delegated_http::uid;

/// What kind of API run a row is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RunKind {
    Agent,
    ToolCall,
}

impl RunKind {
    pub fn profile(self) -> &'static str {
        match self {
            RunKind::Agent => "general",
            RunKind::ToolCall => TOOL_CALL_PROFILE,
        }
    }

    /// The path prefix of the API serving this kind.
    pub fn base(self) -> &'static str {
        match self {
            RunKind::Agent => "/v1/agent-runs",
            RunKind::ToolCall => "/v1/tool-calls",
        }
    }
}

/// A `pending` run of `owner`, started by API key `key` (its id and name) when given. The run id.
pub async fn insert_run(
    pool: &PgPool,
    owner: &str,
    kind: RunKind,
    key: Option<(Uuid, &str)>,
) -> Uuid {
    registry::ensure_api_channel(pool).await.unwrap();
    let principal = uid(pool, owner).await;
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
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
            conversation_ref, conversation_id, origin_turn_id, description, status, deadline_at) \
         VALUES ($1, 'agent', 'general', $2, $2, $3, $4, 'ref', $5, 't1', 'subagent', 'running', now() + interval '1 hour')",
    )
    .bind(run)
    .bind(format!("agent:{run}"))
    .bind(principal)
    .bind(API_CHANNEL_INSTANCE)
    .bind(conv)
    .execute(pool)
    .await
    .unwrap();
    let new = NewRun {
        id: Some(run),
        profile: kind.profile().into(),
        mode: "background".into(),
        principal,
        conversation_id: conv,
        channel_instance_id: API_CHANNEL_INSTANCE.into(),
        conversation_ref: "ref".into(),
        parent_turn_id: "t1".into(),
        parent_tool_use_id: "tu1".into(),
        task_id: Some(run),
        status: RunStatus::Pending,
        profile_snapshot: json!({"name": kind.profile()}),
        effective_tools: json!([]),
        model: None,
        task_text: "do the thing".into(),
        chain_depth: 0,
        attachments: vec![],
        started_by: StartedBy::Api,
        started_via: None,
        approval_reachable: true,
        run_depth: 0,
        parent_run_id: None,
        api_key: None,
    };
    agent_run::insert(pool, &new, Uuid::new_v4(), Duration::from_secs(60), None)
        .await
        .unwrap();
    if let Some((id, name)) = key {
        sqlx::query("UPDATE agent_run SET api_key_id = $2, api_key_name = $3 WHERE id = $1")
            .bind(run)
            .bind(id)
            .bind(name)
            .execute(pool)
            .await
            .unwrap();
    }
    run
}

/// Moves a run to a non-parked status (`pending`, `running`, or a terminal one: the run's task ends with it).
pub async fn set_status(pool: &PgPool, run: Uuid, status: &str) {
    let terminal = RunStatus::parse(status).unwrap().is_terminal();
    sqlx::query(
        "UPDATE agent_run SET status = $2, parked_call = NULL, ended_at = CASE WHEN $3 THEN now() ELSE ended_at END WHERE id = $1",
    )
    .bind(run)
    .bind(status)
    .bind(terminal)
    .execute(pool)
    .await
    .unwrap();
}

/// Parks `run` on a new pending approval for `tool` whose canonical arguments carry `marker`: the run is `waiting` and the approval row is
/// a pending PARKED request linked to it. The approval id.
pub async fn park(pool: &PgPool, run: Uuid, owner: &str, tool: &str, marker: &str) -> Uuid {
    let principal = uid(pool, owner).await;
    let approval = Uuid::new_v4();
    let parked_call = json!({
        "approval_id": approval.to_string(),
        "tool": tool,
        "canonical_args": format!("{{\"to\":\"{marker}\"}}"),
    });
    sqlx::query("UPDATE agent_run SET status = 'waiting', owner_instance = NULL, lease_until = NULL, parked_call = $2, approvals = approvals + 1 WHERE id = $1")
        .bind(run)
        .bind(parked_call)
        .execute(pool)
        .await
        .unwrap();
    let req = kubeclaw_store::approval_request::NewApproval {
        id: approval,
        principal,
        turn_id: "t1".into(),
        channel_instance: API_CHANNEL_INSTANCE.into(),
        conversation_ref: "ref".into(),
        tool: tool.into(),
        source: json!({"kind": "capability"}),
        reasons: json!([]),
        rewritten_by: None,
        arguments_sha256: "ef".repeat(32),
        rationale: None,
        expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
        required_resources: None,
        channel_code_hash: None,
        owner_subject: None,
    };
    let mut conn = pool.acquire().await.unwrap();
    kubeclaw_store::approval_request::insert_in(&mut conn, &req, Some(run), true, None)
        .await
        .unwrap();
    approval
}

/// Resolves the parked approval as `denied` and sends the run back to `running`.
pub async fn unpark(pool: &PgPool, run: Uuid, approval: Uuid) {
    assert!(
        kubeclaw_store::approval_request::resolve_row(pool, approval, "denied", "api")
            .await
            .unwrap()
    );
    set_status(pool, run, "running").await;
}
