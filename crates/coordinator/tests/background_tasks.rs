//! G5b task creation (docs/specs/2026-10-06-v2-background-tasks.md §3.3, §14.2), through the real
//! `run_turn` with a scripted capability.
mod common;

use common::*;
use kubeclaw_coordinator::llm::FakeLlm;
use kubeclaw_coordinator::{run_turn, CallResult, FakeCapability, TurnDeps};
use kubeclaw_store::task::{self, TaskStatus};
use kubeclaw_store::PrincipalId;
use serde_json::json;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    principal: PrincipalId,
    svc: PrincipalId,
}

/// A user granted `capability:echo` (grants ∩ ceiling), a channel, the capability `echo` declaring
/// `uses`, and (when `with_svc`) its service principal.
async fn world(uses: serde_json::Value, with_svc: bool) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, uses, with_svc).await;
    W {
        pool,
        _g: g,
        principal: t.principal,
        svc: t.svc,
    }
}

fn fake(meta: Option<serde_json::Value>, is_error: bool) -> Arc<FakeCapability> {
    let mut results = HashMap::new();
    results.insert(
        "slow_task".to_string(),
        CallResult {
            content: json!([{"type": "text", "text": "scan started"}]),
            is_error, structured_content: None,
        },
    );
    let f = FakeCapability::new(vec![tool("slow_task")], results);
    Arc::new(match meta {
        Some(m) => f.with_meta("slow_task", m),
        None => f,
    })
}

/// One turn in `(chan-1, conv_ref)` as `principal` whose model calls `echo__slow_task`; returns the text
/// of the tool result the model saw.
async fn call(w: &W, f: Arc<FakeCapability>, principal: PrincipalId, conv_ref: &str) -> String {
    call_on(w, f, principal, "chan-1", conv_ref).await
}

async fn call_on(
    w: &W,
    f: Arc<FakeCapability>,
    principal: PrincipalId,
    channel: &str,
    conv_ref: &str,
) -> String {
    call_limited(w, f, principal, channel, conv_ref, None).await
}

/// `call_on` with the per-user running-task limit set (`None` keeps the default).
async fn call_limited(
    w: &W,
    f: Arc<FakeCapability>,
    principal: PrincipalId,
    channel: &str,
    conv_ref: &str,
    limit: Option<u32>,
) -> String {
    // A UNIQUE tool_use id per call: `result_text` returns the first match in the request, and a conversation's
    // history keeps every earlier call's result.
    let id = format!("call-{}", uuid::Uuid::new_v4().simple());
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call(&id, "echo__slow_task", json!({})),
        done(),
    ]));
    let mut deps: TurnDeps = rich_deps(
        w.pool.clone(),
        llm.clone(),
        f,
        Arc::new(RecordingSink::default()),
    );
    if let Some(limit) = limit {
        deps.turn_control = Arc::new(
            kubeclaw_coordinator::turn::control::TurnControl::default()
                .with_max_running_tasks_per_principal(limit),
        );
    }
    let ctx = turn_ctx(&w.pool, principal, channel, conv_ref).await;
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        run_turn(&deps, ctx, Some("go".into()), Vec::new()),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn");
    result_text(&llm.requests()[1], &id)
}

async fn count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM task")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_valid_meta_creates_a_task_bound_to_the_pinned_context_and_the_model_sees_the_handle() {
    let w = world(json!({"tasks": true}), true).await;
    let seen = call(
        &w,
        fake(Some(slow_task_meta("Scan-1", 3600, "full scan")), false),
        w.principal,
        "c1",
    )
    .await;
    let row = task::find_by_external_id(&w.pool, "capability", "echo", "scan-1")
        .await
        .unwrap()
        .expect("a task row");
    assert_eq!(
        seen,
        format!("scan started\ntask {} started: full scan{}", row.id.0, kubeclaw_coordinator::task::JOIN_HINT)
    );
    assert_eq!(row.status, TaskStatus::Running);
    // Bound to the PINNED context: the original principal, never the service principal.
    assert_eq!(row.principal, w.principal);
    assert_ne!(row.principal, w.svc);
    assert_eq!(
        (row.channel_instance.as_str(), row.conversation_ref.as_str()),
        ("chan-1", "c1")
    );
    assert_eq!(row.source, "capability");
    assert!(!row.origin_turn_id.is_empty());
    let audit: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE resource = $1 AND reason = 'task created'",
    )
    .bind(format!("task:{}", row.id.0))
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        audit, 1,
        "spec R9: the creation is audited under the task resource"
    );
}

