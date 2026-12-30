//! The `kubeclaw.on_task_complete` worker delivering a CANCELLED task (docs/specs/2026-12-29-v2-task-cancel-events.md): the
//! payload carries `end_reason` and `actor`, never a result, and the same give-up and defer rules as a completion apply.
mod common;

use chrono::{DateTime, Utc};
use kubeclaw_broker::KeyRing;
use kubeclaw_coordinator::lifecycle::PassReport;
use kubeclaw_coordinator::task::events::{deliver_pass, TaskEventDeps};
use kubeclaw_coordinator::HttpMcpClient;
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::task::{self, CreateOutcome, NewTask, TaskId};
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{
    insert_channel as insert_channel_with, widen_unverified_ceiling,
};
use serde_json::json;
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use wiremock::matchers::body_partial_json;

const HOOK: &str = "kubeclaw.on_task_complete";

/// Answers with `body` carrying the REQUEST'S OWN id (the client rejects a canned id).
struct EchoId(serde_json::Value);
impl wiremock::Respond for EchoId {
    fn respond(&self, req: &wiremock::Request) -> wiremock::ResponseTemplate {
        let mut body = self.0.clone();
        body["id"] = serde_json::from_slice::<serde_json::Value>(&req.body)
            .map(|v| v["id"].clone())
            .unwrap_or_default();
        wiremock::ResponseTemplate::new(200).set_body_json(body)
    }
}

fn reply(result: serde_json::Value) -> EchoId {
    EchoId(json!({"jsonrpc": "2.0", "id": 2, "result": result}))
}
fn ok_reply() -> EchoId {
    reply(json!({"content": [{"type": "text", "text": "ok"}], "isError": false}))
}

/// `initialize` and `notifications/initialized` always succeed; `tools/call` is answered by `call`.
async fn mcp_server_with(call: impl wiremock::Respond + 'static) -> wiremock::MockServer {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(body_partial_json(
        json!({"method": "notifications/initialized"}),
    ))
    .respond_with(wiremock::ResponseTemplate::new(202))
    .mount(&server)
    .await;
    wiremock::Mock::given(body_partial_json(json!({"method": "initialize"})))
        .respond_with(EchoId(json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": "2025-06-18", "capabilities": {}}})))
        .mount(&server)
        .await;
    wiremock::Mock::given(body_partial_json(json!({"method": "tools/call"})))
        .respond_with(call)
        .mount(&server)
        .await;
    server
}

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    deps: TaskEventDeps,
    alice: PrincipalId,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let ring = Arc::new(KeyRing::generate("k1"));
    let deps = TaskEventDeps {
        pool: pool.clone(),
        client: Arc::new(HttpMcpClient::new(Duration::from_secs(5))),
        keyring: ring.clone(),
        policy: Arc::new(SqlPolicyEngine::new(pool.clone())),
        identity_token_max_bytes: 4096,
    };
    let alice = common::insert_user(&pool, "alice").await; // alice@example.com, active
    common::insert_channel(&pool, "chan").await; // oidc_jwt: a VERIFIED channel
    insert_channel_with(&pool, "chan-u", "none").await; // an unverified one
    World {
        pool,
        _g: g,
        deps,
        alice,
    }
}

/// Registers `name` declaring `hooks`, with optional `identity_claims` and a raw `hook_config`.
async fn register(
    pool: &PgPool,
    name: &str,
    endpoint: &str,
    hooks: &[&str],
    claims: Option<serde_json::Value>,
    hook_config: serde_json::Value,
) {
    let hooks: Vec<String> = hooks.iter().map(|h| h.to_string()).collect();
    sqlx::query(
        "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, identity_claims, hook_config) \
         VALUES ($1, $2, $3, '{}'::text[], $4, $5, $6)",
    )
    .bind(name)
    .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
    .bind(endpoint)
    .bind(&hooks)
    .bind(claims)
    .bind(hook_config)
    .execute(pool)
    .await
    .unwrap();
}

/// `capability:notifier` for alice under `channel`'s ceiling (an unverified channel's ceiling is widened for it too).
async fn grant(w: &World, channel: &str) {
    common::grant_both(&w.pool, &w.alice, channel, "capability:notifier").await;
    if channel == "chan-u" {
        widen_unverified_ceiling(&w.pool, "capability:notifier").await;
    }
}

