//! Task join (docs/specs/2026-10-30-v2-task-join.md): the `kubeclaw/join_tasks` builtin, readiness, the group pass of delivery, the
//! group follow-up turn, erasure and the 5a / g2 / g3 interactions. Real Postgres, scripted LLM, `RecordingSink`; nothing sleeps.
mod common;

use common::*;
use kubeclaw_coordinator::llm::FakeLlm;
use kubeclaw_coordinator::llm::StreamEvent;
use kubeclaw_coordinator::task::delivery::build_group_injection;
use kubeclaw_coordinator::task::delivery::DeliveryOutcome;
use kubeclaw_coordinator::task::{
    group_header, task_header, task_tick_groups_and_wait, TASK_UNDELIVERABLE_CODE, TASK_UNDELIVERABLE_MESSAGE,
};
use kubeclaw_coordinator::turn::control::{Admission, Owner, SlotKey};
use kubeclaw_store::ANONYMOUS_PRINCIPAL;
use kubeclaw_coordinator::turn::{run_group_followup_turn, GroupInjection, TurnDeps, TURN_ERROR_MESSAGE};
use kubeclaw_coordinator::TurnId;
use kubeclaw_store::task::{DeliveryStatus, TaskRow};
use kubeclaw_store::task_group::{self, JoinOutcome};
use std::time::Duration;
use kubeclaw_coordinator::task::tools::{JoinTasksBuiltin, JOIN_TASKS_TOOL};
use kubeclaw_coordinator::turn::tools::{authorize_tool, BuiltinTool, CallMeta};
use kubeclaw_coordinator::{run_turn, FakeCapability, TurnContext};
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::conversation::ConversationId;
use kubeclaw_store::task::{self, TaskId};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;

struct T {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    alice: PrincipalId,
    bob: PrincipalId,
    conv: ConversationId,
}

async fn world() -> T {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let tw = task_world(&pool, json!({"tasks": true}), true).await;
    let bob = insert_user(&pool, "bob").await;
    T { pool, _g: g, alice: tw.principal, bob, conv: tw.conv }
}

fn ctx_for(who: PrincipalId, conv_ref: &str, conv: ConversationId) -> TurnContext {
    TurnContext {
        kind: kubeclaw_coordinator::turn::TurnKind::Inbound,
        native_identity: None,
        origin: Default::default(),
        conversation: conv,
        principal: who,
        channel_instance: "chan-1".into(),
        conversation_ref: conv_ref.into(),
        turn_id: kubeclaw_coordinator::TurnId(uuid::Uuid::new_v4().to_string()),
    }
}

const META: CallMeta = CallMeta { group_size: 1 };

fn id_strings(rows: &[task::TaskRow]) -> Vec<String> {
    rows.iter().map(|r| r.id.0.to_string()).collect()
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn join_tasks_groups_the_callers_running_tasks_and_answers_the_exact_text() {
    let t = world().await;
    let a = running_task(&t.pool, t.alice, "c1", "a").await;
    let b = running_task(&t.pool, t.alice, "c1", "b").await;
    let join = JoinTasksBuiltin::new(t.pool.clone());
    let out = join
        .call(&ctx_for(t.alice, "c1", t.conv), json!({"task_ids": [b.id.0.to_string(), a.id.0.to_string()], "wait_seconds": 120}), META)
        .await
        .unwrap();
    assert!(out["content"].is_array() && out.get("isError").is_none(), "MCP-shaped passthrough: {out}");
    let g: uuid::Uuid = sqlx::query_scalar("SELECT id FROM task_group").fetch_one(&t.pool).await.unwrap();
    assert_eq!(
        out["content"][0]["text"],
        format!(
            "tasks {}, {} joined as {g}; their results will arrive together in one follow-up when all finish or after 120 seconds; any still running then will arrive separately later",
            b.id.0, a.id.0
        )
    );
    let (size, status): (i16, String) = sqlx::query_as("SELECT size, status FROM task_group WHERE id = $1").bind(g).fetch_one(&t.pool).await.unwrap();
    assert_eq!((size, status.as_str()), (2, "open"));
    assert_eq!(count(&t.pool, &format!("SELECT count(*) FROM task WHERE group_id = '{g}'")).await, 2);
    // the default wait is 3600 s and is what the text says
    let (c, d) = (running_task(&t.pool, t.alice, "c1", "c").await, running_task(&t.pool, t.alice, "c1", "d").await);
    let out = join.call(&ctx_for(t.alice, "c1", t.conv), json!({"task_ids": id_strings(&[c, d])}), META).await.unwrap();
    assert!(out["content"][0]["text"].as_str().unwrap().contains("after 3600 seconds;"));
    // no audit row for the join itself (spec 4.11) and no quota is consumed by the builtin (the turn loop charges the ordinary
    // tool_invocation bucket; a bucket kind is CHECK-constrained to llm_turn / tool_invocation, so there is no join-specific one)
    let (e, f) = (running_task(&t.pool, t.alice, "c1", "e").await, running_task(&t.pool, t.alice, "c1", "f").await);
    let audit = "SELECT count(*) FROM authz_audit";
    let buckets = "SELECT count(*) FROM quota_bucket";
    let (audit_before, buckets_before) = (count(&t.pool, audit).await, count(&t.pool, buckets).await);
    join.call(&ctx_for(t.alice, "c1", t.conv), json!({"task_ids": id_strings(&[e, f])}), META).await.unwrap();
    assert_eq!(count(&t.pool, audit).await, audit_before, "the join writes no audit row of any resource");
    assert_eq!(count(&t.pool, buckets).await, buckets_before, "the join touches no quota bucket");
    // positive control: cancelling a task does write a `task:` audit row through the same table, so the counter can move
    let audit_task_rows = count(&t.pool, "SELECT count(*) FROM authz_audit WHERE resource LIKE 'task:%'").await;
    let g = running_task(&t.pool, t.alice, "c1", "g").await;
    kubeclaw_coordinator::task::tools::CancelTaskBuiltin::new(t.pool.clone())
        .call(&ctx_for(t.alice, "c1", t.conv), json!({"task_id": g.id.0.to_string()}), META)
        .await
        .unwrap();
    assert_eq!(count(&t.pool, "SELECT count(*) FROM authz_audit WHERE resource LIKE 'task:%'").await, audit_task_rows + 1);
}

#[tokio::test]
async fn every_membership_refusal_is_an_error_text_naming_the_id_and_writes_nothing() {
    let t = world().await;
    let join = JoinTasksBuiltin::new(t.pool.clone());
    let ctx = ctx_for(t.alice, "c1", t.conv);
    let mine = running_task(&t.pool, t.alice, "c1", "mine").await;
    let bobs = running_task(&t.pool, t.bob, "c1", "bobs").await;
    let ghost = uuid::Uuid::new_v4();
    let call = |ids: Vec<String>| {
        let (join, ctx) = (&join, &ctx);
        async move { join.call(ctx, json!({"task_ids": ids}), META).await.unwrap_err().to_string() }
    };
    // another principal's task and a missing id are the SAME text (no existence oracle)
    assert_eq!(call(vec![mine.id.0.to_string(), bobs.id.0.to_string()]).await, format!("task {}: no such task in this conversation", bobs.id.0));
    assert_eq!(call(vec![mine.id.0.to_string(), ghost.to_string()]).await, format!("task {ghost}: no such task in this conversation"));
    // delivered
    let done = completed_task(&t.pool, t.alice, "c1", "done", json!([{"type": "text", "text": "r"}]), false).await;
    assert!(matches!(
        task::inject_result(&t.pool, done.id, t.conv, &json!([]), &json!([]), None).await.unwrap(),
        task::InjectOutcome::Injected { .. }
    ));
    assert_eq!(
        call(vec![mine.id.0.to_string(), done.id.0.to_string()]).await,
        format!("task {} was already delivered; call kubeclaw/join_tasks in the turn that started the tasks", done.id.0)
    );
    assert_eq!(count(&t.pool, "SELECT count(*) FROM task_group").await, 0, "all or nothing: nothing was written");
    assert_eq!(count(&t.pool, "SELECT count(*) FROM task WHERE group_id IS NOT NULL").await, 0);
    // positive control: the valid pair joins, and a THIRD join of one of them is "already in a task group"
    let other = running_task(&t.pool, t.alice, "c1", "other").await;
    join.call(&ctx, json!({"task_ids": id_strings(&[mine.clone(), other.clone()])}), META).await.unwrap();
    let third = running_task(&t.pool, t.alice, "c1", "third").await;
    assert_eq!(call(vec![third.id.0.to_string(), other.id.0.to_string()]).await, format!("task {} is already in a task group", other.id.0));
}

#[tokio::test]
async fn a_repeated_identical_join_is_refused_as_already_grouped_and_changes_nothing() {
    let t = world().await;
    let join = JoinTasksBuiltin::new(t.pool.clone());
    let ctx = ctx_for(t.alice, "c1", t.conv);
    let (a, b) = (running_task(&t.pool, t.alice, "c1", "a").await, running_task(&t.pool, t.alice, "c1", "b").await);
    let args = json!({"task_ids": id_strings(&[a.clone(), b.clone()]), "wait_seconds": 300});
    join.call(&ctx, args.clone(), META).await.unwrap();
    let before: (uuid::Uuid, chrono::DateTime<chrono::Utc>) =
        sqlx::query_as("SELECT id, wait_until FROM task_group").fetch_one(&t.pool).await.unwrap();
    // a retried tool call (the model never saw the first answer) is refused, not silently re-run
    let err = join.call(&ctx, args, META).await.unwrap_err().to_string();
    assert_eq!(err, format!("task {} is already in a task group", a.id.0));
    let after: (uuid::Uuid, chrono::DateTime<chrono::Utc>) =
        sqlx::query_as("SELECT id, wait_until FROM task_group").fetch_one(&t.pool).await.unwrap();
    assert_eq!(before, after, "the group is untouched");
    assert_eq!(count(&t.pool, "SELECT count(*) FROM task_group").await, 1);
}

#[tokio::test]
async fn join_tasks_through_a_real_turn_returns_the_text_and_a_refusal_is_an_error_result() {
    let t = world().await;
    grant_both(&t.pool, &t.alice, "chan-1", "tool:kubeclaw/join_tasks").await;
    let (a, b) = (running_task(&t.pool, t.alice, "c1", "a").await, running_task(&t.pool, t.alice, "c1", "b").await);
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("k1", JOIN_TASKS_TOOL, json!({"task_ids": id_strings(&[a.clone(), b.clone()])})),
        tool_call("k2", JOIN_TASKS_TOOL, json!({"task_ids": id_strings(&[a.clone(), b.clone()])})),
        done(),
    ]));
    let mut deps = rich_deps(
        t.pool.clone(),
        llm.clone(),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        Arc::new(RecordingSink::default()),
    );
    deps.builtins = vec![Arc::new(JoinTasksBuiltin::new(t.pool.clone()))];
    run_turn(&deps, ctx_for(t.alice, "c1", t.conv), Some("join them".into()), Vec::new()).await.unwrap();
    let reqs = llm.requests();
    let first = result_block(&reqs[1], "k1");
    assert_eq!(first["is_error"], false);
    assert!(first["content"].as_str().unwrap().starts_with(&format!("tasks {}, {} joined as ", a.id.0, b.id.0)), "{first}");
    let second = result_block(&reqs[2], "k2");
    assert_eq!(second["is_error"], true, "a refusal is an isError tool result");
    assert_eq!(second["content"], format!("task {} is already in a task group", a.id.0));
    assert_eq!(count(&t.pool, "SELECT count(*) FROM task_group").await, 1);
}

