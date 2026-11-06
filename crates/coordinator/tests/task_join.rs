//! Task join (docs/specs/2026-10-30-v2-task-join.md): the `kubeclaw/join_tasks` builtin, readiness, the group pass of delivery, the
//! group follow-up turn, erasure and the 5a / g2 / g3 interactions. Real Postgres, scripted LLM, `RecordingSink`; nothing sleeps.
mod common;

use common::*;
use kubeclaw_coordinator::llm::FakeLlm;
use kubeclaw_coordinator::task::tools::{JoinTasksBuiltin, JOIN_TASKS_TOOL};
use kubeclaw_coordinator::turn::tools::{authorize_tool, BuiltinTool, CallMeta};
use kubeclaw_coordinator::{run_turn, FakeCapability, TurnContext};
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::conversation::ConversationId;
use kubeclaw_store::task;
use kubeclaw_store::PrincipalId;
use serde_json::json;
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