#[tokio::test]
async fn no_task_without_the_opt_in_the_service_principal_a_success_or_a_valid_meta() {
    let ok = slow_task_meta("a-1", 60, "d");
    // Positive control: the full set creates one.
    let w = world(json!({"tasks": true}), true).await;
    call(&w, fake(Some(ok.clone()), false), w.principal, "c1").await;
    assert_eq!(count(&w.pool).await, 1);

    // uses.tasks not declared (mutation 21): the result is returned unchanged, no row.
    let w = world(json!({"chat": true}), true).await;
    let seen = call(&w, fake(Some(ok.clone()), false), w.principal, "c1").await;
    assert_eq!((count(&w.pool).await, seen.as_str()), (0, "scan started"));
    // No service principal / a disabled one.
    let w = world(json!({"tasks": true}), false).await;
    call(&w, fake(Some(ok.clone()), false), w.principal, "c1").await;
    assert_eq!(count(&w.pool).await, 0);
    let w = world(json!({"tasks": true}), true).await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE username = 'svc:echo'"#)
        .execute(&w.pool)
        .await
        .unwrap();
    call(&w, fake(Some(ok.clone()), false), w.principal, "c1").await;
    assert_eq!(
        count(&w.pool).await,
        0,
        "a disabled service principal could never complete the task"
    );
    // R11: a PENDING originating principal starts no task. One driver for both halves: the same principal, the same
    // `rich_deps`/`turn_ctx`/`run_turn`, only the status (and a fresh TurnId and a re-scripted LLM) differs. `run_turn`
    // refuses the pending principal before the model runs, so the model never sees a tool result and `call` (which reads
    // the tool result back) cannot be used for the refused half.
    let w = world(json!({"tasks": true}), true).await;
    let drive = |conv: &'static str, call_id: &'static str| {
        let w = &w;
        let ok = ok.clone();
        async move {
            let sink = Arc::new(RecordingSink::default());
            let deps: TurnDeps = rich_deps(
                w.pool.clone(),
                Arc::new(FakeLlm::scripted(vec![
                    tool_call(call_id, "echo__slow_task", json!({})),
                    done(),
                ])),
                fake(Some(ok), false),
                sink.clone(),
            );
            let ctx = turn_ctx(&w.pool, w.principal, "chan-1", conv).await;
            tokio::time::timeout(
                std::time::Duration::from_secs(30),
                run_turn(&deps, ctx, Some("go".into()), Vec::new()),
            )
            .await
            .expect("run_turn must not hang")
            .expect("run_turn");
            sink.last_end()
        }
    };
    sqlx::query(r#"UPDATE "user" SET status = 'pending' WHERE id = $1"#)
        .bind(w.principal.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let refused = drive("c-pending", "call-pending").await;
    assert_eq!(
        refused.error.as_deref(),
        Some(kubeclaw_coordinator::quota::ANONYMOUS_DENIED_MESSAGE),
        "the pending principal's turn is refused with the not-permitted text"
    );
    assert_eq!(count(&w.pool).await, 0, "a pending principal must not start a background task");
    // Control: the SAME principal, once active, through the SAME driver, starts a task.
    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE id = $1"#)
        .bind(w.principal.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let started = drive("c-active", "call-active").await;
    assert_eq!(started.error, None);
    assert_eq!(count(&w.pool).await, 1, "control: the active principal's turn creates the task");
    // An error result with a _meta starts nothing (mutation 15).
    let w = world(json!({"tasks": true}), true).await;
    call(&w, fake(Some(ok.clone()), true), w.principal, "c1").await;
    assert_eq!(count(&w.pool).await, 0);
    // No _meta at all.
    call(&w, fake(None, false), w.principal, "c2").await;
    assert_eq!(count(&w.pool).await, 0);
}

#[tokio::test]
async fn a_malformed_meta_is_a_normal_result_and_never_logs_the_description() {
    let log = shared_log_buf();
    let w = world(json!({"tasks": true}), true).await;
    for (i, bad) in [
        slow_task_meta("..", 60, "SECRET-DESC"),
        slow_task_meta("ok", 604_801, "SECRET-DESC"),
        slow_task_meta("ok", 60, "bad\nline SECRET-DESC"),
        json!({"kubeclaw/task": "oops"}),
    ]
    .into_iter()
    .enumerate()
    {
        let seen = call(&w, fake(Some(bad), false), w.principal, &format!("c{i}")).await;
        assert_eq!(
            seen, "scan started",
            "the result is returned exactly as if there were no _meta"
        );
    }
    assert_eq!(count(&w.pool).await, 0);
    let text = String::from_utf8(log.lock().unwrap().clone()).unwrap();
    assert!(
        text.contains("malformed kubeclaw/task"),
        "a warn line names the problem"
    );
    assert!(
        !text.contains("SECRET-DESC"),
        "the description is never logged"
    );
    // Positive control: the corrected object creates a task.
    call(
        &w,
        fake(Some(slow_task_meta("ok", 60, "fine")), false),
        w.principal,
        "c9",
    )
    .await;
    assert_eq!(count(&w.pool).await, 1);
}

#[tokio::test]
async fn a_retried_tools_call_returns_the_current_state_and_never_a_second_row() {
    let w = world(json!({"tasks": true}), true).await;
    sqlx::query("INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) VALUES ($1, NULL, 'task_create', 5, 5, 0.0, now())")
        .bind(w.principal.0).execute(&w.pool).await.unwrap();
    let meta = slow_task_meta("retry-1", 3600, "scan");
    let first = call(&w, fake(Some(meta.clone()), false), w.principal, "c1").await;
    let id = task::find_by_external_id(&w.pool, "capability", "echo", "retry-1")
        .await
        .unwrap()
        .unwrap()
        .id;
    assert!(first.ends_with(&format!("task {} started: scan{}", id.0, kubeclaw_coordinator::task::JOIN_HINT)));
    // Same conversation, same id (case-folded): the CURRENT state, one row.
    let again = call(
        &w,
        fake(Some(slow_task_meta("RETRY-1", 3600, "scan")), false),
        w.principal,
        "c1",
    )
    .await;
    assert_eq!(
        again,
        format!("scan started\ntask {} is running: scan", id.0)
    );
    assert_eq!(count(&w.pool).await, 1);
    // After the capability completed it, a retry says so (never a fresh "running").
    task::complete_task(
        &w.pool,
        "capability",
        "echo",
        "retry-1",
        &json!([{"type":"text","text":"r"}]),
        false,
        task::ResultFiltered::None,
    )
    .await
    .unwrap();
    let late = call(&w, fake(Some(meta.clone()), false), w.principal, "c1").await;
    assert_eq!(
        late,
        format!("scan started\ntask {} is completed: scan", id.0)
    );
    // ANOTHER conversation: an error, the capability's content is dropped, still one row (mutation 7).
    let other = call(&w, fake(Some(meta.clone()), false), w.principal, "c2").await;
    assert_eq!(
        other,
        "task could not be created: external_id already in use"
    );
    assert_eq!(count(&w.pool).await, 1);
    // Only the FIRST creation paid: a retry and an in-use refusal consume no task_create quota (mutation 7b).
    let left: f64 = sqlx::query_scalar(
        "SELECT tokens::float8 FROM quota_bucket WHERE principal = $1 AND kind = 'task_create'",
    )
    .bind(w.principal.0)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert!(
        (left - 4.0).abs() < 1e-9,
        "one creation charged, retries free: {left}"
    );
    // The same id under ANOTHER capability is a normal creation (positive control).
    seed_capability_with_uses(
        &w.pool,
        "echo2",
        "http://echo2.test/mcp",
        json!({"tasks": true}),
    )
    .await;
    seed_service_principal(&w.pool, "echo2").await;
    grant_both(&w.pool, &w.principal, "chan-1", "capability:echo2").await;
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "echo2__slow_task", json!({})),
        done(),
    ]));
    let mut results = HashMap::new();
    results.insert(
        "slow_task".into(),
        CallResult {
            content: json!([{"type":"text","text":"x"}]),
            is_error: false, structured_content: None,
        },
    );
    let f2 = Arc::new(
        FakeCapability::new(vec![tool("slow_task")], results).with_meta("slow_task", meta),
    );
    let deps = rich_deps(w.pool.clone(), llm, f2, Arc::new(RecordingSink::default()));
    let ctx = turn_ctx(&w.pool, w.principal, "chan-1", "c3").await;
    run_turn(&deps, ctx, Some("go".into()), Vec::new())
        .await
        .unwrap();
    assert_eq!(count(&w.pool).await, 2);
}