#[tokio::test]
async fn join_tool_is_guarded_but_not_rewritable() {
    // spec section 7: `kubeclaw/join_tasks` is a builtin, so the `kubeclaw.on_tool_call` guard sees it (a deny refuses the join) and
    // cannot rewrite it (a rewrite is a guard failure: the default closed policy refuses, and the REWRITTEN ids are never joined).
    // Generic precedent: tool_call_guard_turn.rs `builtins_can_be_denied_but_not_rewritten`; this names the new builtin.
    for (meta, want) in [
        (json!({"kubeclaw/verdict": "deny"}), "tool call refused by ga"),
        (
            json!({"kubeclaw/verdict": "rewrite"}),
            "tool call refused: guard ga unavailable",
        ),
    ] {
        let t = world().await;
        grant_both(&t.pool, &t.alice, "chan-1", "tool:kubeclaw/join_tasks").await;
        seed_capability(&t.pool, "ga", "http://ga.test/mcp", &["kubeclaw.on_tool_call"]).await;
        grant_both(&t.pool, &t.alice, "chan-1", "capability:ga").await;
        let (a, b) = (running_task(&t.pool, t.alice, "c1", "a").await, running_task(&t.pool, t.alice, "c1", "b").await);
        let (c, d) = (running_task(&t.pool, t.alice, "c1", "c").await, running_task(&t.pool, t.alice, "c1", "d").await);
        // the rewrite verdict would turn the model's pair [a, b] into [c, d] if it were applied
        let meta = {
            let mut m = meta;
            if m["kubeclaw/verdict"] == "rewrite" {  // args are filled in here: they need task ids that exist
                m["kubeclaw/arguments"] = json!({"task_ids": id_strings(&[c.clone(), d.clone()])});
            }
            m
        };
        let cap = FakeCapability::new(vec![], HashMap::new()).with_endpoint_answer(
            "http://ga.test/mcp",
            "kubeclaw.on_tool_call",
            kubeclaw_coordinator::CallResult { content: json!([]), is_error: false },
            Some(meta.clone()),
        );
        let llm = Arc::new(FakeLlm::scripted(vec![tool_call("k1", JOIN_TASKS_TOOL, json!({"task_ids": id_strings(&[a.clone(), b.clone()])})), done()]));
        let mut deps = rich_deps(t.pool.clone(), llm.clone(), Arc::new(cap), Arc::new(RecordingSink::default()));
        deps.builtins = vec![Arc::new(JoinTasksBuiltin::new(t.pool.clone()))];
        run_turn(&deps, ctx_for(t.alice, "c1", t.conv), Some("join them".into()), Vec::new()).await.unwrap();
        let block = result_block(&llm.requests()[1], "k1");
        assert_eq!((block["is_error"].clone(), block["content"].clone()), (json!(true), json!(want)), "{meta}");
        assert_eq!(count(&t.pool, "SELECT count(*) FROM task_group").await, 0, "{meta}: no group was created");
        assert_eq!(count(&t.pool, "SELECT count(*) FROM task WHERE group_id IS NOT NULL").await, 0, "{meta}: neither [a, b] nor the rewritten [c, d] joined");
    }
    // positive control: with a PASSING guard the same call joins
    let t = world().await;
    grant_both(&t.pool, &t.alice, "chan-1", "tool:kubeclaw/join_tasks").await;
    seed_capability(&t.pool, "ga", "http://ga.test/mcp", &["kubeclaw.on_tool_call"]).await;
    grant_both(&t.pool, &t.alice, "chan-1", "capability:ga").await;
    let (a, b) = (running_task(&t.pool, t.alice, "c1", "a").await, running_task(&t.pool, t.alice, "c1", "b").await);
    let cap = FakeCapability::new(vec![], HashMap::new()).with_endpoint_answer(
        "http://ga.test/mcp",
        "kubeclaw.on_tool_call",
        kubeclaw_coordinator::CallResult { content: json!([]), is_error: false },
        None,
    );
    let llm = Arc::new(FakeLlm::scripted(vec![tool_call("k1", JOIN_TASKS_TOOL, json!({"task_ids": id_strings(&[a, b])})), done()]));
    let mut deps = rich_deps(t.pool.clone(), llm.clone(), Arc::new(cap), Arc::new(RecordingSink::default()));
    deps.builtins = vec![Arc::new(JoinTasksBuiltin::new(t.pool.clone()))];
    run_turn(&deps, ctx_for(t.alice, "c1", t.conv), Some("join them".into()), Vec::new()).await.unwrap();
    assert_eq!(count(&t.pool, "SELECT count(*) FROM task_group").await, 1, "a passing guard lets the join through");
}

