//! G5b delivery (docs/specs/2026-10-06-v2-background-tasks.md §9, §14.2): a completed task becomes ONE framed
//! follow-up turn. `task_tick_and_wait` runs one tick and awaits the turns it started; nothing sleeps.
mod common;

use common::*;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::task::delivery::{build_injection, deliver_pending, DeliveryOutcome};
use kubeclaw_coordinator::task::{
    task_header, task_tick_and_wait, TASK_RESULT_TOOL, TASK_TIMEOUT_RESULT_TEXT,
    TASK_UNDELIVERABLE_CODE, TASK_UNDELIVERABLE_MESSAGE,
};
use kubeclaw_coordinator::turn::control::{Admission, Canceller, Owner, SlotKey};
use kubeclaw_coordinator::turn::{run_followup_turn, TurnDeps, TURN_ERROR_MESSAGE};
use kubeclaw_coordinator::{CallResult, FakeCapability, TurnContext, TurnId};
use kubeclaw_store::conversation::{append_message, ConversationId};
use kubeclaw_store::task::{self, DeliveryStatus, TaskRow};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

const HANG: Duration = Duration::from_secs(30);
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

struct D {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    principal: PrincipalId,
    deps: Arc<TurnDeps>,
    llm: Arc<FakeLlm>,
    sink: Arc<RecordingSink>,
    conv: ConversationId,
}

fn replies(n: usize) -> Vec<Vec<StreamEvent>> {
    (0..n)
        .map(|i| {
            vec![
                StreamEvent::TextDelta(format!("reply {i}")),
                StreamEvent::End {
                    stop_reason: "end_turn".into(),
                },
            ]
        })
        .collect()
}

fn deps_on(pool: &PgPool, llm: Arc<FakeLlm>, sink: Arc<RecordingSink>) -> Arc<TurnDeps> {
    Arc::new(rich_deps(
        pool.clone(),
        llm,
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        sink,
    ))
}

/// alice (granted `capability:echo`, grants ∩ ceiling), channel `chan-1`, conversation `c1` with one prior
/// exchange, capability `echo` (tasks) with `svc:echo`, an LLM scripted with `n` text replies.
async fn world(n: usize) -> D {
    world_scripted(replies(n)).await
}

/// `world` with an explicit LLM script.
async fn world_scripted(script: Vec<Vec<StreamEvent>>) -> D {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    let (principal, conv) = (t.principal, t.conv);
    append_message(&pool, conv, "user", &json!("start a scan"), None)
        .await
        .unwrap();
    append_message(
        &pool,
        conv,
        "assistant",
        &json!([{"type": "text", "text": "started"}]),
        None,
    )
    .await
    .unwrap();
    let llm = Arc::new(FakeLlm::scripted(script));
    let sink = Arc::new(RecordingSink::default());
    let deps = deps_on(&pool, llm.clone(), sink.clone());
    D {
        pool,
        _g: g,
        principal,
        deps,
        llm,
        sink,
        conv,
    }
}

/// A task of `echo` in (chan-1, c1) for alice, completed with `content`: delivery pending, due now
/// (the shared `common::completed_task`).
async fn completed(d: &D, ext: &str, content: Value, is_error: bool) -> TaskRow {
    completed_task(&d.pool, d.principal, "c1", ext, content, is_error).await
}

fn text(t: &str) -> Value {
    json!([{"type": "text", "text": t}])
}

async fn tick(d: &D) -> Vec<(task::TaskId, DeliveryOutcome)> {
    tokio::time::timeout(HANG, task_tick_and_wait(&d.deps))
        .await
        .expect("a tick must not hang")
}

async fn roles(d: &D) -> Vec<String> {
    sqlx::query_scalar("SELECT role FROM message WHERE conversation_id = $1 ORDER BY id")
        .bind(d.conv.0)
        .fetch_all(&d.pool)
        .await
        .unwrap()
}

async fn fresh(d: &D, id: task::TaskId) -> TaskRow {
    task::get_task(&d.pool, id).await.unwrap().unwrap()
}

/// Make a deferred row due again (the test moves the clock COLUMN; nothing waits).
async fn make_due(d: &D, id: task::TaskId) {
    sqlx::query("UPDATE task SET next_attempt_at = now() - interval '1 second' WHERE id = $1")
        .bind(id.0)
        .execute(&d.pool)
        .await
        .unwrap();
}

fn tool_use_id(row: &TaskRow) -> String {
    format!("toolu_task_{}", row.id.0.simple())
}

#[tokio::test]
async fn a_completed_task_becomes_one_framed_tool_result_follow_up_and_never_a_user_message() {
    let d = world(1).await;
    let row = completed(&d, "scan-1", text("scan found 3 issues"), false).await;
    let before = roles(&d).await;
    assert_eq!(tick(&d).await, vec![(row.id, DeliveryOutcome::Started)]);
    // History: the original exchange, then assistant(tool_use) + tool(result) + the model's reply. No user row.
    let after = roles(&d).await;
    assert_eq!(after[..before.len()], before[..]);
    assert_eq!(after[before.len()..], ["assistant", "tool", "assistant"]);
    assert_eq!(
        after.iter().filter(|r| *r == "user").count(),
        before.iter().filter(|r| *r == "user").count(),
        "mutation 5: no user message was added"
    );
    // What the model saw: the pair is the LAST two messages, the result framed verbatim.
    let reqs = d.llm.requests();
    assert_eq!(reqs.len(), 1);
    let framed = format!(
        "{}\nscan found 3 issues",
        task_header(&row.id.0.to_string(), "capability", "echo", "completed")
    );
    assert_eq!(result_text(&reqs[0], &tool_use_id(&row)), framed);
    let last_assistant = reqs[0]
        .messages
        .iter()
        .rev()
        .find(|m| m.content.to_string().contains("\"type\":\"tool_use\""))
        .unwrap();
    assert_eq!(last_assistant.content[0]["name"], TASK_RESULT_TOOL);
    assert_eq!(
        last_assistant.content[0]["input"]["task_id"],
        row.id.0.to_string()
    );
    // The channel got exactly one End: the model's reply.
    let ends = d.sink.ends();
    assert_eq!(
        (ends.len(), ends[0].text.as_str(), ends[0].code.clone()),
        (1, "reply 0", None)
    );
    assert_eq!(d.sink.starts().len(), 1);
    // The task is delivered, its raw content dropped, its preview kept.
    let r = fresh(&d, row.id).await;
    assert_eq!(
        (
            r.delivery,
            r.result_content.is_none(),
            r.result_preview.as_deref()
        ),
        (DeliveryStatus::Delivered, true, Some("scan found 3 issues"))
    );
    // Exactly once: another tick adds no turn, no row, no End.
    assert!(tick(&d).await.is_empty());
    assert_eq!(
        (
            d.llm.requests().len(),
            roles(&d).await.len(),
            d.sink.ends().len()
        ),
        (1, after.len(), 1)
    );
}

/// Final fix F: a request whose history holds the synthetic `kubeclaw/task_result` tool_use also carries an inert
/// definition of it (the real API expects every `tool_use` name to be defined); a model that calls it is refused
/// with a fixed error result.
#[tokio::test]
async fn the_request_defines_the_task_result_tool_and_a_call_of_it_is_refused() {
    let d = world_scripted(vec![
        vec![
            StreamEvent::ToolCall {
                id: "toolu_model_call".into(),
                name: TASK_RESULT_TOOL.into(),
                arguments: json!({"task_id": "x"}),
            },
            StreamEvent::End {
                stop_reason: "tool_use".into(),
            },
        ],
        vec![
            StreamEvent::TextDelta("done".into()),
            StreamEvent::End {
                stop_reason: "end_turn".into(),
            },
        ],
    ])
    .await;
    let row = completed(&d, "marker", text("r"), false).await;
    assert_eq!(tick(&d).await, vec![(row.id, DeliveryOutcome::Started)]);
    let reqs = d.llm.requests();
    assert_eq!(reqs.len(), 2);
    for (i, req) in reqs.iter().enumerate() {
        let defs: Vec<_> = req
            .tools
            .iter()
            .filter(|t| t.name == TASK_RESULT_TOOL)
            .collect();
        assert_eq!(
            defs.len(),
            1,
            "request {i} defines the marker tool exactly once"
        );
        assert_eq!(
            defs[0].description,
            kubeclaw_coordinator::task::TASK_RESULT_TOOL_DESCRIPTION
        );
    }
    // The model's call of it: a fixed refusal, is_error true.
    let block = result_block(&reqs[1], "toolu_model_call");
    assert_eq!(block["is_error"], true);
    assert_eq!(
        block["content"],
        kubeclaw_coordinator::task::TASK_RESULT_TOOL_REFUSAL
    );
}

/// Positive control for F: a conversation without a delivered result gets no marker definition.
#[tokio::test]
async fn a_request_without_a_delivered_result_in_history_does_not_define_the_marker_tool() {
    let d = world(1).await;
    // A plain user turn on the same conversation (no task delivered).
    let ctx = TurnContext {
        started_via: None,
        kind: kubeclaw_coordinator::turn::TurnKind::Inbound,
        native_identity: None,
        native_message_id: None,
        origin: Default::default(),
        conversation: d.conv,
        principal: d.principal,
        channel_instance: "chan-1".into(),
        conversation_ref: "c1".into(),
        turn_id: TurnId(uuid::Uuid::new_v4().to_string()),
    };
    kubeclaw_coordinator::turn::run_turn(&d.deps, ctx, Some("hello".to_string()), vec![])
        .await
        .unwrap();
    let reqs = d.llm.requests();
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].tools.iter().all(|t| t.name != TASK_RESULT_TOOL));
}