#[tokio::test]
async fn a_duplicate_id_from_another_principal_or_channel_instance_is_in_use_and_leaks_nothing() {
    let w = world(json!({"tasks": true}), true).await;
    let meta = slow_task_meta("shared-1", 3600, "alice's scan");
    let first = call(&w, fake(Some(meta.clone()), false), w.principal, "c1").await;
    assert!(first.contains("started: alice's scan"));
    // ANOTHER PRINCIPAL, same channel and conversation_ref (clause: principal).
    let bob = insert_user(&w.pool, "bob").await;
    grant_both(&w.pool, &bob, "chan-1", "capability:echo").await;
    let seen = call(&w, fake(Some(meta.clone()), false), bob, "c1").await;
    assert_eq!(
        seen,
        kubeclaw_coordinator::task::TASK_ID_IN_USE_TEXT,
        "bob must not see alice's task state"
    );
    // SAME principal and conversation_ref on ANOTHER CHANNEL INSTANCE (clause: channel_instance).
    insert_channel(&w.pool, "chan-2").await;
    grant_both(&w.pool, &w.principal, "chan-2", "capability:echo").await;
    let seen = call_on(
        &w,
        fake(Some(meta.clone()), false),
        w.principal,
        "chan-2",
        "c1",
    )
    .await;
    assert_eq!(seen, kubeclaw_coordinator::task::TASK_ID_IN_USE_TEXT);
    assert_eq!(count(&w.pool).await, 1, "exactly one row throughout");
    // Positive control: the owner's retry still gets the current state.
    let again = call(&w, fake(Some(meta), false), w.principal, "c1").await;
    assert!(again.contains("is running: alice's scan"), "{again}");
}