#[tokio::test]
async fn join_tasks_is_gated_like_list_tasks_by_user_and_channel_grants() {
    let t = world().await;
    let policy = SqlPolicyEngine::new(t.pool.clone());
    let carol = insert_user(&t.pool, "carol").await;
    let ctx_alice = turn_ctx(&t.pool, t.alice, "chan-1", "c1").await;
    let ctx_carol = turn_ctx(&t.pool, carol, "chan-1", "c1").await;
    assert!(!authorize_tool(&policy, &ctx_alice, JOIN_TASKS_TOOL).await.unwrap(), "no grants");
    grant_role(&t.pool, "user", &carol.0.to_string(), "invoke", "tool:kubeclaw/join_tasks").await;
    assert!(!authorize_tool(&policy, &ctx_carol, JOIN_TASKS_TOOL).await.unwrap(), "a user grant alone is not enough");
    grant_role(&t.pool, "channel_instance", "chan-1", "invoke", "tool:kubeclaw/join_tasks").await;
    assert!(authorize_tool(&policy, &ctx_carol, JOIN_TASKS_TOOL).await.unwrap(), "user AND channel allows");
    assert!(!authorize_tool(&policy, &ctx_alice, JOIN_TASKS_TOOL).await.unwrap(), "alice still has no user grant");
}

#[tokio::test]
async fn a_task_of_the_same_principal_in_another_conversation_is_refused_like_a_missing_one() {
    let t = world().await;
    let join = JoinTasksBuiltin::new(t.pool.clone());
    let ctx = ctx_for(t.alice, "c1", t.conv);
    let (mine, other_conv) = (running_task(&t.pool, t.alice, "c1", "mine").await, running_task(&t.pool, t.alice, "c2", "elsewhere").await);
    let err = join.call(&ctx, json!({"task_ids": id_strings(&[mine.clone(), other_conv.clone()])}), META).await.unwrap_err().to_string();
    assert_eq!(err, format!("task {}: no such task in this conversation", other_conv.id.0));
    assert_eq!(count(&t.pool, "SELECT count(*) FROM task_group").await, 0);
    assert_eq!(count(&t.pool, "SELECT count(*) FROM task WHERE group_id IS NOT NULL").await, 0);
    // positive control: two tasks of the same conversation join
    let also = running_task(&t.pool, t.alice, "c1", "also").await;
    join.call(&ctx, json!({"task_ids": id_strings(&[mine, also])}), META).await.unwrap();
    assert_eq!(count(&t.pool, "SELECT count(*) FROM task_group").await, 1);
}

const HANG: Duration = Duration::from_secs(30);

fn replies(n: usize) -> Vec<Vec<StreamEvent>> {
    (0..n)
        .map(|i| vec![StreamEvent::TextDelta(format!("reply {i}")), StreamEvent::End { stop_reason: "end_turn".into() }])
        .collect()
}

struct D {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    principal: PrincipalId,
    deps: Arc<TurnDeps>,
    llm: Arc<FakeLlm>,
    sink: Arc<RecordingSink>,
    conv: ConversationId,
}

/// alice (granted `capability:echo`), channel `chan-1`, conversation `c1`, capability `echo` with tasks, an LLM scripted with `n`
/// text replies.
async fn world_d(n: usize) -> D {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    let llm = Arc::new(FakeLlm::scripted(replies(n)));
    let sink = Arc::new(RecordingSink::default());
    let deps = Arc::new(rich_deps(
        pool.clone(),
        llm.clone(),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        sink.clone(),
    ));
    D { pool, _g: g, principal: t.principal, deps, llm, sink, conv: t.conv }
}

fn text(t: &str) -> Value {
    json!([{"type": "text", "text": t}])
}

/// A completed capability task of `echo` (delivery pending, due now) whose result reads `result of <ext>`.
async fn completed(d: &D, ext: &str) -> TaskRow {
    completed_task(&d.pool, d.principal, "c1", ext, text(&format!("result of {ext}")), false).await
}

/// Joins `ids` (3600 s) and returns the group id.
async fn join_ids(d: &D, ids: &[TaskId]) -> uuid::Uuid {
    match task_group::join_group(&d.pool, d.principal, "chan-1", "c1", d.conv, ids, 3600).await.unwrap() {
        JoinOutcome::Joined { group } => group,
        other => panic!("{other:?}"),
    }
}

/// `n` completed tasks joined into one group and made ready; returns the group and the rows in creation order.
async fn group_of(d: &D, exts: &[&str]) -> (uuid::Uuid, Vec<TaskRow>) {
    let mut rows = Vec::new();
    for e in exts {
        rows.push(completed(d, e).await);
    }
    let ids: Vec<TaskId> = rows.iter().map(|r| r.id).collect();
    let g = join_ids(d, &ids).await;
    assert_eq!(task_group::mark_ready_groups(&d.pool, 20).await.unwrap(), vec![g]);
    (g, rows)
}

fn turn_ctx_for(d: &D) -> TurnContext {
    TurnContext {
        kind: kubeclaw_coordinator::turn::TurnKind::TaskResult,
        native_identity: None,
        origin: Default::default(),
        conversation: d.conv,
        principal: d.principal,
        channel_instance: "chan-1".into(),
        conversation_ref: "c1".into(),
        turn_id: TurnId(uuid::Uuid::new_v4().to_string()),
    }
}

/// Runs the group follow-up directly (no delivery pass): the members' metadata rows become lazy injections, exactly as
/// `run_group_followup` builds them.
async fn run_group(d: &D, deps: &Arc<TurnDeps>, group: uuid::Uuid, header: &str) {
    let members: Vec<TaskRow> = task_group::group_members(&d.pool, group).await.unwrap().into_iter().filter(|m| m.delivery == DeliveryStatus::Pending).collect();
    let injections = members.iter().map(|m| build_group_injection(m).unwrap()).collect();
    tokio::time::timeout(HANG, run_group_followup_turn(deps, turn_ctx_for(d), GroupInjection { group_id: group, header: header.into() }, injections))
        .await
        .expect("no hang")
        .unwrap();
}