#[tokio::test]
async fn failed_and_timed_out_tasks_also_deliver_with_their_own_framing() {
    let d = world(2).await;
    let failed = completed(&d, "bad", text("boom"), true).await;
    assert_eq!(tick(&d).await, vec![(failed.id, DeliveryOutcome::Started)]);
    let block = result_block(&d.llm.requests()[0], &tool_use_id(&failed));
    assert_eq!(
        block["content"],
        format!(
            "{}\nboom",
            task_header(&failed.id.0.to_string(), "capability", "echo", "failed")
        )
    );
    assert_eq!(block["is_error"], true);
    // A timeout: no result, the sweeper statement made it pending.
    running_task(&d.pool, d.principal, "c1", "slow").await;
    sqlx::query(
        "UPDATE task SET deadline_at = now() - interval '1 second' WHERE external_id = 'slow'",
    )
    .execute(&d.pool)
    .await
    .unwrap();
    let ids = task::timeout_overdue(&d.pool, 10).await.unwrap();
    assert_eq!(tick(&d).await, vec![(ids[0], DeliveryOutcome::Started)]);
    let block = result_block(
        &d.llm.requests()[1],
        &format!("toolu_task_{}", ids[0].0.simple()),
    );
    assert_eq!(
        block["content"],
        format!(
            "{}\n{TASK_TIMEOUT_RESULT_TEXT}",
            task_header(&ids[0].0.to_string(), "capability", "echo", "timed_out")
        )
    );
    assert_eq!(block["is_error"], true);
}

#[tokio::test]
async fn only_user_audience_attachments_reach_the_channel() {
    let d = world(2).await;
    let user = json!([{"type":"text","text":"chart made"},
        {"type":"image","data":PNG,"mimeType":"image/png","annotations":{"audience":["user"]}}]);
    let r1 = completed(&d, "chart", user, false).await;
    assert_eq!(tick(&d).await, vec![(r1.id, DeliveryOutcome::Started)]);
    let e1 = d.sink.ends().pop().unwrap();
    assert_eq!(
        e1.rich.attachments.len(),
        1,
        "the user-audience image is attached to the follow-up reply"
    );
    let stored: i64 =
        sqlx::query_scalar("SELECT count(*) FROM blob WHERE channel_instance_id = 'chan-1'")
            .fetch_one(&d.pool)
            .await
            .unwrap();
    assert_eq!(stored, 1, "and stored under the channel instance (G3)");
    // Positive/negative pair: a MODEL-only image is never delivered.
    let model_only = json!([{"type":"text","text":"internal"},
        {"type":"image","data":PNG,"mimeType":"image/png","annotations":{"audience":["assistant"]}}]);
    let r2 = completed(&d, "internal", model_only, false).await;
    assert_eq!(tick(&d).await, vec![(r2.id, DeliveryOutcome::Started)]);
    assert!(d.sink.ends().pop().unwrap().rich.attachments.is_empty());
}

#[tokio::test]
async fn an_over_long_result_is_truncated_after_audience_filtering_through_the_real_turn() {
    let d = world(1).await;
    let row = completed(&d, "long", text(&"x".repeat(16_001)), false).await;
    tick(&d).await;
    let seen = result_text(&d.llm.requests()[0], &tool_use_id(&row));
    let header = task_header(&row.id.0.to_string(), "capability", "echo", "completed");
    assert_eq!(
        seen,
        format!(
            "{header}\n{}\n[truncated: 1 more characters omitted]",
            "x".repeat(16_000)
        )
    );
}

/// Mutation 12: a STALE worker (it read the row while it was still pending; another replica delivered it meanwhile)
/// cannot inject a second pair. Deterministic: the stale read is taken BEFORE the delivery, no interleaving involved.
#[tokio::test]
async fn a_stale_worker_cannot_inject_a_second_pair() {
    let d = world(1).await;
    let row = completed(&d, "race", text("r"), false).await;
    let stale = fresh(&d, row.id).await; // pending, raw content still present
    assert_eq!(tick(&d).await, vec![(row.id, DeliveryOutcome::Started)]);
    let llm2 = Arc::new(FakeLlm::scripted(replies(1)));
    let sink2 = Arc::new(RecordingSink::default());
    let deps2 = deps_on(&d.pool, llm2.clone(), sink2.clone());
    let ctx = TurnContext {
        started_via: None,
        kind: kubeclaw_coordinator::turn::TurnKind::TaskResult,
        native_identity: None,
        native_message_id: None,
        origin: Default::default(),
        conversation: d.conv,
        principal: d.principal,
        channel_instance: "chan-1".into(),
        conversation_ref: "c1".into(),
        turn_id: TurnId(uuid::Uuid::new_v4().to_string()),
    };
    let injection = build_injection(stale).unwrap();
    tokio::time::timeout(HANG, run_followup_turn(&deps2, ctx, vec![injection]))
        .await
        .expect("no hang")
        .unwrap();
    let pairs: i64 = sqlx::query_scalar("SELECT count(*) FROM message WHERE conversation_id = $1 AND role = 'assistant' AND content::text LIKE '%kubeclaw/task_result%'")
        .bind(d.conv.0).fetch_one(&d.pool).await.unwrap();
    assert_eq!(pairs, 1, "exactly one synthetic pair in history");
    assert!(
        llm2.requests().is_empty(),
        "the stale turn never reached a model"
    );
    let ends = sink2.ends();
    assert_eq!(
        (ends.len(), ends[0].error.as_deref(), ends[0].code.clone()),
        (1, Some(TURN_ERROR_MESSAGE), None),
        "it ended with the fixed generic error"
    );
    assert_eq!(
        d.sink.ends().len(),
        1,
        "and the winner's single reply stands"
    );
}

#[tokio::test]
async fn a_vanished_conversation_is_undeliverable_audited_and_silent() {
    let d = world(1).await;
    let row = completed(&d, "gone", text("r"), false).await;
    sqlx::query("DELETE FROM conversation WHERE id = $1")
        .bind(d.conv.0)
        .execute(&d.pool)
        .await
        .unwrap();
    assert_eq!(fresh(&d, row.id).await.conversation_id, None);
    assert_eq!(
        tick(&d).await,
        vec![(row.id, DeliveryOutcome::Undeliverable("conversation_gone"))]
    );
    let r = fresh(&d, row.id).await;
    assert_eq!(
        (r.delivery, r.delivery_reason.as_deref()),
        (DeliveryStatus::Undeliverable, Some("conversation_gone"))
    );
    assert!(
        d.sink.ends().is_empty() && d.sink.starts().is_empty(),
        "no notice: there is nobody to tell"
    );
    assert_eq!(d.llm.requests().len(), 0);
    let audit: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1 AND verdict = 'deny' AND reason LIKE 'task result undeliverable%' AND via = 'capability:echo'")
        .bind(format!("task:{}", row.id.0)).fetch_one(&d.pool).await.unwrap();
    assert_eq!(audit, 1);
}

/// Mutation 6: access lost => refused, audited, and the channel is told NOTHING.
#[tokio::test]
async fn a_disabled_principal_or_a_revoked_grant_refuses_the_delivery_without_any_notice() {
    let d = world(1).await;
    let a = completed(&d, "disabled", text("r"), false).await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(d.principal.0)
        .execute(&d.pool)
        .await
        .unwrap();
    assert_eq!(
        tick(&d).await,
        vec![(a.id, DeliveryOutcome::Refused("principal_disabled"))]
    );
    assert_eq!(fresh(&d, a.id).await.delivery, DeliveryStatus::Refused);
    assert!(
        d.sink.ends().is_empty() && d.sink.starts().is_empty() && d.llm.requests().is_empty(),
        "no notice to the channel"
    );
    let audit: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1 AND verdict = 'deny' AND reason LIKE 'task result refused%'")
        .bind(format!("task:{}", a.id.0)).fetch_one(&d.pool).await.unwrap();
    assert_eq!(audit, 1);

    // Authorization re-check: remove the grants of capability:echo at delivery time.
    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE id = $1"#)
        .bind(d.principal.0)
        .execute(&d.pool)
        .await
        .unwrap();
    let b = completed(&d, "revoked", text("r"), false).await;
    sqlx::query("DELETE FROM role_binding WHERE subject_kind = 'user' AND subject_id = $1")
        .bind(d.principal.0.to_string())
        .execute(&d.pool)
        .await
        .unwrap();
    assert_eq!(
        tick(&d).await,
        vec![(b.id, DeliveryOutcome::Refused("authorization"))]
    );
    assert!(d.sink.ends().is_empty());
    // The slot was released: positive control, with the grant back the next task is delivered.
    grant_both(&d.pool, &d.principal, "chan-1", "capability:echo").await;
    let c = completed(&d, "granted", text("r"), false).await;
    assert_eq!(tick(&d).await, vec![(c.id, DeliveryOutcome::Started)]);
    assert_eq!(d.sink.ends().len(), 1);
}

/// Mutation 11: the worker never awaits a busy conversation.
#[tokio::test]
async fn a_busy_conversation_defers_with_backoff_and_delivers_when_it_frees() {
    let d = world(1).await;
    let row = completed(&d, "busy", text("r"), false).await;
    let busy = d
        .deps
        .turn_control
        .try_start(
            SlotKey::new("chan-1", "c1"),
            Admission {
                turn_id: "user-turn".into(),
                owner: Owner::new(d.principal, ""),
                idempotency_key: None,
            },
        )
        .expect("the conversation starts idle");
    assert_eq!(tick(&d).await, vec![(row.id, DeliveryOutcome::Deferred)]);
    let r = fresh(&d, row.id).await;
    assert_eq!(
        (r.delivery, r.delivery_attempts),
        (DeliveryStatus::Pending, 1)
    );
    assert!(
        r.next_attempt_at.unwrap() > chrono::Utc::now(),
        "backed off"
    );
    assert_eq!(
        (d.llm.requests().len(), d.sink.ends().len()),
        (0, 0),
        "nothing ran"
    );
    // Not due yet: the next tick does not even look at it.
    assert!(tick(&d).await.is_empty());
    drop(busy);
    make_due(&d, row.id).await;
    assert_eq!(tick(&d).await, vec![(row.id, DeliveryOutcome::Started)]);
    assert_eq!(fresh(&d, row.id).await.delivery, DeliveryStatus::Delivered);
}