#[tokio::test]
async fn task_create_quota_is_charged_to_the_original_principal_and_exhaustion_burns_the_id() {
    let w = world(json!({"tasks": true}), true).await;
    // Buckets: the original principal has ONE token; the service principal has its own (must not move).
    for (p, tokens) in [(w.principal, 1.0), (w.svc, 5.0)] {
        sqlx::query("INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) VALUES ($1, NULL, 'task_create', $2::float8::numeric, $2::float8::numeric, 0.0, now())")
            .bind(p.0).bind(tokens).execute(&w.pool).await.unwrap();
    }
    let tokens = |p: PrincipalId| {
        let pool = w.pool.clone();
        async move {
            sqlx::query_scalar::<_, f64>("SELECT tokens::float8 FROM quota_bucket WHERE principal = $1 AND kind = 'task_create'")
                .bind(p.0).fetch_one(&pool).await.unwrap()
        }
    };
    call(
        &w,
        fake(Some(slow_task_meta("q-1", 60, "first")), false),
        w.principal,
        "c1",
    )
    .await;
    assert!(
        (tokens(w.principal).await - 0.0).abs() < 1e-9,
        "the ORIGINAL principal paid (mutation 8)"
    );
    assert!(
        (tokens(w.svc).await - 5.0).abs() < 1e-9,
        "the service principal was never charged"
    );
    // Exhausted: the model sees the quota refusal; the row exists, born cancelled, so the id is burned (mutation 28).
    let seen = call(
        &w,
        fake(Some(slow_task_meta("q-2", 60, "second")), false),
        w.principal,
        "c1",
    )
    .await;
    assert_eq!(seen, kubeclaw_coordinator::task::TASK_QUOTA_TEXT);
    let burned = task::find_by_external_id(&w.pool, "capability", "echo", "q-2")
        .await
        .unwrap()
        .expect("the refused id is burned");
    assert_eq!(
        (burned.status, burned.cancelled_by.as_deref()),
        (TaskStatus::Cancelled, Some("system:quota"))
    );
    assert!(
        matches!(
            task::complete_task(&w.pool, "capability", "echo", "q-2", &json!([]), false, task::ResultFiltered::None)
                .await
                .unwrap(),
            task::CompleteOutcome::NotRunning
        ),
        "a later completion is a final 409"
    );
}