async fn roles(d: &D) -> Vec<String> {
    sqlx::query_scalar("SELECT role FROM message WHERE conversation_id = $1 ORDER BY id").bind(d.conv.0).fetch_all(&d.pool).await.unwrap()
}

async fn fresh(d: &D, id: TaskId) -> TaskRow {
    task::get_task(&d.pool, id).await.unwrap().unwrap()
}

fn tool_use_id_of(row: &TaskRow) -> String {
    format!("toolu_task_{}", row.id.0.simple())
}

#[tokio::test]
async fn two_members_become_one_followup_one_assistant_message_and_one_tool_row_each_in_creation_order() {
    let d = world_d(1).await;
    let (g, rows) = group_of(&d, &["a", "b"]).await;
    let header = group_header(g, 2, 2, &[]);
    run_group(&d, &d.deps, g, &header).await;
    // ONE llm call; the stored shape is the parallel-tool-call shape (Ruling 1)
    assert_eq!(d.llm.requests().len(), 1, "one follow-up turn for the group");
    assert_eq!(roles(&d).await, vec!["assistant", "tool", "tool", "assistant"]);
    let asst: Value = sqlx::query_scalar("SELECT content FROM message WHERE role = 'assistant' ORDER BY id LIMIT 1").fetch_one(&d.pool).await.unwrap();
    let uses = asst.as_array().unwrap();
    assert_eq!(uses.len(), 2);
    for (i, r) in rows.iter().enumerate() {
        assert_eq!((uses[i]["name"].as_str(), uses[i]["id"].as_str()), (Some("kubeclaw/task_result"), Some(tool_use_id_of(r).as_str())));
        assert_eq!(uses[i]["input"]["task_id"], r.id.0.to_string());
    }
    // the header is inside the FIRST tool_result only; each result is framed with its own task header
    let req = &d.llm.requests()[0];
    let first = result_text(req, &tool_use_id_of(&rows[0]));
    let second = result_text(req, &tool_use_id_of(&rows[1]));
    let h0 = task_header(&rows[0].id.0.to_string(), "capability", "echo", "completed");
    let h1 = task_header(&rows[1].id.0.to_string(), "capability", "echo", "completed");
    assert_eq!(first, format!("{header}\n{h0}\nresult of a"));
    assert_eq!(second, format!("{h1}\nresult of b"), "no header on the second result");
    // every member and the group flipped together
    for r in &rows {
        let f = fresh(&d, r.id).await;
        assert_eq!(f.delivery, DeliveryStatus::Delivered);
        assert!(task::load_result_content(&d.pool, r.id).await.unwrap().is_none(), "content cleared");
    }
    assert_eq!(task_group::get_group(&d.pool, g).await.unwrap().unwrap().status, "delivered");
    assert_eq!(d.sink.ends().len(), 1);
}

const GUARD_RES: &str = "kubeclaw.on_tool_result";

/// `d.deps` plus a guard capability `ga` (hook `on_tool_result`, `include_content`, the default fail-closed policy) answering every
/// call with `replace` and a replacement text that starts with `REPLACEMENT-START` and is `bytes` long.
async fn replacing_guard(d: &D, bytes: usize) -> (Arc<TurnDeps>, Arc<FakeCapability>) {
    seed_capability(&d.pool, "ga", "http://ga.test/mcp", &[GUARD_RES]).await;
    sqlx::query("UPDATE capability_manifest SET hook_config = $1 WHERE name = 'ga'")
        .bind(json!({ GUARD_RES: {"include_content": true} }))
        .execute(&d.pool)
        .await
        .unwrap();
    grant_both(&d.pool, &d.principal, "chan-1", "capability:ga").await;
    let replacement = format!("REPLACEMENT-START {}", "x".repeat(bytes - "REPLACEMENT-START ".len()));
    let cap = Arc::new(FakeCapability::new(vec![], HashMap::new()).with_endpoint_answer(
        "http://ga.test/mcp",
        GUARD_RES,
        kubeclaw_coordinator::CallResult { content: json!([{"type": "text", "text": replacement}]), is_error: false },
        Some(json!({"kubeclaw/verdict": "replace"})),
    ));
    let deps = rich_deps(d.pool.clone(), d.llm.clone(), cap.clone(), d.sink.clone());
    (Arc::new(deps), cap)
}

#[tokio::test]
async fn the_guard_replace_ceiling_is_split_across_the_group_by_the_real_n() {
    // ceiling = min(render_budget_chars(window) / n, MAX_RESPONSE_BYTES) (hooks.rs `combine_tool_result(records, replace_ceiling)`,
    // `judge`: a replacement over it is a Failure, which the guard's default `on_error: closed` turns into a withheld result).
    // At window 200 000 tokens the render budget is 100 000: n = 5 gives 20 000 and n = 2 gives 50 000. A 30 000-byte
    // replacement is therefore over the ceiling for 5 members and under it for 2.
    let five = world_d(1).await;
    assert_eq!(five.deps.context_window_tokens, 200_000, "the arithmetic above assumes the harness window");
    let (deps5, cap5) = replacing_guard(&five, 30_000).await;
    let (g5, _) = group_of(&five, &["a", "b", "c", "d", "e"]).await;
    run_group(&five, &deps5, g5, &group_header(g5, 5, 5, &[])).await;
    let members5 = task_group::group_members(&five.pool, g5).await.unwrap();
    assert_eq!(cap5.contexts().len(), 5, "the guard ran once per member");
    for m in &members5 {
        let text = result_text(&five.llm.requests()[0], &tool_use_id_of(m));
        assert!(!text.contains("REPLACEMENT-START"), "30 000 bytes is over the 20 000 ceiling at n = 5: {text}");
        assert!(text.contains("tool result withheld: guard ga unavailable"), "an over-ceiling replace fails closed: {text}");
    }
    // positive control: the SAME guard and the SAME 30 000-byte replacement at n = 2 (ceiling 50 000) is applied to both members
    let two = world_d(1).await;
    let (deps2, cap2) = replacing_guard(&two, 30_000).await;
    let (g2, _) = group_of(&two, &["a", "b"]).await;
    run_group(&two, &deps2, g2, &group_header(g2, 2, 2, &[])).await;
    assert_eq!(cap2.contexts().len(), 2);
    for m in task_group::group_members(&two.pool, g2).await.unwrap() {
        let text = result_text(&two.llm.requests()[0], &tool_use_id_of(&m));
        assert!(text.contains("REPLACEMENT-START"), "under the ceiling at n = 2 the replacement is the shown text: {text}");
        assert!(!text.contains("withheld"), "{text}");
    }
}

#[tokio::test]
async fn group_history_renders_each_member_result_distinctly_on_this_turn_and_on_a_later_one() {
    // Review Focus 1: `context::render` treats ONE tool_result per Tool row as an invariant; a single multi-block row would show the
    // model N copies of the first result. A LATER ordinary turn must still read each member's own text.
    let d = world_d(2).await;
    let (g, rows) = group_of(&d, &["a", "b", "c"]).await;
    run_group(&d, &d.deps, g, &group_header(g, 3, 3, &[])).await;
    run_turn(&d.deps, ctx_for(d.principal, "c1", d.conv), Some("thanks".into()), Vec::new()).await.unwrap();
    for (i, req) in d.llm.requests().iter().enumerate() {
        for (r, want) in rows.iter().zip(["result of a", "result of b", "result of c"]) {
            let t = result_text(req, &tool_use_id_of(r));
            assert!(t.ends_with(want), "request {i}: {} must end with {want:?}, got {t:?}", r.id.0);
            for other in ["result of a", "result of b", "result of c"].iter().filter(|o| **o != want) {
                assert!(!t.contains(*other), "request {i}: {} shows another member's text {other:?}: {t:?}", r.id.0);
            }
        }
    }
}