/// A running capability task of alice's on `channel` (no cancel yet).
async fn running(w: &World, channel: &str, ext: &str) -> TaskId {
    let conv = load_or_create_conversation(&w.pool, channel, "conv-1")
        .await
        .unwrap();
    match task::create_task(
        &w.pool,
        &NewTask {
            scope_from: None,
            budget: None,
            max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
            source: "capability",
            id: None,
            global_cap: None,
            capability: "scanner",
            external_id: ext,
            principal: w.alice,
            channel_instance: channel,
            conversation_ref: "conv-1",
            conversation_id: conv.0,
            origin_turn_id: "t1",
            description: "scan example.org",
            deadline_seconds: 3600,
            refuse: None,
            origin_tool: Some("start_scan"),
            parent: None,
        },
    )
    .await
    .unwrap()
    {
        CreateOutcome::Created(r) => r.id,
        other => panic!("{other:?}"),
    }
}

/// A running task cancelled by alice through the model tool: the event rows are written by the store.
async fn user_cancelled(w: &World, channel: &str, ext: &str) -> TaskId {
    let id = running(w, channel, ext).await;
    let out = task::cancel_owned_task(&w.pool, w.alice, channel, "conv-1", id)
        .await
        .unwrap();
    assert!(matches!(out, task::CancelTaskOutcome::Cancelled), "{out:?}");
    id
}

/// Makes every pending row due again and clears any lease.
async fn make_due(pool: &PgPool) {
    sqlx::query("UPDATE task_event_outbox SET next_attempt_at = now() - interval '1 second', leased_until = NULL WHERE delivered_at IS NULL AND gave_up_at IS NULL")
        .execute(pool).await.unwrap();
}

async fn tool_calls(
    server: &wiremock::MockServer,
) -> Vec<(serde_json::Value, wiremock::http::HeaderMap)> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter_map(|r| {
            let b = serde_json::from_slice::<serde_json::Value>(&r.body).ok()?;
            (b["method"] == "tools/call").then(|| (b, r.headers.clone()))
        })
        .collect()
}

/// The terminal audit rows the worker wrote (verb `admin`); the policy engine's own `invoke` rows are counted separately.
async fn admin_audits(pool: &PgPool) -> Vec<(String, String, String, String, Option<String>)> {
    sqlx::query_as("SELECT verb, resource, verdict, reason, via FROM authz_audit WHERE verb = 'admin' AND via = 'task_event' ORDER BY id")
        .fetch_all(pool).await.unwrap()
}
type RowState = (
    i32,
    Option<String>,
    Option<DateTime<Utc>>,
    Option<DateTime<Utc>>,
    Option<String>,
    DateTime<Utc>,
);
async fn row_state(pool: &PgPool) -> RowState {
    sqlx::query_as("SELECT attempts, last_error, delivered_at, gave_up_at, result_text, next_attempt_at FROM task_event_outbox ORDER BY id LIMIT 1")
        .fetch_one(pool).await.unwrap()
}

fn only(delivered: u32, retried: u32, gave_up: u32) -> PassReport {
    PassReport {
        delivered,
        retried,
        gave_up,
        ..Default::default()
    }
}

fn cancel_args(
    calls: &[(serde_json::Value, wiremock::http::HeaderMap)],
    task: TaskId,
) -> serde_json::Value {
    let hits: Vec<_> = calls
        .iter()
        .map(|(b, _)| b["params"]["arguments"].clone())
        .filter(|a| a["task_id"] == task.0.to_string())
        .collect();
    assert_eq!(hits.len(), 1, "one call per task: {calls:?}");
    hits[0].clone()
}