/// `world` with a GATED LLM: every follow-up parks at the model until the test releases a permit, so which
/// conversation slot is held when is decided by the test, never by scheduling.
async fn gated_world() -> (
    D,
    tokio::sync::mpsc::UnboundedReceiver<usize>,
    Arc<tokio::sync::Semaphore>,
) {
    let (gate_llm, started, release) = gated();
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    let sink = Arc::new(RecordingSink::default());
    let deps = Arc::new(rich_deps(
        pool.clone(),
        gate_llm,
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        sink.clone(),
    ));
    let d = D {
        pool,
        _g: g,
        principal: t.principal,
        deps,
        llm: Arc::new(FakeLlm::scripted(vec![])),
        sink,
        conv: t.conv,
    };
    (d, started, release)
}

async fn until_idle(d: &D) {
    tokio::time::timeout(
        HANG,
        d.deps.turn_control.wait_idle(&SlotKey::new("chan-1", "c1")),
    )
    .await
    .expect("the slot was released");
}

#[tokio::test]
async fn two_results_for_one_conversation_are_delivered_one_at_a_time_never_queued() {
    let (d, mut started, release) = gated_world().await;
    let a = completed(&d, "a", text("first"), false).await;
    let b = completed(&d, "b", text("second"), false).await;
    // A NON-waiting tick: `a`'s follow-up is parked at the gated model while it holds the conversation's slot, so `b`
    // is deferred whatever the scheduling (nothing queues, nothing waits).
    let outcomes = deliver_pending(&d.deps, chrono::Utc::now()).await.unwrap();
    assert_eq!(
        outcomes,
        vec![
            (a.id, DeliveryOutcome::Started),
            (b.id, DeliveryOutcome::Deferred)
        ]
    );
    tokio::time::timeout(HANG, started.recv())
        .await
        .expect("a reached the model")
        .unwrap();
    release.add_permits(1);
    tokio::time::timeout(HANG, async {
        while d.sink.ends().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    until_idle(&d).await;
    make_due(&d, b.id).await;
    release.add_permits(1);
    assert_eq!(tick(&d).await, vec![(b.id, DeliveryOutcome::Started)]);
    assert_eq!(d.sink.ends().len(), 2);
}

/// Ruling: an Err from an attempt defers with backoff and COUNTS, so a broken row reaches the 50 / 24 h caps instead of
/// being retried every tick for ever.
struct FailingPolicy;

#[async_trait::async_trait]
impl kubeclaw_policy::PolicyEngine for FailingPolicy {
    async fn authorize(
        &self,
        _req: &kubeclaw_policy::AuthzRequest,
    ) -> anyhow::Result<kubeclaw_policy::Decision> {
        anyhow::bail!("policy store down")
    }
    async fn effective_grants(
        &self,
        _principal: PrincipalId,
    ) -> anyhow::Result<kubeclaw_policy::PermissionSet> {
        anyhow::bail!("policy store down")
    }
}

#[tokio::test]
async fn an_erroring_attempt_defers_with_backoff_counts_and_reaches_the_cap() {
    let d = world(0).await;
    let mut broken = rich_deps(
        d.pool.clone(),
        d.llm.clone(),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        d.sink.clone(),
    );
    broken.policy = Arc::new(FailingPolicy);
    let broken = Arc::new(broken);
    let row = completed(&d, "err", text("r"), false).await;
    assert!(
        tokio::time::timeout(HANG, task_tick_and_wait(&broken))
            .await
            .unwrap()
            .is_empty(),
        "an errored attempt reports no outcome"
    );
    let r = fresh(&d, row.id).await;
    assert_eq!(
        (r.delivery, r.delivery_attempts),
        (DeliveryStatus::Pending, 1)
    );
    assert!(
        r.next_attempt_at.unwrap() > chrono::Utc::now(),
        "backed off, not retried on the next tick"
    );
    assert!(tokio::time::timeout(HANG, task_tick_and_wait(&broken))
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        fresh(&d, row.id).await.delivery_attempts,
        1,
        "the second tick did not even look at it"
    );
    // The cap now applies: at 50 attempts a healthy worker gives up (and tells the channel once).
    sqlx::query("UPDATE task SET delivery_attempts = 50, next_attempt_at = now() - interval '1 second' WHERE id = $1")
        .bind(row.id.0).execute(&d.pool).await.unwrap();
    assert_eq!(tick(&d).await, vec![(row.id, DeliveryOutcome::GaveUp)]);
}

/// Ruling: a STARTED follow-up is leased (not re-attempted, no attempt counted); one that fails BEFORE its injection
/// is deferred exactly once by its own task.
#[tokio::test]
async fn a_started_follow_up_is_leased_and_one_that_fails_before_injection_defers_once() {
    let d = world(1).await;
    let row = completed(&d, "leased", text("r"), false).await;
    let outcomes = deliver_pending(&d.deps, chrono::Utc::now()).await.unwrap();
    assert_eq!(outcomes, vec![(row.id, DeliveryOutcome::Started)]);
    let r = fresh(&d, row.id).await;
    assert_eq!(r.delivery_attempts, 0, "a lease is not an attempt");
    assert!(
        r.next_attempt_at.unwrap() > chrono::Utc::now() + chrono::Duration::minutes(5),
        "leased out of the queue at once"
    );
    tokio::time::timeout(HANG, async {
        while d.sink.ends().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    until_idle(&d).await;
    // Fails before the injection: the raw content is gone, so `build_injection` refuses; the follow-up task defers once.
    let dropped = completed(&d, "dropped", text("r"), false).await;
    sqlx::query("UPDATE task SET result_content = NULL WHERE id = $1")
        .bind(dropped.id.0)
        .execute(&d.pool)
        .await
        .unwrap();
    assert_eq!(tick(&d).await, vec![(dropped.id, DeliveryOutcome::Started)]);
    let r = fresh(&d, dropped.id).await;
    assert_eq!(
        (r.delivery, r.delivery_attempts),
        (DeliveryStatus::Pending, 1),
        "deferred exactly once"
    );
    let wait = r.next_attempt_at.unwrap() - chrono::Utc::now();
    assert!(
        wait < chrono::Duration::minutes(1),
        "the backoff replaced the lease: {wait}"
    );
    assert!(
        tick(&d).await.is_empty(),
        "not due: the next tick leaves it alone"
    );
    assert_eq!(fresh(&d, dropped.id).await.delivery_attempts, 1);
    assert!(
        d.sink.starts().len() == 1,
        "the failed follow-up sent nothing to the channel"
    );
}

#[tokio::test]
async fn an_exhausted_llm_turn_quota_defers_before_anything_is_sent() {
    let d = world(1).await;
    let row = completed(&d, "quota", text("r"), false).await;
    sqlx::query("INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) VALUES ($1, NULL, 'llm_turn', 0, 1, 0.0, now())")
        .bind(d.principal.0).execute(&d.pool).await.unwrap();
    assert_eq!(tick(&d).await, vec![(row.id, DeliveryOutcome::Deferred)]);
    assert!(
        d.sink.starts().is_empty() && d.sink.ends().is_empty(),
        "no Start, no End, no error text to the channel"
    );
    assert_eq!(fresh(&d, row.id).await.delivery_attempts, 1);
    // Positive control: one token in the bucket and the task is delivered.
    sqlx::query("UPDATE quota_bucket SET tokens = 1 WHERE principal = $1 AND kind = 'llm_turn'")
        .bind(d.principal.0)
        .execute(&d.pool)
        .await
        .unwrap();
    make_due(&d, row.id).await;
    assert_eq!(tick(&d).await, vec![(row.id, DeliveryOutcome::Started)]);
}

/// Mutations 20 and 27: the defer cap sends ONE fixed notice with no task content, once.
#[tokio::test]
async fn fifty_attempts_or_a_day_gives_up_with_exactly_one_generic_notice() {
    let d = world(0).await;
    let by_attempts = completed(&d, "attempts", text("SECRET RESULT"), false).await;
    sqlx::query("UPDATE task SET delivery_attempts = 50 WHERE id = $1")
        .bind(by_attempts.id.0)
        .execute(&d.pool)
        .await
        .unwrap();
    assert_eq!(
        tick(&d).await,
        vec![(by_attempts.id, DeliveryOutcome::GaveUp)]
    );
    let r = fresh(&d, by_attempts.id).await;
    assert_eq!(
        (r.delivery, r.delivery_reason.as_deref()),
        (DeliveryStatus::Undeliverable, Some("deferred_too_long"))
    );
    let ends = d.sink.ends();
    assert_eq!(ends.len(), 1, "exactly one notice");
    assert_eq!(ends[0].code.as_deref(), Some(TASK_UNDELIVERABLE_CODE));
    assert_eq!(ends[0].error.as_deref(), Some(TASK_UNDELIVERABLE_MESSAGE));
    let everything = format!("{:?}", ends[0]);
    assert!(
        !everything.contains("SECRET RESULT")
            && !everything.contains("task attempts")
            && !everything.contains(&by_attempts.id.0.to_string()),
        "no task content, description or id: {everything}"
    );
    assert!(r.notice_sent_at.is_some());
    assert_eq!(
        d.sink.starts().len(),
        1,
        "the notice is a Start/End pair so an adapter can route it"
    );
    assert!(
        tick(&d).await.is_empty() && d.sink.ends().len() == 1,
        "no retry loop"
    );

    // The 24 h bound.
    let by_age = completed(&d, "age", text("r"), false).await;
    sqlx::query("UPDATE task SET ended_at = now() - interval '25 hours' WHERE id = $1")
        .bind(by_age.id.0)
        .execute(&d.pool)
        .await
        .unwrap();
    assert_eq!(tick(&d).await, vec![(by_age.id, DeliveryOutcome::GaveUp)]);
    assert_eq!(d.sink.ends().len(), 2);

    // A vanished conversation gets NO notice even at the cap.
    let gone = completed(&d, "gone", text("r"), false).await;
    sqlx::query("UPDATE task SET delivery_attempts = 50 WHERE id = $1")
        .bind(gone.id.0)
        .execute(&d.pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM conversation WHERE id = $1")
        .bind(d.conv.0)
        .execute(&d.pool)
        .await
        .unwrap();
    assert_eq!(tick(&d).await, vec![(gone.id, DeliveryOutcome::GaveUp)]);
    assert_eq!(d.sink.ends().len(), 2, "no third notice");
}

#[tokio::test]
async fn a_cancelled_task_gets_no_follow_up_and_a_restart_picks_up_pending_rows() {
    let d = world(1).await;
    let pending = completed(&d, "c", text("r"), false).await;
    let stopped = running_task(&d.pool, d.principal, "c1", "stopped").await;
    task::cancel_owned_task(&d.pool, d.principal, "chan-1", "c1", stopped.id)
        .await
        .unwrap();
    // A "crashed worker" left the completed row pending with attempts behind it; a brand-new TurnControl and
    // TurnDeps (a restart) deliver it.
    sqlx::query("UPDATE task SET delivery_attempts = 3, next_attempt_at = now() - interval '1 second' WHERE id = $1")
        .bind(pending.id.0).execute(&d.pool).await.unwrap();
    let llm = Arc::new(FakeLlm::scripted(replies(1)));
    let sink = Arc::new(RecordingSink::default());
    let restarted = deps_on(&d.pool, llm.clone(), sink.clone());
    let outcomes = tokio::time::timeout(HANG, task_tick_and_wait(&restarted))
        .await
        .unwrap();
    assert_eq!(
        outcomes,
        vec![(pending.id, DeliveryOutcome::Started)],
        "only the completed task: the cancelled one never entered the delivery machine"
    );
    assert_eq!(fresh(&d, stopped.id).await.delivery, DeliveryStatus::None);
    assert_eq!((llm.requests().len(), sink.ends().len()), (1, 1));
}

/// A follow-up parked at the gated model, mid-turn: (the world, the parked runner, the delivered row).
async fn parked_follow_up() -> (
    D,
    tokio::task::JoinHandle<Vec<(task::TaskId, DeliveryOutcome)>>,
    TaskRow,
) {
    let (d, mut started, _release) = gated_world().await;
    let row = completed(&d, "cancelme", text("r"), false).await;
    let runner = tokio::spawn({
        let deps = d.deps.clone();
        async move { task_tick_and_wait(&deps).await }
    });
    tokio::time::timeout(HANG, started.recv())
        .await
        .expect("the follow-up reached the LLM")
        .unwrap();
    (d, runner, row)
}

async fn assert_cancelled_follow_up(
    d: &D,
    runner: tokio::task::JoinHandle<Vec<(task::TaskId, DeliveryOutcome)>>,
    row: &TaskRow,
) {
    let outcomes = tokio::time::timeout(HANG, runner).await.unwrap().unwrap();
    assert_eq!(outcomes, vec![(row.id, DeliveryOutcome::Started)]);
    assert_eq!(
        d.sink.ends().last().unwrap().code.as_deref(),
        Some(kubeclaw_coordinator::turn::TURN_CANCELLED_CODE)
    );
    // The pair was injected before the cancel: delivered, and the history keeps it.
    assert_eq!(fresh(d, row.id).await.delivery, DeliveryStatus::Delivered);
}

/// The follow-up turn holds the slot and has the principal as its owner: the principal's CANCEL stops it.
#[tokio::test]
async fn the_follow_up_turn_is_cancellable_by_its_owner() {
    let (d, runner, row) = parked_follow_up().await;
    let report = d.deps.turn_control.cancel_for_owner(
        &SlotKey::new("chan-1", "c1"),
        &Owner::new(d.principal, ""),
        Canceller::Principal(d.principal),
    );
    assert!(
        report.running,
        "the follow-up turn is the owner's running turn"
    );
    assert_cancelled_follow_up(&d, runner, &row).await;
}

/// ...and so does an operator, through `POST /admin/turns/:turn_id/cancel` (spec §14.2).
#[tokio::test]
async fn the_follow_up_turn_is_cancellable_by_an_operator_through_admin_turns() {
    let (d, runner, row) = parked_follow_up().await;
    kubeclaw_store::seed_admin(&d.pool, "root", "pw-root-admin-1")
        .await
        .unwrap();
    let addr = spawn_admin_server_with_turns(d.pool.clone(), d.deps.turn_control.clone()).await;
    let token = http_login(addr, "root", "pw-root-admin-1").await;
    let c = reqwest::Client::new();
    let listed: Value = c
        .get(format!("http://{addr}/admin/turns"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let turn = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["conversation_ref"] == "c1" && t["status"] == "running")
        .expect("the follow-up is a running turn in the admin list");
    assert_eq!(turn["user"]["username"], "alice");
    let resp = c
        .post(format!(
            "http://{addr}/admin/turns/{}/cancel",
            turn["id"].as_str().unwrap()
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 202);
    assert_eq!(resp.json::<Value>().await.unwrap()["status"], "running");
    assert_cancelled_follow_up(&d, runner, &row).await;
}

#[tokio::test]
async fn the_scheduler_tick_also_runs_the_task_tick() {
    let d = world(1).await;
    let row = completed(&d, "viasched", text("r"), false).await;
    let pass = kubeclaw_coordinator::schedule::scheduler_tick(&d.deps).await; // returns: the follow-up is detached
    assert_eq!(pass, kubeclaw_coordinator::supervise::PassResult::Ok, "a clean tick is an ok pass");
    tokio::time::timeout(HANG, async {
        while d.sink.ends().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the detached follow-up ended");
    assert_eq!(fresh(&d, row.id).await.delivery, DeliveryStatus::Delivered);
}

/// The scheduler's pass covers the task tick: a step failing as a whole (here every store call, on a closed pool) is a
/// `Failed` pass, and a clean task tick is `Ok`.
#[tokio::test]
async fn a_failing_task_tick_step_is_a_failed_pass() {
    use kubeclaw_coordinator::supervise::PassResult;
    let d = world(0).await;
    assert_eq!(kubeclaw_coordinator::task::task_tick(&d.deps).await, PassResult::Ok);
    d.pool.close().await;
    assert_eq!(kubeclaw_coordinator::task::task_tick(&d.deps).await, PassResult::Failed);
}

/// Final fix G (Task 5 a/e): the principal is re-checked BEFORE the give-up notice. A user who lost access gets
/// nothing, however old the result is.
#[tokio::test]
async fn a_disabled_principal_gets_no_give_up_notice_for_an_expired_result() {
    let d = world(0).await;
    let row = completed(&d, "expired", text("SECRET"), false).await;
    sqlx::query("UPDATE task SET delivery_attempts = 50 WHERE id = $1")
        .bind(row.id.0)
        .execute(&d.pool)
        .await
        .unwrap();
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(d.principal.0)
        .execute(&d.pool)
        .await
        .unwrap();
    assert_eq!(
        tick(&d).await,
        vec![(row.id, DeliveryOutcome::Refused("principal_disabled"))]
    );
    assert!(
        d.sink.starts().is_empty() && d.sink.ends().is_empty(),
        "no Start, no End, no notice: access was lost"
    );
    let r = fresh(&d, row.id).await;
    assert_eq!(
        (r.delivery, r.delivery_reason.as_deref(), r.notice_sent_at),
        (DeliveryStatus::Refused, Some("principal_disabled"), None)
    );
    let audited: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1 AND reason = 'task result refused: principal_disabled'")
        .bind(format!("task:{}", row.id.0)).fetch_one(&d.pool).await.unwrap();
    assert_eq!(audited, 1);
}

/// Final fix G (Task 5 b): a follow-up the user (or an admin) cancelled BEFORE its injection is refused for good
/// (audited, no notice: the cancelled turn already ended with its own coded End) instead of being redelivered
/// after the backoff. Deterministic: on the single-threaded test runtime the spawned follow-up cannot run until the
/// test awaits, so the cancel is recorded before its body starts.
#[tokio::test]
async fn a_follow_up_cancelled_before_its_injection_is_refused_and_never_redelivered() {
    use kubeclaw_coordinator::turn::TURN_CANCELLED_CODE;
    let d = world(1).await;
    let row = completed(&d, "cancelme", text("r"), false).await;
    let before = roles(&d).await;
    assert_eq!(
        deliver_pending(&d.deps, chrono::Utc::now()).await.unwrap(),
        vec![(row.id, DeliveryOutcome::Started)]
    );
    let running = d.deps.turn_control.snapshot();
    assert_eq!(
        running.len(),
        1,
        "the follow-up holds the conversation slot"
    );
    assert!(matches!(
        d.deps
            .turn_control
            .cancel_turn(&running[0].turn_id, Canceller::Principal(d.principal)),
        kubeclaw_coordinator::turn::control::TurnCancel::Running
    ));
    tokio::time::timeout(
        HANG,
        d.deps.turn_control.wait_idle(&SlotKey::new("chan-1", "c1")),
    )
    .await
    .expect("the cancelled follow-up ends");
    let r = fresh(&d, row.id).await;
    assert_eq!(
        (r.delivery, r.delivery_reason.as_deref()),
        (DeliveryStatus::Refused, Some("followup_cancelled"))
    );
    assert_eq!(roles(&d).await, before, "nothing was injected");
    let ends = d.sink.ends();
    assert_eq!(
        (ends.len(), ends[0].code.as_deref()),
        (1, Some(TURN_CANCELLED_CODE)),
        "exactly the cancelled turn's own End, no extra notice"
    );
    let audited: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1 AND reason = 'task result refused: followup_cancelled'")
        .bind(format!("task:{}", row.id.0)).fetch_one(&d.pool).await.unwrap();
    assert_eq!(audited, 1);
    // Never redelivered.
    make_due(&d, row.id).await;
    assert!(tick(&d).await.is_empty());
    assert!(d.llm.requests().is_empty());
}

/// A coordinator that restarted (fresh `ConnectionRegistry`) while a result was pending: the 5 s tick routinely beats
/// the adapters re-registering. The follow-up must NOT run (no LLM call, no `llm_turn` charge, no injection) and the row
/// stays pending; once the adapter attaches it is delivered exactly once.
#[tokio::test]
async fn a_pending_result_waits_for_the_adapter_after_a_restart_and_is_delivered_once_it_attaches()
{
    let d = world(1).await;
    let row = completed(&d, "restart", text("scan done"), false).await;
    let registry = Arc::new(kubeclaw_coordinator::ConnectionRegistry::new());
    let mut deps = rich_deps(
        d.pool.clone(),
        d.llm.clone(),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        Arc::new(kubeclaw_coordinator::RegistryOutboundSink::new(
            registry.clone(),
        )),
    );
    deps.turn_control = d.deps.turn_control.clone();
    let deps = Arc::new(deps);
    sqlx::query("INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) VALUES ($1, NULL, 'llm_turn', 5, 5, 0.0, now())")
        .bind(d.principal.0).execute(&d.pool).await.unwrap();
    let charged = || async {
        sqlx::query_scalar::<_, f64>(
            "SELECT tokens::float8 FROM quota_bucket WHERE principal = $1 AND kind = 'llm_turn'",
        )
        .bind(d.principal.0)
        .fetch_one(&d.pool)
        .await
        .unwrap()
    };
    let before = charged().await;
    let outcomes = tokio::time::timeout(HANG, task_tick_and_wait(&deps))
        .await
        .unwrap();
    assert_eq!(outcomes, vec![(row.id, DeliveryOutcome::Deferred)]);
    let r = fresh(&d, row.id).await;
    assert_eq!(
        r.delivery,
        DeliveryStatus::Pending,
        "never marked delivered"
    );
    assert_eq!(
        r.delivery_attempts, 1,
        "the wait counts toward the give-up cap"
    );
    assert_eq!(
        d.llm.requests().len(),
        0,
        "no LLM call for a turn nobody receives"
    );
    assert_eq!(charged().await, before, "no llm_turn charge");
    assert_eq!(roles(&d).await, vec!["user", "assistant"], "no injection");

    // The adapter attaches; the row is due again.
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    registry.attach("chan-1".into(), Default::default(), tx, "h".into());
    make_due(&d, row.id).await;
    let outcomes = tokio::time::timeout(HANG, task_tick_and_wait(&deps))
        .await
        .unwrap();
    assert_eq!(outcomes, vec![(row.id, DeliveryOutcome::Started)]);
    assert_eq!(fresh(&d, row.id).await.delivery, DeliveryStatus::Delivered);
    assert_eq!(d.llm.requests().len(), 1);
    assert!(
        next_outbound_end(&mut rx).is_some(),
        "the adapter got the reply"
    );
    // And never twice.
    make_due(&d, row.id).await;
    assert!(tokio::time::timeout(HANG, task_tick_and_wait(&deps))
        .await
        .unwrap()
        .is_empty());
    assert_eq!(d.llm.requests().len(), 1);
}

/// #155: a task follow-up is durable for an `acks` instance: its conversation exists when the End is produced, so the End
/// is stored (here the only live session is a plain one, so it is stored and not sent) and an `acks` session gets it.
#[tokio::test]
async fn a_task_follow_up_end_for_an_acks_instance_is_stored_under_its_conversation() {
    let d = world(1).await;
    let row = completed(&d, "acks", text("scan done"), false).await;
    let registry = Arc::new(kubeclaw_coordinator::ConnectionRegistry::new());
    registry.set_instance_acks("chan-1", true);
    let sink = Arc::new(kubeclaw_coordinator::RegistryOutboundSink::new(
        registry.clone(),
    ));
    sink.set_pool(d.pool.clone());
    let mut deps = rich_deps(
        d.pool.clone(),
        d.llm.clone(),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        sink,
    );
    deps.turn_control = d.deps.turn_control.clone();
    let deps = Arc::new(deps);
    // A live session (plain, so a stored End is not sent to it) lets the follow-up start.
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    registry.attach("chan-1".into(), Default::default(), tx, "h".into());
    let outcomes = tokio::time::timeout(HANG, task_tick_and_wait(&deps))
        .await
        .unwrap();
    assert_eq!(outcomes, vec![(row.id, DeliveryOutcome::Started)]);
    let stored = kubeclaw_store::channel_outbound::pending_for_instance(&d.pool, "chan-1", 10)
        .await
        .unwrap();
    assert_eq!(stored.len(), 1, "the follow-up's End was stored");
    assert_eq!(stored[0].conversation_ref, "c1");
    assert!(
        next_outbound_end(&mut rx).is_none(),
        "a plain session never receives a stored End"
    );
}

/// Spec 5.1 / P8: a task follow-up is an originated turn, never DIRECT, so a tool that needs the user's own key is refused with no
/// Job even for a keyed, enabled, fully granted user.
#[tokio::test]
async fn the_follow_up_turn_is_never_direct() {
    let call = vec![
        StreamEvent::ToolCall {
            id: "c1".into(),
            name: "crm_lookup".into(),
            arguments: json!({}),
        },
        StreamEvent::End {
            stop_reason: "tool_use".into(),
        },
    ];
    let mut script = vec![call];
    script.extend(replies(1));
    let d = world_scripted(script).await;
    let tmpl = uuid::Uuid::new_v4();
    sqlx::query("INSERT INTO service (id, name, owner_user_id, scope, host, port, path_prefix, position, shared_secret, status, created_by, created_at, updated_at) VALUES ($1, 'crm', NULL, 'per_user', 'api.acme.test', 443, '', '{\"type\":\"bearer\"}'::jsonb, NULL, 'active', 'test', now(), now())")
        .bind(tmpl).execute(&d.pool).await.unwrap();
    sqlx::query("INSERT INTO secret_meta (owner_user_id, key, mode, external_ref, version, updated_at, updated_by) VALUES ($1, $2, 'managed', NULL, 1, now(), 'test')")
        .bind(d.principal.0).bind(tmpl.to_string()).execute(&d.pool).await.unwrap();
    sqlx::query("INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace) VALUES ('crm_lookup', $1, 'd', '{}'::jsonb, '{crm}', '{}'::jsonb, 30, false)")
        .bind(format!("registry.example/crm_lookup@sha256:{}", "0".repeat(64)))
        .execute(&d.pool).await.unwrap();
    grant_both(&d.pool, &d.principal, "chan-1", "tool:crm_lookup").await;
    grant_both(&d.pool, &d.principal, "chan-1", "credential:crm").await;
    completed(&d, "scan-1", text("done"), false).await;
    tick(&d).await;
    let seen = d
        .llm
        .requests()
        .iter()
        .flat_map(|r| r.messages.iter())
        .flat_map(|m| m.content.as_array().into_iter().flatten())
        .any(|b| {
            b["type"] == "tool_result"
                && b["tool_use_id"] == "c1"
                && b["content"]
                    .to_string()
                    .contains("crm needs a direct conversation")
        });
    assert!(seen, "the follow-up turn must be refused as not DIRECT");
}

const RES: &str = "kubeclaw.on_tool_result";

/// `d` with a guard capability `ga` (hooks on_tool_result, granted to alice) answering `answer`; the follow-up turns run on `deps`.
async fn guarded(
    d: &D,
    cfg: Value,
    answer: Option<(CallResult, Option<Value>)>,
) -> (Arc<TurnDeps>, Arc<FakeCapability>) {
    guarded_with(d, cfg, answer, true).await
}

/// `guarded`, optionally WITHOUT the `invoke capability:ga` grant for the task owner.
async fn guarded_with(
    d: &D,
    cfg: Value,
    answer: Option<(CallResult, Option<Value>)>,
    grant: bool,
) -> (Arc<TurnDeps>, Arc<FakeCapability>) {
    seed_capability(&d.pool, "ga", "http://ga.test/mcp", &[RES]).await;
    sqlx::query("UPDATE capability_manifest SET hook_config = $1 WHERE name = 'ga'")
        .bind(json!({ RES: cfg }))
        .execute(&d.pool)
        .await
        .unwrap();
    if grant {
        grant_both(&d.pool, &d.principal, "chan-1", "capability:ga").await;
    }
    let mut cap = FakeCapability::new(vec![], HashMap::new());
    if let Some((r, m)) = answer {
        cap = cap.with_endpoint_answer("http://ga.test/mcp", RES, r, m);
    }
    let cap = Arc::new(cap);
    let deps = Arc::new(rich_deps(
        d.pool.clone(),
        d.llm.clone(),
        cap.clone(),
        d.sink.clone(),
    ));
    (deps, cap)
}

async fn tick_on(deps: &Arc<TurnDeps>) -> Vec<(task::TaskId, DeliveryOutcome)> {
    tokio::time::timeout(HANG, task_tick_and_wait(deps))
        .await
        .expect("a tick must not hang")
}

async fn guard_rows(d: &D) -> Vec<(String, String, String, Option<String>)> {
    sqlx::query_as("SELECT resource, verdict, reason, turn_id FROM authz_audit WHERE resource LIKE 'guard:%' ORDER BY id")
        .fetch_all(&d.pool)
        .await
        .unwrap()
}

fn deny() -> Option<(CallResult, Option<Value>)> {
    Some((
        CallResult {
            content: json!([]),
            is_error: false, structured_content: None,
        },
        Some(json!({"kubeclaw/verdict": "deny"})),
    ))
}

#[tokio::test]
async fn the_result_guard_of_a_capability_task_names_its_tool_and_a_task_without_one_does_not() {
    for (origin, want) in [
        (Some("slow_task"), json!({"capability": "echo", "raw_tool": "slow_task"})),
        (None, json!({})),
    ] {
        let d = world(1).await;
        let (deps, cap) = guarded(&d, json!({}), None).await;
        let row = completed(&d, "scan-1", text("scan output"), false).await;
        set_origin(&d, row.id, origin).await;
        assert_eq!(tick_on(&deps).await, vec![(row.id, DeliveryOutcome::Started)]);
        let args: Vec<Value> = cap
            .arguments()
            .into_iter()
            .filter(|(e, _)| e == "http://ga.test/mcp")
            .map(|(_, a)| a)
            .collect();
        let mut expected = json!({"tool": "echo", "source": "task", "is_error": false, "turn_kind": "task_result", "filtered": false});
        for (k, v) in want.as_object().unwrap() {
            expected[k] = v.clone();
        }
        assert_eq!(args, vec![expected], "origin_tool {origin:?}");
    }
}

#[tokio::test]
async fn a_task_result_stored_redacted_is_shown_to_the_guard_as_filtered() {
    for (stored, want) in [("redacted", true), ("withheld", true), ("none", false)] {
        let d = world(1).await;
        let (deps, cap) = guarded(&d, json!({}), None).await;
        let row = completed(&d, "scan-1", text("scan output"), false).await;
        sqlx::query("UPDATE task SET result_filtered = $2 WHERE id = $1")
            .bind(row.id.0)
            .bind(stored)
            .execute(&d.pool)
            .await
            .unwrap();
        assert_eq!(tick_on(&deps).await, vec![(row.id, DeliveryOutcome::Started)]);
        let told: Vec<Value> = cap
            .arguments()
            .into_iter()
            .filter(|(e, _)| e == "http://ga.test/mcp")
            .map(|(_, a)| a["filtered"].clone())
            .collect();
        assert_eq!(told, vec![json!(want)], "result_filtered {stored}");
    }
}

#[tokio::test]
async fn a_denied_task_result_persists_the_withheld_pair_marks_delivered_and_is_audited() {
    let d = world(1).await;
    let (deps, cap) = guarded(&d, json!({"include_content": true}), deny()).await;
    let row = completed(&d, "scan-1", text("TOP-SECRET scan output"), false).await;
    assert_eq!(
        tick_on(&deps).await,
        vec![(row.id, DeliveryOutcome::Started)]
    );
    // the model saw the fixed text, framed; the secret appears nowhere in history
    let framed = format!(
        "{}\ntool result withheld by ga",
        task_header(&row.id.0.to_string(), "capability", "echo", "completed")
    );
    assert_eq!(
        result_text(&d.llm.requests()[0], &tool_use_id(&row)),
        framed
    );
    let hist: String = sqlx::query_scalar(
        "SELECT string_agg(content::text, ' ') FROM message WHERE conversation_id = $1",
    )
    .bind(d.conv.0)
    .fetch_one(&d.pool)
    .await
    .unwrap();
    assert!(!hist.contains("TOP-SECRET"));
    assert_eq!(
        fresh(&d, row.id).await.delivery,
        DeliveryStatus::Delivered,
        "never dropped silently, never retried forever"
    );
    // the guard's args: source task, turn_kind task_result, the synthetic tool_use id, raw content
    let args: Vec<Value> = cap
        .arguments()
        .into_iter()
        .filter(|(e, _)| e == "http://ga.test/mcp")
        .map(|(_, a)| a)
        .collect();
    assert_eq!(
        args,
        vec![
            json!({"tool": "echo", "source": "task", "is_error": false, "turn_kind": "task_result", "filtered": false, "content": text("TOP-SECRET scan output")})
        ]
    );
    let ctxs = cap.contexts();
    assert_eq!(
        ctxs[0].1.tool_use_id.as_deref(),
        Some(tool_use_id(&row).as_str())
    );
    let g = guard_rows(&d).await;
    assert_eq!(
        (g[0].0.as_str(), g[0].1.as_str(), g[0].2.as_str()),
        ("guard:ga", "deny", "result_denied")
    );
    assert_eq!(
        g[0].3.as_deref(),
        Some(ctxs[0].1.turn_id.as_deref().unwrap()),
        "the audit turn_id is the follow-up turn's"
    );
}

#[tokio::test]
async fn a_guard_outage_closed_withholds_the_task_result_permanently_open_passes_it() {
    for (cfg, withheld) in [(json!({}), true), (json!({"on_error": "open"}), false)] {
        let d = world(1).await;
        let (deps, _cap) = guarded(&d, cfg.clone(), None).await; // no canned answer = transport error
        let row = completed(&d, "scan-2", text("result body"), false).await;
        assert_eq!(
            tick_on(&deps).await,
            vec![(row.id, DeliveryOutcome::Started)]
        );
        let (t, delivered) = (
            result_text(&d.llm.requests()[0], &tool_use_id(&row)),
            fresh(&d, row.id).await.delivery,
        );
        assert_eq!(delivered, DeliveryStatus::Delivered, "{cfg}");
        if withheld {
            assert!(
                t.ends_with("tool result withheld: guard ga unavailable"),
                "{t}"
            );
            assert_eq!(guard_rows(&d).await[0].2, "result_guard_failed");
        } else {
            assert!(t.ends_with("result body"), "{t}");
            assert!(guard_rows(&d).await.is_empty());
        }
    }
}

#[tokio::test]
async fn a_replaced_task_result_is_what_the_pair_holds_and_a_timeout_skips_the_guard() {
    let d = world(2).await;
    let (deps, cap) = guarded(
        &d,
        json!({}),
        Some((
            CallResult {
                content: text("[redacted by ga]"),
                is_error: false, structured_content: None,
            },
            Some(json!({"kubeclaw/verdict": "replace"})),
        )),
    )
    .await;
    let row = completed(&d, "scan-3", text("card 4111"), false).await;
    assert_eq!(
        tick_on(&deps).await,
        vec![(row.id, DeliveryOutcome::Started)]
    );
    let t = result_text(&d.llm.requests()[0], &tool_use_id(&row));
    assert!(
        t.ends_with("[redacted by ga]") && !t.contains("4111"),
        "{t}"
    );
    assert_eq!(guard_rows(&d).await[0].2, "result_replaced");
    // a timed-out task carries core text: no guard call at all
    let res_calls = |c: &FakeCapability| c.calls().iter().filter(|x| x.2 == RES).count();
    let calls_before = res_calls(&cap);
    running_task(&d.pool, d.principal, "c1", "slow").await;
    sqlx::query(
        "UPDATE task SET deadline_at = now() - interval '1 second' WHERE external_id = 'slow'",
    )
    .execute(&d.pool)
    .await
    .unwrap();
    let ids = task::timeout_overdue(&d.pool, 10).await.unwrap();
    assert_eq!(
        tick_on(&deps).await,
        vec![(ids[0], DeliveryOutcome::Started)]
    );
    assert_eq!(
        res_calls(&cap),
        calls_before,
        "core timeout text is never sent to a guard"
    );
    assert_eq!(
        calls_before, 1,
        "positive control: the replaced result above did call the guard"
    );
    let timed = result_text(
        &d.llm.requests()[1],
        &format!("toolu_task_{}", ids[0].0.simple()),
    );
    assert!(timed.ends_with(TASK_TIMEOUT_RESULT_TEXT), "{timed}");
}

fn stale_ctx(d: &D) -> TurnContext {
    TurnContext {
        started_via: None,
        kind: kubeclaw_coordinator::turn::TurnKind::TaskResult,
        native_identity: None,
        native_message_id: None,
        origin: Default::default(),
        conversation: d.conv,
        principal: d.principal,
        channel_instance: "chan-1".into(),
        conversation_ref: "c1".into(),
        turn_id: TurnId(uuid::Uuid::new_v4().to_string()),
    }
}

#[tokio::test]
async fn a_stale_worker_after_a_guard_persists_nothing_but_the_audit_rows_stand() {
    // mirrors a_stale_worker_cannot_inject_a_second_pair: the winner delivers, then a stale injection runs the guard again
    let d = world(1).await;
    let (deps, _cap) = guarded(&d, json!({}), deny()).await;
    let row = completed(&d, "race-g", text("r"), false).await;
    let stale = fresh(&d, row.id).await; // pending, raw content still present
    assert_eq!(
        tick_on(&deps).await,
        vec![(row.id, DeliveryOutcome::Started)]
    );
    let before = guard_rows(&d).await.len();
    let llm2 = Arc::new(FakeLlm::scripted(replies(1)));
    let deps2 = Arc::new(rich_deps(
        d.pool.clone(),
        llm2.clone(),
        deps.capabilities.clone(),
        Arc::new(RecordingSink::default()),
    ));
    tokio::time::timeout(
        HANG,
        run_followup_turn(&deps2, stale_ctx(&d), vec![build_injection(stale).unwrap()]),
    )
    .await
    .expect("no hang")
    .unwrap();
    let pairs: i64 = sqlx::query_scalar("SELECT count(*) FROM message WHERE conversation_id = $1 AND role = 'assistant' AND content::text LIKE '%kubeclaw/task_result%'")
        .bind(d.conv.0).fetch_one(&d.pool).await.unwrap();
    assert_eq!(pairs, 1, "AlreadyHandled persists nothing");
    assert!(
        llm2.requests().is_empty(),
        "the stale turn never reached a model"
    );
    assert_eq!(
        guard_rows(&d).await.len(),
        before + 1,
        "the stale attempt's verdict row stands (it records a verdict, not a delivery)"
    );
}

#[tokio::test]
async fn a_guard_infrastructure_error_before_the_injection_defers_the_row_and_the_redelivery_is_guarded_again(
) {
    let d = world(2).await;
    let (deps, cap) = guarded(&d, json!({}), deny()).await;
    let row = completed(&d, "redeliver", text("body"), false).await;
    // A REAL error (not a Failure): the guard cannot even load the capability manifests. The guard runs before inject_result,
    // so nothing is persisted and the row stays pending.
    sqlx::query("ALTER TABLE capability_manifest RENAME TO capability_manifest_x")
        .execute(&d.pool)
        .await
        .unwrap();
    tick_on(&deps).await;
    assert_eq!(
        fresh(&d, row.id).await.delivery,
        DeliveryStatus::Pending,
        "no injection happened: the result is not lost"
    );
    assert_eq!(
        roles(&d).await.iter().filter(|r| *r == "tool").count(),
        0,
        "and no unguarded pair was persisted"
    );
    // The failure is the guard runner's own: the turn got as far as the guard (it ended with the generic error), the guard
    // capability was never dialled and no verdict was audited. The guard is the first `capability_manifest` read of a
    // follow-up turn, so the rename can only be hit there; a guard skipped (or moved after the injection) leaves the row
    // `Delivered` / a pair persisted, which the assertions above reject.
    assert_eq!(
        d.sink
            .ends()
            .iter()
            .map(|e| e.error.as_deref())
            .collect::<Vec<_>>(),
        vec![Some(TURN_ERROR_MESSAGE)],
        "the turn ended with the fixed generic error"
    );
    assert!(
        cap.arguments()
            .iter()
            .all(|(e, _)| e != "http://ga.test/mcp"),
        "the guard was never called"
    );
    assert!(guard_rows(&d).await.is_empty(), "no verdict was audited");
    sqlx::query("ALTER TABLE capability_manifest_x RENAME TO capability_manifest")
        .execute(&d.pool)
        .await
        .unwrap();
    make_due(&d, row.id).await;
    tick_on(&deps).await;
    assert_eq!(fresh(&d, row.id).await.delivery, DeliveryStatus::Delivered);
    assert!(
        result_text(&d.llm.requests()[0], &tool_use_id(&row))
            .ends_with("tool result withheld by ga"),
        "guarded on the redelivery; never persisted unguarded"
    );
}

#[tokio::test]
async fn a_guard_the_task_owner_may_not_invoke_is_never_called_and_the_result_is_injected_unchanged(
) {
    let d = world(1).await;
    let (deps, cap) = guarded_with(&d, json!({}), deny(), false).await;
    let row = completed(&d, "ungranted", text("plain body"), false).await;
    assert_eq!(
        tick_on(&deps).await,
        vec![(row.id, DeliveryOutcome::Started)]
    );
    let seen = result_text(&d.llm.requests()[0], &tool_use_id(&row));
    assert_eq!(
        seen,
        format!(
            "{}\nplain body",
            task_header(&row.id.0.to_string(), "capability", "echo", "completed")
        ),
        "the result is injected unchanged (the deny verdict never applied)"
    );
    assert_eq!(fresh(&d, row.id).await.delivery, DeliveryStatus::Delivered);
    assert!(
        cap.arguments()
            .iter()
            .all(|(e, _)| e != "http://ga.test/mcp"),
        "an ungranted guard is never dialled"
    );
    assert!(guard_rows(&d).await.is_empty(), "no guard audit row");
}

#[tokio::test]
async fn a_closed_turn_pre_failure_on_a_task_turn_leaves_the_guarded_pair_persisted_and_the_task_delivered(
) {
    // Spec 6.3 ordering: on_tool_result and inject_result run BEFORE on_turn_pre, so a closed on_turn_pre failure ends the
    // follow-up turn with the already-guarded pair in history, the task delivered, and no user row.
    const PRE: &str = "kubeclaw.on_turn_pre";
    let d = world(1).await;
    let (deps, _cap) = guarded(&d, json!({}), deny()).await;
    // gp: a closed on_turn_pre guard with no canned answer = transport error
    seed_capability(&d.pool, "gp", "http://gp.test/mcp", &[PRE]).await;
    sqlx::query("UPDATE capability_manifest SET hook_config = $1 WHERE name = 'gp'")
        .bind(json!({ PRE: {"on_error": "closed"} }))
        .execute(&d.pool)
        .await
        .unwrap();
    grant_both(&d.pool, &d.principal, "chan-1", "capability:gp").await;
    let row = completed(&d, "scan-pre", text("TOP-SECRET pre"), false).await;
    let user_rows_before: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM message WHERE conversation_id = $1 AND role = 'user'",
    )
    .bind(d.conv.0)
    .fetch_one(&d.pool)
    .await
    .unwrap();
    let _ = tick_on(&deps).await;
    assert!(
        d.llm.requests().is_empty(),
        "on_turn_pre failed closed: the model was never called"
    );
    assert_eq!(
        fresh(&d, row.id).await.delivery,
        DeliveryStatus::Delivered,
        "inject_result committed before on_turn_pre"
    );
    let hist: String = sqlx::query_scalar(
        "SELECT string_agg(content::text, ' ' ORDER BY id) FROM message WHERE conversation_id = $1",
    )
    .bind(d.conv.0)
    .fetch_one(&d.pool)
    .await
    .unwrap();
    assert!(
        hist.contains("tool result withheld by ga"),
        "the guarded pair is persisted: {hist}"
    );
    assert!(!hist.contains("TOP-SECRET"));
    // the pair's tool_result is the only new `user` row; no plain user-message row was added
    let plain_user_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM message WHERE conversation_id = $1 AND role = 'user' AND content::text NOT LIKE '%tool_result%'",
    )
    .bind(d.conv.0)
    .fetch_one(&d.pool)
    .await
    .unwrap();
    assert_eq!(plain_user_rows, user_rows_before);
    let g = guard_rows(&d).await;
    assert!(
        g.iter()
            .any(|r| r.0 == "guard:gp" && r.2 == "turn_guard_failed"),
        "{g:?}"
    );
}

// ---- per-tool delivery (docs/specs/2026-10-24-v2-tool-grants-and-task-progress.md G17, 4.6a) ----

/// alice holds ONLY `capability:echo/slow_task` (both user and channel ceiling), not `capability:echo`.
async fn per_tool_only(d: &D, tool: &str) {
    sqlx::query("DELETE FROM role_binding WHERE subject_kind IN ('user', 'channel_instance')")
        .execute(&d.pool)
        .await
        .unwrap();
    grant_both(
        &d.pool,
        &d.principal,
        "chan-1",
        &format!("capability:echo/{tool}"),
    )
    .await;
}

async fn set_origin(d: &D, id: task::TaskId, tool: Option<&str>) {
    sqlx::query("UPDATE task SET origin_tool = $2 WHERE id = $1")
        .bind(id.0)
        .bind(tool)
        .execute(&d.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn per_tool_principal_task_result_is_delivered() {
    let d = world(1).await;
    per_tool_only(&d, "slow_task").await;
    let row = completed(&d, "scan-1", text("done"), false).await;
    set_origin(&d, row.id, Some("slow_task")).await;
    assert_eq!(tick(&d).await, vec![(row.id, DeliveryOutcome::Started)]);
    // The audit row is the per-tool resource.
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE principal = $1 AND resource = 'capability:echo/slow_task' AND verdict = 'allow'",
    )
    .bind(d.principal.0)
    .fetch_one(&d.pool)
    .await
    .unwrap();
    assert_eq!(n, 1);
}

#[tokio::test]
async fn a_revoked_per_tool_grant_refuses_delivery_with_authorization() {
    let d = world(2).await;
    per_tool_only(&d, "slow_task").await;
    // Positive control: the same shape of row delivers while the grant stands.
    let ok = completed(&d, "ok", text("r"), false).await;
    set_origin(&d, ok.id, Some("slow_task")).await;
    assert_eq!(tick(&d).await, vec![(ok.id, DeliveryOutcome::Started)]);
    // Revoke between start and delivery: the principal now holds a DIFFERENT tool only.
    per_tool_only(&d, "other_tool").await;
    let revoked = completed(&d, "revoked", text("r"), false).await;
    set_origin(&d, revoked.id, Some("slow_task")).await;
    assert_eq!(
        tick(&d).await,
        vec![(revoked.id, DeliveryOutcome::Refused("authorization"))]
    );
}

#[tokio::test]
async fn a_row_with_null_origin_tool_falls_back_to_the_capability_resource() {
    // Pre-migration row (NULL origin_tool): a capability-level holder is delivered ...
    let d = world(1).await;
    let legacy = completed(&d, "legacy", text("r"), false).await;
    assert!(legacy.origin_tool.is_none());
    assert_eq!(tick(&d).await, vec![(legacy.id, DeliveryOutcome::Started)]);
    // ... and a per-tool-only holder is refused (fail closed: the tool is unknown).
    let d = world(1).await;
    per_tool_only(&d, "slow_task").await;
    let legacy = completed(&d, "legacy", text("r"), false).await;
    assert_eq!(
        tick(&d).await,
        vec![(legacy.id, DeliveryOutcome::Refused("authorization"))]
    );
}

fn failure_pairs(d: &D) -> Vec<(String, String)> {
    d.sink
        .ends()
        .pop()
        .expect("an End")
        .rich
        .tool_failures
        .into_iter()
        .map(|f| (f.tool, f.code))
        .collect()
}

#[tokio::test]
async fn a_followup_end_reports_a_failed_job_a_timed_out_job_and_a_failed_capability_task_but_not_a_completed_one() {
    let d = world(5).await;
    insert_background_tool(&d.pool, "scan_site", 60, json!({})).await;
    grant_both(&d.pool, &d.principal, "chan-1", "tool:scan_site").await;
    // a Failed capability task
    let bad = completed(&d, "bad", text("boom"), true).await;
    assert_eq!(tick(&d).await, vec![(bad.id, DeliveryOutcome::Started)]);
    assert_eq!(d.sink.ends().len(), 1, "exactly one more End");
    assert_eq!(failure_pairs(&d), vec![("echo".to_string(), "capability_error".to_string())]);
    // a Failed job
    let job = completed_job(&d.pool, d.principal, "c1", "scan_site", text("boom"), true).await;
    assert_eq!(tick(&d).await, vec![(job.id, DeliveryOutcome::Started)]);
    assert_eq!(d.sink.ends().len(), 2, "exactly one more End");
    assert_eq!(failure_pairs(&d), vec![("scan_site".to_string(), "tool_error".to_string())]);
    // a TimedOut job
    let running = create_job_row(&d.pool, d.principal, "chan-1", "c1", "scan_site", None).await;
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1")
        .bind(running.id.0)
        .execute(&d.pool)
        .await
        .unwrap();
    let ids = task::timeout_overdue(&d.pool, 10).await.unwrap();
    assert_eq!(tick(&d).await, vec![(ids[0], DeliveryOutcome::Started)]);
    assert_eq!(d.sink.ends().len(), 3, "exactly one more End");
    assert_eq!(failure_pairs(&d), vec![("scan_site".to_string(), "tool_timed_out".to_string())]);
    // a Completed capability task: none (the three Ends above are the positive control)
    let fine = completed(&d, "fine", text("all good"), false).await;
    assert_eq!(tick(&d).await, vec![(fine.id, DeliveryOutcome::Started)]);
    assert_eq!(d.sink.ends().len(), 4, "exactly one more End");
    assert!(failure_pairs(&d).is_empty());
}

#[tokio::test]
async fn a_followup_failure_entry_is_first_and_counts_toward_the_cap() {
    let calls: Vec<StreamEvent> = (0..35)
        .map(|i| StreamEvent::ToolCall {
            id: format!("n{i}"),
            name: "nope".into(),
            arguments: json!({}),
        })
        .collect();
    let mut tool_round = calls;
    tool_round.push(StreamEvent::End {
        stop_reason: "tool_use".into(),
    });
    let reply = vec![
        StreamEvent::TextDelta("noted".into()),
        StreamEvent::End {
            stop_reason: "end_turn".into(),
        },
    ];
    let d = world_scripted(vec![tool_round, reply]).await;
    let bad = completed(&d, "bad", text("boom"), true).await;
    assert_eq!(tick(&d).await, vec![(bad.id, DeliveryOutcome::Started)]);
    let f = d.sink.ends().pop().unwrap().rich.tool_failures;
    assert_eq!(f.len(), 32);
    assert_eq!((f[0].tool.as_str(), f[0].code.as_str()), ("echo", "capability_error"), "the task's entry comes first");
    assert!(f[1..31].iter().all(|x| x.code == "invalid_call"), "30 real call failures follow");
    assert_eq!(f[31].code, "more_failures", "and the 32nd record is the sentinel");
}

/// Gap 2 placement: a health note must never become the newest prompt input of a task follow-up turn.
#[tokio::test]
async fn a_follow_up_while_a_granted_capability_is_unavailable_keeps_the_tool_result_last_and_notes_in_the_system_prompt() {
    use kubeclaw_coordinator::capability::health::{system_clock, CapabilityHealth, Observation};
    use kubeclaw_coordinator::capability::ErrorClass;
    let mut d = world(1).await;
    let health = CapabilityHealth::in_memory(system_clock());
    let epoch = health.epoch("echo");
    for _ in 0..3 {
        health.record("echo", epoch, Observation::Failure(ErrorClass::Timeout, None));
    }
    assert!(health.is_unreachable("echo"), "control: echo is unreachable");
    let mut deps = rich_deps(
        d.pool.clone(),
        d.llm.clone(),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        d.sink.clone(),
    );
    deps.health = health;
    d.deps = Arc::new(deps);
    let row = completed(&d, "scan-1", text("scan found 3 issues"), false).await;
    assert_eq!(tick(&d).await, vec![(row.id, DeliveryOutcome::Started)]);
    let req = &d.llm.requests()[0];
    assert_eq!(
        req.system.as_deref(),
        Some("capability echo is currently unavailable; its tools are not offered in this turn"),
        "the note rides the system prompt"
    );
    let last = req.messages.last().unwrap();
    assert_eq!(last.content[0]["type"], "tool_result", "the tool_result is still the newest message: {last:?}");
    assert!(
        !serde_json::to_string(&req.messages).unwrap().contains("is currently unavailable"),
        "the note is in no message"
    );
}

#[tokio::test]
async fn a_follow_up_with_several_injections_and_no_group_is_refused_before_anything_persists() {
    let d = world(1).await;
    let a = completed(&d, "m-a", text("one"), false).await;
    let b = completed(&d, "m-b", text("two"), false).await;
    let deps2 = deps_on(&d.pool, d.llm.clone(), d.sink.clone());
    let injections = vec![build_injection(a.clone()).unwrap(), build_injection(b.clone()).unwrap()];
    tokio::time::timeout(HANG, run_followup_turn(&deps2, stale_ctx(&d), injections))
        .await
        .expect("no hang")
        .unwrap();
    // the turn ended with the fixed generic error: no message row, both tasks still pending, no model call
    assert_eq!(roles(&d).await.iter().filter(|r| *r == "tool").count(), 0);
    for r in [&a, &b] {
        assert_eq!(fresh(&d, r.id).await.delivery, DeliveryStatus::Pending);
    }
    assert!(d.llm.requests().is_empty());
    assert_eq!(d.sink.ends().iter().map(|e| e.error.as_deref()).collect::<Vec<_>>(), vec![Some(TURN_ERROR_MESSAGE)]);
    // positive control: ONE injection delivers through the very same entry
    let llm = Arc::new(FakeLlm::scripted(replies(1)));
    let deps3 = deps_on(&d.pool, llm.clone(), Arc::new(RecordingSink::default()));
    run_followup_turn(&deps3, stale_ctx(&d), vec![build_injection(a.clone()).unwrap()]).await.unwrap();
    assert_eq!(fresh(&d, a.id).await.delivery, DeliveryStatus::Delivered);
    assert_eq!(fresh(&d, b.id).await.delivery, DeliveryStatus::Pending);
}

// ---------- mandatory scope: docs/specs/2026-10-30-v2-mandatory-hook-coverage.md 4.11, 8.2 ----------

#[tokio::test]
async fn an_all_on_tool_result_guard_covers_a_task_followup_for_an_owner_without_the_grant() {
    for (cfg, guarded_run) in [(json!({"include_content": true, "scope": "all"}), true), (json!({"include_content": true}), false)] {
        let d = world(1).await;
        let (deps, cap) = guarded_with(&d, cfg.clone(), deny(), false).await; // the owner holds no capability:ga grant
        let row = completed(&d, "scan-1", text("TOP-SECRET scan output"), false).await;
        assert_eq!(tick_on(&deps).await, vec![(row.id, DeliveryOutcome::Started)]);
        let seen_text = result_text(&d.llm.requests()[0], &tool_use_id(&row));
        let ga_calls = cap.arguments().into_iter().filter(|(e, _)| e == "http://ga.test/mcp").count();
        if guarded_run {
            assert!(seen_text.ends_with("tool result withheld by ga"), "{cfg}: {seen_text}");
            assert_eq!(ga_calls, 1);
            assert_eq!(guard_rows(&d).await[0].2, "result_denied");
        } else {
            assert!(seen_text.contains("TOP-SECRET scan output"), "{cfg}: scope absent, no grant, no guard: {seen_text}");
            assert_eq!(ga_calls, 0);
            assert!(guard_rows(&d).await.is_empty());
        }
    }
}

/// Spec 8.2: the channel ceiling does not matter either: the owner holds `capability:ga` herself, but no channel-ceiling row grants it.
#[tokio::test]
async fn an_all_on_tool_result_guard_covers_a_task_followup_when_the_ceiling_lacks_the_grant() {
    let d = world(1).await;
    let (deps, cap) = guarded_with(&d, json!({"include_content": true, "scope": "all"}), deny(), false).await;
    // `grant_role` is the user-level grant only
    common::grant_role(&d.pool, "user", &d.principal.0.to_string(), "invoke", "capability:ga").await;
    let row = completed(&d, "scan-1", text("TOP-SECRET scan output"), false).await;
    assert_eq!(tick_on(&deps).await, vec![(row.id, DeliveryOutcome::Started)]);
    assert!(result_text(&d.llm.requests()[0], &tool_use_id(&row)).ends_with("tool result withheld by ga"));
    assert_eq!(cap.arguments().into_iter().filter(|(e, _)| e == "http://ga.test/mcp").count(), 1, "outside the ceiling, still guarded");
}

/// Spec 8.2: an `all` guard asks the policy engine nothing: it writes no `capability:ga` authz row. Positive control: the same guard
/// under `granted` with the grant writes some (compared, so a listing row the world may also write cannot hide the difference).
#[tokio::test]
async fn an_all_task_result_guard_writes_no_capability_authz_row_and_the_granted_one_does() {
    let mut rows = Vec::new();
    for (cfg, granted) in [(json!({"include_content": true, "scope": "all"}), false), (json!({"include_content": true}), true)] {
        let d = world(1).await;
        let (deps, _cap) = guarded_with(&d, cfg, deny(), granted).await;
        completed(&d, "scan-1", text("TOP-SECRET scan output"), false).await;
        tick_on(&deps).await;
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = 'capability:ga'").fetch_one(&d.pool).await.unwrap();
        rows.push(n);
    }
    assert!(rows[1] > rows[0], "the granted guard added authorization rows ({}) over the all-scope one ({})", rows[1], rows[0]);
}