#[tokio::test]
async fn a_cancelled_member_is_named_in_the_header_and_never_shown() {
    let d = world_d(1).await;
    let (a, b) = (completed(&d, "a").await, completed(&d, "b").await);
    let running = running_task(&d.pool, d.principal, "c1", "gone").await;
    let g = join_ids(&d, &[a.id, running.id, b.id]).await;
    assert!(matches!(
        task::cancel_owned_task(&d.pool, d.principal, "chan-1", "c1", running.id).await.unwrap(),
        task::CancelTaskOutcome::Cancelled
    ));
    assert_eq!(task_group::mark_ready_groups(&d.pool, 20).await.unwrap(), vec![g]);
    run_group(&d, &d.deps, g, &group_header(g, 2, 3, &[running.id])).await;
    let first = result_text(&d.llm.requests()[0], &tool_use_id_of(&a));
    assert!(first.starts_with(&format!("results of task group {g} (2 of 3 tasks); cancelled: {}\n", running.id.0)), "{first}");
    assert_eq!(roles(&d).await, vec!["assistant", "tool", "tool", "assistant"], "the cancelled member has no pair");
    assert_eq!(fresh(&d, running.id).await.delivery, DeliveryStatus::None, "a cancelled member is never re-marked");
}

#[tokio::test]
async fn a_member_without_content_fails_the_turn_before_anything_persists_and_the_retry_reinjects_all() {
    let d = world_d(1).await;
    let (g, rows) = group_of(&d, &["a", "b"]).await;
    // the SECOND member's content vanished (erased): the lazy load fails after the first member was guarded and framed
    sqlx::query("UPDATE task SET result_content = NULL WHERE id = $1").bind(rows[1].id.0).execute(&d.pool).await.unwrap();
    run_group(&d, &d.deps, g, &group_header(g, 2, 2, &[])).await;
    assert!(roles(&d).await.is_empty(), "nothing was persisted");
    for r in &rows {
        assert_eq!(fresh(&d, r.id).await.delivery, DeliveryStatus::Pending, "every member stays pending");
    }
    assert_eq!(task_group::get_group(&d.pool, g).await.unwrap().unwrap().status, "open");
    assert!(d.llm.requests().is_empty());
    assert_eq!(d.sink.ends().iter().map(|e| e.error.as_deref()).collect::<Vec<_>>(), vec![Some(TURN_ERROR_MESSAGE)]);
    // repaired: the retry injects BOTH members (positive control)
    sqlx::query("UPDATE task SET result_content = $2 WHERE id = $1").bind(rows[1].id.0).bind(text("result of b")).execute(&d.pool).await.unwrap();
    run_group(&d, &d.deps, g, &group_header(g, 2, 2, &[])).await;
    assert_eq!(roles(&d).await, vec!["assistant", "tool", "tool", "assistant"]);
    assert_eq!(task_group::get_group(&d.pool, g).await.unwrap().unwrap().status, "delivered");
}

#[tokio::test]
async fn a_member_already_delivered_behind_the_groups_back_is_already_handled_for_the_whole_group() {
    let d = world_d(1).await;
    let (g, rows) = group_of(&d, &["a", "b"]).await;
    let members: Vec<TaskRow> = task_group::group_members(&d.pool, g).await.unwrap();
    let injections: Vec<_> = members.iter().map(|m| build_group_injection(m).unwrap()).collect();
    // after the batch was read, the second member is delivered by someone else
    sqlx::query("UPDATE task SET delivery_status = 'delivered', delivered_at = now() WHERE id = $1").bind(rows[1].id.0).execute(&d.pool).await.unwrap();
    tokio::time::timeout(HANG, run_group_followup_turn(&d.deps, turn_ctx_for(&d), GroupInjection { group_id: g, header: "h".into() }, injections))
        .await
        .expect("no hang")
        .unwrap();
    assert!(roles(&d).await.is_empty(), "no message row");
    assert_eq!(fresh(&d, rows[0].id).await.delivery, DeliveryStatus::Pending, "the first member's flip rolled back");
    assert_eq!(task_group::get_group(&d.pool, g).await.unwrap().unwrap().status, "open");
    assert_eq!(d.sink.ends().iter().map(|e| e.error.as_deref()).collect::<Vec<_>>(), vec![Some(TURN_ERROR_MESSAGE)]);
}

#[tokio::test]
async fn group_failed_members_record_typed_failures_in_creation_order() {
    let d = world_d(1).await;
    let ok = completed(&d, "ok").await;
    let failed = completed_task(&d.pool, d.principal, "c1", "bad", text("boom"), true).await;
    let slow = running_task(&d.pool, d.principal, "c1", "slow").await;
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1").bind(slow.id.0).execute(&d.pool).await.unwrap();
    assert_eq!(task::timeout_overdue(&d.pool, 10).await.unwrap(), vec![slow.id]);
    let g = join_ids(&d, &[ok.id, failed.id, slow.id]).await;
    task_group::mark_ready_groups(&d.pool, 20).await.unwrap();
    run_group(&d, &d.deps, g, &group_header(g, 3, 3, &[])).await;
    let end = d.sink.last_end();
    let codes: Vec<(String, String)> = end.rich.tool_failures.iter().map(|f| (f.tool.clone(), f.code.clone())).collect();
    assert_eq!(
        codes,
        vec![("echo".to_string(), "capability_error".to_string()), ("echo".to_string(), "tool_timed_out".to_string())],
        "one typed failure per failed or timed_out member, creation order, none for the completed one"
    );
    // each member's own header still states its status
    let req = &d.llm.requests()[0];
    assert!(result_text(req, &tool_use_id_of(&failed)).contains("finished: failed;"));
    assert!(result_text(req, &tool_use_id_of(&slow)).contains("finished: timed_out;"));
}

async fn gtick(d: &D) -> (Vec<(TaskId, DeliveryOutcome)>, Vec<(uuid::Uuid, DeliveryOutcome)>) {
    tokio::time::timeout(HANG, task_tick_groups_and_wait(&d.deps)).await.expect("a tick must not hang")
}

async fn make_due(d: &D, group: uuid::Uuid) {
    sqlx::query("UPDATE task_group SET next_attempt_at = now() - interval '1 second' WHERE id = $1")
        .bind(group)
        .execute(&d.pool)
        .await
        .unwrap();
}

/// `n` completed tasks joined into one group, NOT yet ready: the tick's own readiness pass does that.
async fn joined_group(d: &D, exts: &[&str]) -> (uuid::Uuid, Vec<TaskRow>) {
    let mut rows = Vec::new();
    for e in exts {
        rows.push(completed(d, e).await);
    }
    let ids: Vec<TaskId> = rows.iter().map(|r| r.id).collect();
    (join_ids(d, &ids).await, rows)
}

async fn llm_turn_tokens(d: &D) -> f64 {
    sqlx::query_scalar("SELECT tokens::float8 FROM quota_bucket WHERE principal = $1 AND kind = 'llm_turn'")
        .bind(d.principal.0)
        .fetch_one(&d.pool)
        .await
        .unwrap()
}