#[tokio::test]
async fn a_user_an_operator_and_a_self_cancel_are_delivered_with_end_reason_and_actor() {
    let w = world().await;
    let server = mcp_server_with(ok_reply()).await;
    register(&w.pool, "notifier", &server.uri(), &[HOOK], None, json!({})).await;
    // a second declaring capability: one call per declaring capability, each with the same arguments
    register(&w.pool, "second", &server.uri(), &[HOOK], None, json!({})).await;
    grant(&w, "chan").await;
    common::grant_both(&w.pool, &w.alice, "chan", "capability:second").await;
    let by_user = user_cancelled(&w, "chan", "c-user").await;
    let by_operator = running(&w, "chan", "c-op").await;
    let root = common::insert_user(&w.pool, "root").await;
    task::admin_cancel_task(&w.pool, by_operator, root)
        .await
        .unwrap();
    let by_capability = running(&w, "chan", "c-self").await;
    let out = task::cancel_by_capability(
        &w.pool,
        "scanner",
        "c-self",
        Some("done early"),
        task::ResultFiltered::None,
    )
    .await
    .unwrap();
    assert!(matches!(out, task::CapabilityCancelOutcome::Cancelled(_)));
    // the self cancel by a capability also wrote the capability's own notice closed; not our concern here

    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(6, 0, 0));
    let calls = tool_calls(&server).await;
    assert_eq!(calls.len(), 6, "three tasks, two declaring capabilities");
    for (id, actor) in [
        (by_user, "user"),
        (by_operator, "operator"),
        (by_capability, "capability"),
    ] {
        let hits: Vec<_> = calls
            .iter()
            .map(|(b, _)| b["params"]["arguments"].clone())
            .filter(|a| a["task_id"] == id.0.to_string())
            .collect();
        assert_eq!(hits.len(), 2, "{actor}");
        assert_eq!(
            hits[0]["event_id"], hits[1]["event_id"],
            "one shared event id"
        );
        let a = &hits[0];
        assert_eq!(a["event"], "task_completed");
        assert_eq!(a["status"], "cancelled");
        assert_eq!(
            (a["end_reason"].as_str(), a["actor"].as_str()),
            (Some("cancelled"), Some(actor))
        );
        assert_eq!(a["principal"], w.alice.0.to_string());
        assert_eq!(a["origin_capability"], "scanner");
        for k in ["result", "result_truncated", "cancel_note", "cancelled_by"] {
            assert!(a.get(k).is_none(), "{k}: {a}");
        }
        assert!(!a.to_string().contains("done early"));
    }
    let undelivered: i64 =
        sqlx::query_scalar("SELECT count(*) FROM task_event_outbox WHERE delivered_at IS NULL")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(undelivered, 0);
    let audits = admin_audits(&w.pool).await;
    assert_eq!(audits.len(), 6);
    assert!(
        audits
            .iter()
            .all(|a| a.3.starts_with("task_event:cancelled task=")
                && a.3.contains("outcome=delivered")),
        "{audits:?}"
    );
}

#[tokio::test]
async fn a_cancel_event_without_the_users_grant_is_given_up_not_authorized() {
    let w = world().await;
    let server = mcp_server_with(ok_reply()).await;
    register(&w.pool, "notifier", &server.uri(), &[HOOK], None, json!({})).await;
    user_cancelled(&w, "chan", "n-1").await;
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(0, 0, 1));
    assert_eq!(
        row_state(&w.pool).await.1.as_deref(),
        Some("not_authorized")
    );
    assert!(tool_calls(&server).await.is_empty());
    let a = admin_audits(&w.pool).await;
    assert!(
        a[0].3.contains("outcome=skipped:not_authorized attempts=0"),
        "{a:?}"
    );
    // control: with the grant the same kind of cancel is called
    grant(&w, "chan").await;
    user_cancelled(&w, "chan", "n-2").await;
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(1, 0, 0));
    assert_eq!(tool_calls(&server).await.len(), 1);
}

#[tokio::test]
async fn a_disabled_principals_cancel_is_deferred_and_delivered_once_after_reenable() {
    let w = world().await;
    let server = mcp_server_with(ok_reply()).await;
    register(&w.pool, "notifier", &server.uri(), &[HOOK], None, json!({})).await;
    grant(&w, "chan").await;
    user_cancelled(&w, "chan", "d-1").await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.alice.0)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(0, 1, 0));
    assert!(tool_calls(&server).await.is_empty());
    assert_eq!(
        row_state(&w.pool).await.1.as_deref(),
        Some("principal_not_active")
    );
    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE id = $1"#)
        .bind(w.alice.0)
        .execute(&w.pool)
        .await
        .unwrap();
    make_due(&w.pool).await;
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(1, 0, 0));
    assert_eq!(tool_calls(&server).await.len(), 1, "delivered once");
    make_due(&w.pool).await;
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), PassReport::default());
    assert_eq!(tool_calls(&server).await.len(), 1);
}