#[tokio::test]
async fn the_configured_limit_is_enforced_for_capability_tasks() {
    let w = world(json!({"tasks": true}), true).await;
    let bob = insert_user(&w.pool, "bob").await;
    grant_both(&w.pool, &bob, "chan-1", "capability:echo").await;
    for i in 0..3 {
        let seen = call_limited(&w, fake(Some(slow_task_meta(&format!("t-{i}"), 3600, "d")), false), w.principal, "chan-1", "c1", Some(3)).await;
        assert!(seen.contains("started"), "{seen}");
    }
    let seen = call_limited(&w, fake(Some(slow_task_meta("t-3", 3600, "d")), false), w.principal, "chan-1", "c1", Some(3)).await;
    assert_eq!(seen, kubeclaw_coordinator::task::task_limit_text(3));
    assert!(seen.ends_with("(limit 3)"), "{seen}");
    // Another user is unaffected.
    let seen = call_limited(&w, fake(Some(slow_task_meta("b-0", 3600, "d")), false), bob, "chan-1", "cb", Some(3)).await;
    assert!(seen.contains("started"), "{seen}");
}

#[tokio::test]
async fn a_limit_above_twenty_admits_more_than_twenty_running_tasks() {
    let w = world(json!({"tasks": true}), true).await;
    for i in 0..25 {
        let seen = call_limited(&w, fake(Some(slow_task_meta(&format!("t-{i}"), 3600, "d")), false), w.principal, "chan-1", "c1", Some(25)).await;
        assert!(seen.contains("started"), "{i}: {seen}");
    }
    assert_eq!(count(&w.pool).await, 25);
    let seen = call_limited(&w, fake(Some(slow_task_meta("t-25", 3600, "d")), false), w.principal, "chan-1", "c1", Some(25)).await;
    assert_eq!(seen, kubeclaw_coordinator::task::task_limit_text(25));
}