async fn llm_turn_bucket(d: &D, tokens: i32) {
    sqlx::query("INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) VALUES ($1, NULL, 'llm_turn', $2, 5, 0.0, now())")
        .bind(d.principal.0)
        .bind(tokens)
        .execute(&d.pool)
        .await
        .unwrap();
}

async fn group_status(d: &D, g: uuid::Uuid) -> String {
    task_group::get_group(&d.pool, g).await.unwrap().unwrap().status
}

async fn audit_count(d: &D, like: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE verdict = 'deny' AND resource LIKE 'task:%' AND reason LIKE $1")
        .bind(like)
        .fetch_one(&d.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_tick_readies_and_delivers_a_group_as_one_follow_up_spending_one_llm_turn_and_a_second_tick_adds_nothing() {
    let d = world_d(1).await;
    llm_turn_bucket(&d, 5).await;
    let (g, rows) = joined_group(&d, &["a", "b"]).await;
    let (per_row, per_group) = gtick(&d).await;
    assert_eq!((per_row, per_group), (vec![], vec![(g, DeliveryOutcome::Started)]), "the group, not its rows");
    assert_eq!(llm_turn_tokens(&d).await, 4.0, "ONE llm_turn token for the group");
    assert_eq!(d.llm.requests().len(), 1);
    assert_eq!(roles(&d).await, vec!["assistant", "tool", "tool", "assistant"]);
    let first = result_text(&d.llm.requests()[0], &tool_use_id_of(&rows[0]));
    assert!(first.starts_with(&format!("results of task group {g} (2 of 2 tasks)\n[background task {} from capability echo finished: completed;", rows[0].id.0)), "{first}");
    assert_eq!(group_status(&d, g).await, "delivered");
    let (per_row, per_group) = gtick(&d).await;
    assert!(per_row.is_empty() && per_group.is_empty(), "a delivered group is never due again");
    assert_eq!((d.llm.requests().len(), llm_turn_tokens(&d).await), (1, 4.0));
}

#[tokio::test]
async fn a_group_waits_for_the_slowest_member_and_delivers_on_the_tick_after_it_completes() {
    let d = world_d(1).await;
    let done = completed(&d, "done").await;
    let slow = running_task(&d.pool, d.principal, "c1", "slow").await;
    let g = join_ids(&d, &[done.id, slow.id]).await;
    let (per_row, per_group) = gtick(&d).await;
    assert!(per_row.is_empty() && per_group.is_empty(), "one member still runs: nothing is delivered, not even the finished one");
    assert!(d.llm.requests().is_empty());
    assert_eq!(fresh(&d, done.id).await.delivery, DeliveryStatus::Pending);
    task::complete_task(&d.pool, "capability", "echo", "slow", &text("result of slow"), false).await.unwrap();
    let (_, per_group) = gtick(&d).await;
    assert_eq!(per_group, vec![(g, DeliveryOutcome::Started)]);
    assert_eq!(roles(&d).await, vec!["assistant", "tool", "tool", "assistant"]);
}

#[tokio::test]
async fn wait_expiry_delivers_the_finished_members_and_the_runner_delivers_alone_later() {
    let d = world_d(2).await;
    let done = completed(&d, "done").await;
    let slow = running_task(&d.pool, d.principal, "c1", "slow").await;
    let g = join_ids(&d, &[done.id, slow.id]).await;
    sqlx::query("UPDATE task_group SET wait_until = now() - interval '1 second' WHERE id = $1").bind(g).execute(&d.pool).await.unwrap();
    let (_, per_group) = gtick(&d).await;
    assert_eq!(per_group, vec![(g, DeliveryOutcome::Started)]);
    let first = result_text(&d.llm.requests()[0], &tool_use_id_of(&done));
    assert!(first.starts_with(&format!("results of task group {g} (1 of 2 tasks)\n")), "k is the included count, n the joined size: {first}");
    assert_eq!(fresh(&d, slow.id).await.group_id, None, "the running member left the group");
    assert_eq!(roles(&d).await, vec!["assistant", "tool", "assistant"], "a group with one survivor still uses the group path");
    // later: the runner completes and delivers ALONE with its own turn (positive control for "two replies")
    task::complete_task(&d.pool, "capability", "echo", "slow", &text("result of slow"), false).await.unwrap();
    let (per_row, per_group) = gtick(&d).await;
    assert_eq!((per_row, per_group), (vec![(slow.id, DeliveryOutcome::Started)], vec![]));
    assert_eq!(d.llm.requests().len(), 2);
    let alone = result_text(&d.llm.requests()[1], &tool_use_id_of(&slow));
    assert!(!alone.contains("task group"), "an ungrouped result carries no header: {alone}");
}

#[tokio::test]
async fn wait_expiry_with_every_member_still_running_empties_the_group_and_each_member_delivers_alone_later() {
    let d = world_d(2).await;
    llm_turn_bucket(&d, 5).await;
    let (a, b) = (running_task(&d.pool, d.principal, "c1", "a").await, running_task(&d.pool, d.principal, "c1", "b").await);
    let g = join_ids(&d, &[a.id, b.id]).await;
    sqlx::query("UPDATE task_group SET wait_until = now() - interval '1 second' WHERE id = $1").bind(g).execute(&d.pool).await.unwrap();
    // D8 "left": the expiry readies the group and detaches BOTH running members, so no member is included
    let (per_row, per_group) = gtick(&d).await;
    assert_eq!((per_row, per_group), (vec![], vec![(g, DeliveryOutcome::Empty)]));
    assert_eq!(group_status(&d, g).await, "empty");
    assert_eq!((fresh(&d, a.id).await.group_id, fresh(&d, b.id).await.group_id), (None, None), "both left the group");
    assert_eq!((d.llm.requests().len(), d.sink.starts().len(), d.sink.ends().len()), (0, 0, 0), "no follow-up turn");
    assert_eq!(llm_turn_tokens(&d).await, 5.0, "no quota spend");
    // each member later delivers INDIVIDUALLY, one turn each (completed one at a time so the two ordinary rows never race a slot)
    task::complete_task(&d.pool, "capability", "echo", "a", &text("result of a"), false).await.unwrap();
    let (per_row, per_group) = gtick(&d).await;
    assert_eq!((per_row, per_group), (vec![(a.id, DeliveryOutcome::Started)], vec![]));
    task::complete_task(&d.pool, "capability", "echo", "b", &text("result of b"), false).await.unwrap();
    let (per_row, per_group) = gtick(&d).await;
    assert_eq!((per_row, per_group), (vec![(b.id, DeliveryOutcome::Started)], vec![]));
    assert_eq!(d.llm.requests().len(), 2, "two separate turns, positive control for 'no follow-up for the group'");
    let alone = result_text(&d.llm.requests()[0], &tool_use_id_of(&a));
    assert!(!alone.contains("task group"), "an ungrouped result carries no group header: {alone}");
}

#[tokio::test]
async fn an_all_cancelled_group_ends_empty_before_any_gate_with_no_turn_no_quota_spend_and_no_audit() {
    let d = world_d(0).await;
    llm_turn_bucket(&d, 1).await;
    let (a, b) = (running_task(&d.pool, d.principal, "c1", "a").await, running_task(&d.pool, d.principal, "c1", "b").await);
    let g = join_ids(&d, &[a.id, b.id]).await;
    for t in [&a, &b] {
        assert!(matches!(
            task::cancel_owned_task(&d.pool, d.principal, "chan-1", "c1", t.id).await.unwrap(),
            task::CancelTaskOutcome::Cancelled
        ));
    }
    // EVERY gate would refuse or defer: a disabled principal. Empty is checked first, so none of them runs.
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#).bind(d.principal.0).execute(&d.pool).await.unwrap();
    let (per_row, per_group) = gtick(&d).await;
    assert_eq!((per_row, per_group), (vec![], vec![(g, DeliveryOutcome::Empty)]));
    assert_eq!(group_status(&d, g).await, "empty");
    assert_eq!((d.llm.requests().len(), d.sink.starts().len(), d.sink.ends().len()), (0, 0, 0));
    assert_eq!(llm_turn_tokens(&d).await, 1.0, "no quota spend");
    assert_eq!(audit_count(&d, "task result%").await, 0, "the cancelled list is never shown and nothing is audited");
    assert_eq!(fresh(&d, a.id).await.delivery, DeliveryStatus::None, "cancelled members keep delivery none");
}

#[tokio::test]
async fn a_disabled_principal_refuses_every_member_with_an_audit_row_each_and_no_notice() {
    let d = world_d(0).await;
    let (g, rows) = joined_group(&d, &["a", "b"]).await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#).bind(d.principal.0).execute(&d.pool).await.unwrap();
    let (_, per_group) = gtick(&d).await;
    assert_eq!(per_group, vec![(g, DeliveryOutcome::Refused("principal_disabled"))]);
    for r in &rows {
        assert_eq!(fresh(&d, r.id).await.delivery, DeliveryStatus::Refused);
    }
    assert_eq!(group_status(&d, g).await, "refused");
    assert_eq!(audit_count(&d, "task result refused: principal_disabled").await, 2, "one audit row per member");
    assert!(d.sink.starts().is_empty() && d.sink.ends().is_empty() && d.llm.requests().is_empty(), "no notice, no turn");
}

#[tokio::test]
async fn a_group_whose_channel_is_gone_ends_its_members_undeliverable_without_a_notice() {
    let d = world_d(0).await;
    let (g, rows) = joined_group(&d, &["a", "b"]).await;
    // the group's `channel_instance_id` is a plain copy (no FK): a copy naming a missing instance is the channel-gone state
    sqlx::query("UPDATE task_group SET channel_instance_id = 'ghost-chan' WHERE id = $1").bind(g).execute(&d.pool).await.unwrap();
    let (_, per_group) = gtick(&d).await;
    assert_eq!(per_group, vec![(g, DeliveryOutcome::Undeliverable("channel_gone"))]);
    for r in &rows {
        let f = fresh(&d, r.id).await;
        assert_eq!((f.delivery, f.delivery_reason.as_deref()), (DeliveryStatus::Undeliverable, Some("channel_gone")));
    }
    assert_eq!(group_status(&d, g).await, "undeliverable");
    assert_eq!(audit_count(&d, "task result undeliverable: channel_gone").await, 2);
    assert!(d.sink.starts().is_empty() && d.sink.ends().is_empty(), "no notice for a gone channel");
}

#[tokio::test]
async fn fifty_attempts_or_a_day_from_ready_at_gives_up_with_exactly_one_generic_notice() {
    let d = world_d(1).await;
    // by attempts
    let (g1, rows1) = joined_group(&d, &["a", "b"]).await;
    task_group::mark_ready_groups(&d.pool, 20).await.unwrap();
    sqlx::query("UPDATE task_group SET delivery_attempts = 50 WHERE id = $1").bind(g1).execute(&d.pool).await.unwrap();
    let (_, per_group) = gtick(&d).await;
    assert_eq!(per_group, vec![(g1, DeliveryOutcome::GaveUp)]);
    for r in &rows1 {
        let f = fresh(&d, r.id).await;
        assert_eq!((f.delivery, f.delivery_reason.as_deref()), (DeliveryStatus::Undeliverable, Some("deferred_too_long")));
    }
    assert_eq!(audit_count(&d, "task result undeliverable: deferred too long").await, 2, "an audit row per member");
    let ends = d.sink.ends();
    assert_eq!(ends.len(), 1, "exactly ONE notice for the group");
    assert_eq!((ends[0].code.as_deref(), ends[0].error.as_deref()), (Some(TASK_UNDELIVERABLE_CODE), Some(TASK_UNDELIVERABLE_MESSAGE)));
    let shown = format!("{:?}", ends[0]);
    assert!(!shown.contains("result of a") && !shown.contains(&rows1[0].id.0.to_string()), "no task content or id: {shown}");
    // the clock starts at ready_at, NOT at creation: a group created 30 h ago but ready just now is delivered (positive control)
    let (g2, _) = joined_group(&d, &["c", "d"]).await;
    sqlx::query("UPDATE task_group SET created_at = now() - interval '30 hours', wait_until = now() - interval '29 hours' WHERE id = $1")
        .bind(g2)
        .execute(&d.pool)
        .await
        .unwrap();
    let (_, per_group) = gtick(&d).await;
    assert_eq!(per_group, vec![(g2, DeliveryOutcome::Started)], "not given up: its ready_at is fresh");
    // and by age counted from ready_at
    let (g3, _) = joined_group(&d, &["e", "f"]).await;
    task_group::mark_ready_groups(&d.pool, 20).await.unwrap();
    sqlx::query("UPDATE task_group SET ready_at = now() - interval '25 hours' WHERE id = $1").bind(g3).execute(&d.pool).await.unwrap();
    let (_, per_group) = gtick(&d).await;
    assert_eq!(per_group, vec![(g3, DeliveryOutcome::GaveUp)]);
    assert_eq!(d.sink.ends().iter().filter(|e| e.code.as_deref() == Some(TASK_UNDELIVERABLE_CODE)).count(), 2, "one notice per given-up group, none retried");
}

#[tokio::test]
async fn no_adapter_session_or_an_exhausted_llm_turn_quota_defers_the_group_with_nothing_sent() {
    let d = world_d(1).await;
    // quota exhausted
    llm_turn_bucket(&d, 0).await;
    let (g, _) = joined_group(&d, &["a", "b"]).await;
    let (_, per_group) = gtick(&d).await;
    assert_eq!(per_group, vec![(g, DeliveryOutcome::Deferred)]);
    let row = task_group::get_group(&d.pool, g).await.unwrap().unwrap();
    assert_eq!(row.delivery_attempts, 1);
    assert!(row.next_attempt_at.unwrap() > chrono::Utc::now(), "backed off");
    assert!(d.sink.starts().is_empty() && d.sink.ends().is_empty(), "no Start, no End, no error text");
    // positive control: a token and the group is delivered once it is due again
    sqlx::query("UPDATE quota_bucket SET tokens = 1 WHERE principal = $1 AND kind = 'llm_turn'").bind(d.principal.0).execute(&d.pool).await.unwrap();
    make_due(&d, g).await;
    assert_eq!(gtick(&d).await.1, vec![(g, DeliveryOutcome::Started)]);
    // no live adapter session: a registry with no connection. The first half spent the bucket's one token, so reset it to 1 FIRST:
    // with a token available, only the missing session can defer the group, and the untouched token proves the session gate runs
    // BEFORE the quota peek and the slot.
    // (an UPDATE: `llm_turn_bucket` INSERTs and the bucket row already exists)
    sqlx::query("UPDATE quota_bucket SET tokens = 1 WHERE principal = $1 AND kind = 'llm_turn'").bind(d.principal.0).execute(&d.pool).await.unwrap();
    let registry = Arc::new(kubeclaw_coordinator::ConnectionRegistry::new());
    let mut deps = rich_deps(
        d.pool.clone(),
        d.llm.clone(),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        Arc::new(kubeclaw_coordinator::RegistryOutboundSink::new(registry)),
    );
    deps.turn_control = d.deps.turn_control.clone();
    let deps = Arc::new(deps);
    let (g2, _) = joined_group(&d, &["c", "d"]).await;
    let (_, per_group) = tokio::time::timeout(HANG, task_tick_groups_and_wait(&deps)).await.unwrap();
    assert_eq!(per_group, vec![(g2, DeliveryOutcome::Deferred)], "deferred BEFORE the quota peek and the slot");
    assert_eq!(llm_turn_tokens(&d).await, 1.0, "the token is untouched: the session gate fired before quota");
    let row2 = task_group::get_group(&d.pool, g2).await.unwrap().unwrap();
    assert_eq!(row2.delivery_attempts, 1);
    assert!(row2.next_attempt_at.unwrap() > chrono::Utc::now(), "backed off");
    let requests_before = d.llm.requests().len();
    // positive control: the same group, the same single token, but `d.deps` (a sink with a live session) once it is due again
    make_due(&d, g2).await;
    assert_eq!(gtick(&d).await.1, vec![(g2, DeliveryOutcome::Started)], "only the missing session deferred it");
    assert_eq!(d.llm.requests().len(), requests_before + 1);
    assert_eq!(llm_turn_tokens(&d).await, 0.0, "delivery spent the token");
}

#[tokio::test]
async fn an_anonymous_owner_without_an_llm_turn_bucket_has_every_member_refused() {
    let d = world_d(0).await;
    let anon = PrincipalId(ANONYMOUS_PRINCIPAL);
    let (a, b) = (
        create_task_row(&d.pool, anon, "chan-1", "c1", "echo", "anon-a", None).await,
        create_task_row(&d.pool, anon, "chan-1", "c1", "echo", "anon-b", None).await,
    );
    for e in ["anon-a", "anon-b"] {
        task::complete_task(&d.pool, "capability", "echo", e, &text("r"), false).await.unwrap();
    }
    let out = task_group::join_group(&d.pool, anon, "chan-1", "c1", d.conv, &[a.id, b.id], 3600).await.unwrap();
    let JoinOutcome::Joined { group } = out else { panic!("{out:?}") };
    let (_, per_group) = gtick(&d).await;
    assert_eq!(per_group, vec![(group, DeliveryOutcome::Refused("anonymous"))]);
    assert_eq!(group_status(&d, group).await, "refused");
    assert_eq!(audit_count(&d, "task result refused: anonymous").await, 2);
    assert!(d.sink.ends().is_empty() && d.llm.requests().is_empty());
}

#[tokio::test]
async fn a_busy_conversation_defers_the_group_and_it_is_delivered_when_the_slot_frees() {
    let d = world_d(1).await;
    let (g, _) = joined_group(&d, &["a", "b"]).await;
    let busy = d
        .deps
        .turn_control
        .try_start(
            SlotKey::new("chan-1", "c1"),
            Admission { turn_id: "user-turn".into(), owner: Owner::new(d.principal, ""), idempotency_key: None },
        )
        .expect("the conversation starts idle");
    assert_eq!(gtick(&d).await.1, vec![(g, DeliveryOutcome::Deferred)]);
    assert_eq!(task_group::get_group(&d.pool, g).await.unwrap().unwrap().delivery_attempts, 1);
    assert_eq!((d.llm.requests().len(), d.sink.ends().len()), (0, 0), "nothing ran");
    assert!(gtick(&d).await.1.is_empty(), "not due yet: the next tick does not even look at it");
    drop(busy);
    make_due(&d, g).await;
    assert_eq!(gtick(&d).await.1, vec![(g, DeliveryOutcome::Started)]);
}

#[tokio::test]
async fn a_revoked_grant_refuses_every_member_and_the_group_ends_empty_with_the_slot_released() {
    let d = world_d(1).await;
    let (g, rows) = joined_group(&d, &["a", "b"]).await;
    sqlx::query("DELETE FROM role_binding WHERE subject_kind = 'user' AND subject_id = $1").bind(d.principal.0.to_string()).execute(&d.pool).await.unwrap();
    let (_, per_group) = gtick(&d).await;
    assert_eq!(per_group, vec![(g, DeliveryOutcome::Empty)], "every member denied: nothing left to deliver");
    for r in &rows {
        let f = fresh(&d, r.id).await;
        assert_eq!((f.delivery, f.delivery_reason.as_deref()), (DeliveryStatus::Refused, Some("authorization")));
    }
    assert_eq!(group_status(&d, g).await, "empty");
    assert_eq!(audit_count(&d, "task result refused: authorization").await, 2);
    assert!(d.sink.ends().is_empty() && d.llm.requests().is_empty());
    // positive control: the slot was released, so with the grant back a new group is delivered
    grant_both(&d.pool, &d.principal, "chan-1", "capability:echo").await;
    let (g2, _) = joined_group(&d, &["c", "d"]).await;
    assert_eq!(gtick(&d).await.1, vec![(g2, DeliveryOutcome::Started)]);
}

#[tokio::test]
async fn a_follow_up_that_errors_counts_as_an_attempt_and_the_group_is_eventually_given_up() {
    let d = world_d(2).await;
    let (g, rows) = joined_group(&d, &["a", "b"]).await;
    // a member whose stored content is permanently gone: the follow-up returns Err on every retry
    sqlx::query("UPDATE task SET result_content = NULL WHERE id = $1").bind(rows[1].id.0).execute(&d.pool).await.unwrap();
    let (_, per_group) = gtick(&d).await;
    assert_eq!(per_group, vec![(g, DeliveryOutcome::Started)]);
    let row = task_group::get_group(&d.pool, g).await.unwrap().unwrap();
    assert_eq!((row.status.as_str(), row.delivery_attempts), ("open", 1), "the Err follow-up counted as an attempt");
    assert!(row.next_attempt_at.unwrap() > chrono::Utc::now(), "and backed off");
    assert_eq!(fresh(&d, rows[0].id).await.delivery, DeliveryStatus::Pending);
    // a second failing retry counts again (positive control that it is not a one-off)
    make_due(&d, g).await;
    assert_eq!(gtick(&d).await.1, vec![(g, DeliveryOutcome::Started)]);
    assert_eq!(task_group::get_group(&d.pool, g).await.unwrap().unwrap().delivery_attempts, 2);
    // near the cap, the next failure reaches it and the following pass gives the group up
    sqlx::query("UPDATE task_group SET delivery_attempts = 49 WHERE id = $1").bind(g).execute(&d.pool).await.unwrap();
    make_due(&d, g).await;
    assert_eq!(gtick(&d).await.1, vec![(g, DeliveryOutcome::Started)]);
    assert_eq!(task_group::get_group(&d.pool, g).await.unwrap().unwrap().delivery_attempts, 50);
    make_due(&d, g).await;
    assert_eq!(gtick(&d).await.1, vec![(g, DeliveryOutcome::GaveUp)]);
    assert_eq!(group_status(&d, g).await, "undeliverable");
    for r in &rows {
        assert_eq!(fresh(&d, r.id).await.delivery, DeliveryStatus::Undeliverable);
    }
}