fn notice_reply() -> EchoId {
    reply(
        json!({"content": [{"type": "text", "text": "ok"}], "isError": false, "_meta": {"kubeclaw/notice": "noted"}}),
    )
}

#[tokio::test]
async fn a_conversation_deleted_cancel_is_delivered_and_queues_no_notice() {
    let w = world().await;
    let server = mcp_server_with(notice_reply()).await;
    register(&w.pool, "notifier", &server.uri(), &[HOOK], None, json!({})).await;
    grant(&w, "chan").await;
    // a user cancel: delivered, and the capability's notice is queued
    let by_user = user_cancelled(&w, "chan", "u-1").await;
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(1, 0, 0));
    assert_eq!(
        cancel_args(&tool_calls(&server).await, by_user)["end_reason"],
        "cancelled"
    );
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM hook_notice")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(n, 1, "a user cancel queues the notice");
    // the conversation is deleted under a running task: delivered with conversation_deleted, no notice
    let doomed = running(&w, "chan", "x-1").await;
    sqlx::query(
        "DELETE FROM conversation WHERE id = (SELECT conversation_id FROM task WHERE id = $1)",
    )
    .bind(doomed.0)
    .execute(&w.pool)
    .await
    .unwrap();
    make_due(&w.pool).await;
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(1, 0, 0));
    let calls = tool_calls(&server).await;
    assert_eq!(calls.len(), 2);
    let a = cancel_args(&calls, doomed);
    assert_eq!(
        (a["end_reason"].as_str(), a["actor"].as_str()),
        (Some("conversation_deleted"), Some("user"))
    );
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM hook_notice")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(n, 1, "the conversation-deleted cancel queued none");
}

#[tokio::test]
async fn an_erased_principals_cancel_is_never_delivered() {
    let w = world().await;
    let server = mcp_server_with(ok_reply()).await;
    register(&w.pool, "notifier", &server.uri(), &[HOOK], None, json!({})).await;
    grant(&w, "chan").await;
    let admin = common::insert_user(&w.pool, "root").await;
    // a sweep-written cancel row (the event is enqueued by the sweep)
    let id = running(&w, "chan", "s-1").await;
    assert!(task::cancel_task_system(&w.pool, id, "undo").await.unwrap());
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM task_event_outbox")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(n, 1, "control: the cancel wrote its event");
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.alice.0)
        .execute(&w.pool)
        .await
        .unwrap();
    kubeclaw_store::principal_erase::erase_principal_rows(&w.pool, w.alice.0, admin, "admin")
        .await
        .unwrap();
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM task_event_outbox")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(n, 0, "the erase deleted the undelivered cancel event");
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), PassReport::default());
    // a hand-inserted row for the erased principal (a worker that leased it before the erase committed) is given up
    sqlx::query("INSERT INTO task_event_outbox (event_id, task_id, principal, capability, status, occurred_at) SELECT gen_random_uuid(), id, principal, 'notifier', 'cancelled', ended_at FROM task")
        .execute(&w.pool).await.unwrap();
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(0, 0, 1));
    assert_eq!(
        row_state(&w.pool).await.1.as_deref(),
        Some("principal_erased")
    );
    assert!(tool_calls(&server).await.is_empty());
}

#[tokio::test]
async fn a_cancel_event_is_retried_and_given_up_after_24_hours_like_a_completion() {
    let w = world().await;
    let server = mcp_server_with(wiremock::ResponseTemplate::new(500)).await;
    register(&w.pool, "notifier", &server.uri(), &[HOOK], None, json!({})).await;
    grant(&w, "chan").await;
    user_cancelled(&w, "chan", "o-1").await;
    assert_eq!(
        deliver_pass(&w.deps).await.unwrap(),
        only(0, 1, 0),
        "a failing client is retried"
    );
    assert_eq!(row_state(&w.pool).await.1.as_deref(), Some("http_500"));
    sqlx::query("UPDATE task_event_outbox SET occurred_at = now() - interval '25 hours'")
        .execute(&w.pool)
        .await
        .unwrap();
    make_due(&w.pool).await;
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(0, 0, 1));
    assert_eq!(row_state(&w.pool).await.1.as_deref(), Some("max_age"));
    let a = admin_audits(&w.pool).await;
    assert!(
        a[0].3.starts_with("task_event:cancelled ") && a[0].3.contains("outcome=gave_up:max_age"),
        "{a:?}"
    );
}