#[tokio::test]
async fn the_twenty_first_running_task_is_refused_and_an_anonymous_principal_cannot_start_one() {
    let w = world(json!({"tasks": true}), true).await;
    for i in 0..20 {
        call(
            &w,
            fake(Some(slow_task_meta(&format!("t-{i}"), 3600, "d")), false),
            w.principal,
            "c1",
        )
        .await;
    }
    assert_eq!(count(&w.pool).await, 20, "the 20th is accepted");
    let seen = call(
        &w,
        fake(Some(slow_task_meta("t-20", 3600, "d")), false),
        w.principal,
        "c1",
    )
    .await;
    assert_eq!(seen, kubeclaw_coordinator::task::task_limit_text(20));
    assert_eq!(
        task::find_by_external_id(&w.pool, "capability", "echo", "t-20")
            .await
            .unwrap()
            .unwrap()
            .status,
        TaskStatus::Cancelled
    );
    // Anonymous: the anonymous principal has llm_turn and tool_invocation buckets (so its turn runs), but NO task_create
    // bucket: the quota fails closed and the task is refused.
    let anon = PrincipalId(kubeclaw_store::ANONYMOUS_PRINCIPAL);
    grant_both(&w.pool, &anon, "chan-1", "capability:echo").await;
    for kind in ["llm_turn", "tool_invocation"] {
        sqlx::query("INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) VALUES ($1, NULL, $2, 100, 100, 0.0, now())")
            .bind(anon.0).bind(kind).execute(&w.pool).await.unwrap();
    }
    let seen = call(
        &w,
        fake(Some(slow_task_meta("anon-1", 60, "d")), false),
        anon,
        "c2",
    )
    .await;
    assert_eq!(seen, kubeclaw_coordinator::task::TASK_ANONYMOUS_TEXT);
    let burned = task::find_by_external_id(&w.pool, "capability", "echo", "anon-1")
        .await
        .unwrap()
        .expect("the refused id is burned");
    assert_eq!(
        (burned.status, burned.principal),
        (TaskStatus::Cancelled, anon)
    );
}

#[tokio::test]
async fn a_hook_result_with_a_meta_never_creates_a_task() {
    // The hook path keeps `call_tool` (which drops _meta). Positive control: the SAME meta on a tool call creates one.
    let w = world(json!({"tasks": true}), true).await;
    sqlx::query(
        "UPDATE capability_manifest SET hooks = '{kubeclaw/on_turn_pre}' WHERE name = 'echo'",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    let mut results = HashMap::new();
    results.insert(
        "kubeclaw/on_turn_pre".to_string(),
        CallResult {
            content: json!([{"type":"text","text":"ctx"}]),
            is_error: false, structured_content: None,
        },
    );
    results.insert(
        "slow_task".to_string(),
        CallResult {
            content: json!([{"type":"text","text":"scan started"}]),
            is_error: false, structured_content: None,
        },
    );
    let meta = slow_task_meta("hook-1", 60, "d");
    let f = Arc::new(
        FakeCapability::new(
            vec![tool("slow_task"), tool("kubeclaw/on_turn_pre")],
            results,
        )
        .with_meta("kubeclaw/on_turn_pre", meta.clone())
        .with_meta("slow_task", slow_task_meta("tool-1", 60, "d")),
    );
    let llm = Arc::new(FakeLlm::scripted(vec![done()]));
    let deps = rich_deps(
        w.pool.clone(),
        llm,
        f.clone(),
        Arc::new(RecordingSink::default()),
    );
    let ctx = turn_ctx(&w.pool, w.principal, "chan-1", "c1").await;
    run_turn(&deps, ctx, Some("hi".into()), Vec::new())
        .await
        .unwrap();
    assert!(
        f.calls()
            .iter()
            .any(|(_, _, t)| t == "kubeclaw/on_turn_pre"),
        "the hook really ran"
    );
    assert_eq!(
        count(&w.pool).await,
        0,
        "a hook's _meta created nothing (mutation 26)"
    );
    call(&w, f.clone(), w.principal, "c2").await;
    assert_eq!(
        count(&w.pool).await,
        1,
        "positive control: a tool call with a _meta creates the task"
    );
}

/// A model whose first call asks for the tool and whose SECOND call announces itself and never answers: the turn
/// is parked mid-flight, after its tool call created the task.
struct ParksAfterTool {
    started: tokio::sync::mpsc::UnboundedSender<()>,
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl kubeclaw_coordinator::LlmProvider for ParksAfterTool {
    async fn complete(
        &self,
        _req: kubeclaw_coordinator::llm::CompletionRequest,
    ) -> anyhow::Result<kubeclaw_coordinator::llm::CompletionStream> {
        if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            let events = tool_call("park-1", "echo__slow_task", json!({}));
            return Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))));
        }
        let _ = self.started.send(());
        std::future::pending::<()>().await;
        unreachable!("the parked LLM call never answers")
    }
}

/// D10: cancelling the turn that started a task does NOT cancel the task.
#[tokio::test]
async fn cancelling_the_creating_turn_does_not_cancel_its_task() {
    use kubeclaw_coordinator::turn::control::{Admission, Canceller, Owner, SlotKey};
    let w = world(json!({"tasks": true}), true).await;
    let (tx, mut started) = tokio::sync::mpsc::unbounded_channel();
    let llm = Arc::new(ParksAfterTool {
        started: tx,
        calls: Default::default(),
    });
    let sink = Arc::new(RecordingSink::default());
    let deps = Arc::new(rich_deps(
        w.pool.clone(),
        llm,
        fake(Some(slow_task_meta("surv-1", 3600, "d")), false),
        sink.clone(),
    ));
    let ctx = turn_ctx(&w.pool, w.principal, "chan-1", "c1").await;
    let conv = ctx.conversation;
    // A turn is only cancellable while it holds a slot (the channel pipeline gives it one; a bare run_turn has none).
    let key = SlotKey::new("chan-1", "c1");
    let owner = Owner::new(w.principal, "");
    let _slot = deps
        .turn_control
        .try_start(
            key.clone(),
            Admission {
                turn_id: ctx.turn_id.0.clone(),
                owner: owner.clone(),
                idempotency_key: None,
            },
        )
        .expect("the conversation starts idle");
    let runner = tokio::spawn({
        let deps = deps.clone();
        async move { run_turn(&deps, ctx, Some("go".into()), Vec::new()).await }
    });
    tokio::time::timeout(Duration::from_secs(30), started.recv())
        .await
        .expect("the turn reached its second LLM call")
        .unwrap();
    // The tool call of THIS turn already created the task.
    let row = task::find_by_external_id(&w.pool, "capability", "echo", "surv-1")
        .await
        .unwrap()
        .expect("created mid-turn");
    assert_eq!(row.status, TaskStatus::Running);
    // Cancel the creating turn.
    let report =
        deps.turn_control
            .cancel_for_owner(&key, &owner, Canceller::Principal(w.principal));
    assert!(report.running, "the creating turn was cancelled");
    tokio::time::timeout(Duration::from_secs(30), runner)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        sink.last_end().code.as_deref(),
        Some(kubeclaw_coordinator::turn::TURN_CANCELLED_CODE),
        "positive control: the turn really ended cancelled"
    );
    // The turn is dead; the task is not.
    let after = task::find_by_external_id(&w.pool, "capability", "echo", "surv-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (after.status, after.conversation_id),
        (TaskStatus::Running, Some(conv.0))
    );
}

/// Drive one turn whose model calls `echo__<raw>`; the capability's tool is named `raw`.
async fn call_named(w: &W, raw: &str, ext: &str, conv_ref: &str) {
    let mut results = HashMap::new();
    results.insert(
        raw.to_string(),
        CallResult {
            content: json!([{"type": "text", "text": "scan started"}]),
            is_error: false, structured_content: None,
        },
    );
    let f = Arc::new(
        FakeCapability::new(vec![tool(raw)], results)
            .with_meta(raw, slow_task_meta(ext, 3600, "full scan")),
    );
    let id = format!("call-{}", uuid::Uuid::new_v4().simple());
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call(&id, &format!("echo__{raw}"), json!({})),
        done(),
    ]));
    let deps: TurnDeps = rich_deps(w.pool.clone(), llm, f, Arc::new(RecordingSink::default()));
    let ctx = turn_ctx(&w.pool, w.principal, "chan-1", conv_ref).await;
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        run_turn(&deps, ctx, Some("go".into()), Vec::new()),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn");
}

#[tokio::test]
async fn the_task_row_records_the_raw_originating_tool_and_null_for_an_unsafe_name() {
    let w = world(json!({"tasks": true}), true).await;
    call_named(&w, "slow_task", "safe-1", "c1").await;
    let row = task::find_by_external_id(&w.pool, "capability", "echo", "safe-1")
        .await
        .unwrap()
        .expect("a task row");
    assert_eq!(
        row.origin_tool.as_deref(),
        Some("slow_task"),
        "raw name, not echo__slow_task"
    );
    // An unsafe raw name (upper case) is stored as NULL.
    call_named(&w, "Slow_Task", "unsafe-1", "c2").await;
    let row = task::find_by_external_id(&w.pool, "capability", "echo", "unsafe-1")
        .await
        .unwrap()
        .expect("a task row for the unsafe-named tool");
    assert_eq!(row.origin_tool, None);
}

fn meta_with_budget(ext: &str, budget: serde_json::Value) -> serde_json::Value {
    let mut m = slow_task_meta(ext, 3600, "budgeted");
    m["kubeclaw/task"]["budget"] = budget;
    m
}

async fn stored_budget(pool: &PgPool, ext: &str) -> (Option<i64>, Option<i64>) {
    let row = task::find_by_external_id(pool, "capability", "echo", ext)
        .await
        .unwrap()
        .expect("a task row");
    (row.budget_tokens, row.budget_cost_microusd)
}

#[tokio::test]
async fn a_task_created_with_both_members_stores_the_minimum() {
    let w = world(
        json!({"tasks": true, "task_budget": {"tokens": 1000, "cost_microusd": 500}}),
        true,
    )
    .await;
    call(&w, fake(Some(meta_with_budget("narrow", json!({"tokens": 400, "cost_microusd": 900}))), false), w.principal, "c1").await;
    assert_eq!(stored_budget(&w.pool, "narrow").await, (Some(400), Some(500)));
    // A body above the manifest never widens it; a body member alone fills only that member.
    call(&w, fake(Some(meta_with_budget("wide", json!({"tokens": 5000}))), false), w.principal, "c2").await;
    assert_eq!(stored_budget(&w.pool, "wide").await, (Some(1000), Some(500)));
    // The manifest alone applies when the body names no budget.
    call(&w, fake(Some(slow_task_meta("plain", 3600, "d")), false), w.principal, "c3").await;
    assert_eq!(stored_budget(&w.pool, "plain").await, (Some(1000), Some(500)));
}

#[tokio::test]
async fn a_task_with_no_budget_members_stores_null() {
    let w = world(json!({"tasks": true}), true).await;
    call(&w, fake(Some(slow_task_meta("none", 3600, "d")), false), w.principal, "c1").await;
    assert_eq!(stored_budget(&w.pool, "none").await, (None, None));
    // A body budget alone (no manifest ceiling) is the capability's own narrowing.
    call(&w, fake(Some(meta_with_budget("body", json!({"cost_microusd": 7}))), false), w.principal, "c2").await;
    assert_eq!(stored_budget(&w.pool, "body").await, (None, Some(7)));
    // A malformed budget creates no task and leaves the result unchanged.
    let before = count(&w.pool).await;
    let seen = call(&w, fake(Some(meta_with_budget("bad", json!({"tokens": 0}))), false), w.principal, "c3").await;
    assert_eq!(count(&w.pool).await, before);
    assert_eq!(seen, "scan started");
}

#[tokio::test]
async fn a_manifest_edit_does_not_change_a_running_task() {
    let w = world(json!({"tasks": true, "task_budget": {"tokens": 1000}}), true).await;
    call(&w, fake(Some(slow_task_meta("first", 3600, "d")), false), w.principal, "c1").await;
    assert_eq!(stored_budget(&w.pool, "first").await, (Some(1000), None));
    sqlx::query("UPDATE capability_manifest SET uses = $1 WHERE name = 'echo'")
        .bind(json!({"llm": false, "capabilities": [], "tasks": true, "task_budget": {"tokens": 10}}))
        .execute(&w.pool)
        .await
        .unwrap();
    call(&w, fake(Some(slow_task_meta("second", 3600, "d")), false), w.principal, "c2").await;
    assert_eq!(stored_budget(&w.pool, "first").await, (Some(1000), None), "the running task keeps its ceiling");
    assert_eq!(stored_budget(&w.pool, "second").await, (Some(10), None));
}
