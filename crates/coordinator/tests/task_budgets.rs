//! Task budgets, the check on every model call of a run (docs/specs/2026-12-26-v2-task-budgets.md TQ16 to TQ19): the run loop, run
//! compaction and the final report are refused once the root task's ceiling is reached, and the run ends failed with the refusal's
//! exact text. A run outside a budgeted tree is never checked and never reads the budget columns.
//!
//! The fixture is the capability background-run world: a budgeted parent task (source `capability`) and a run started under it.

mod common;

use common::cbr_world::*;
use kubeclaw_coordinator::llm::StreamEvent;
use kubeclaw_store::task;
use serde_json::json;
use uuid::Uuid;

const TOKENS_TEXT: &str = "task budget reached (tokens); the task can make no more model calls";
const COST_TEXT: &str = "task budget reached (cost); the task can make no more model calls";
const UNAVAILABLE_TEXT: &str = "task budget could not be checked; try again";

/// A tool-call turn whose reply measures `input` prompt tokens and 5 output tokens (`15` in total for `input` = 10).
fn call_with_usage(id: &str, input: u32) -> Vec<StreamEvent> {
    let mut events = vec![StreamEvent::usage(input, Some(5))];
    events.extend(common::tool_call(id, "plain", json!({})));
    events
}

async fn set_budget(w: &W, tokens: Option<i64>, cost: Option<i64>, spent: i64) {
    sqlx::query(
        "UPDATE task SET budget_tokens = $2, budget_cost_microusd = $3, spent_tokens = $4, spent_cost_microusd = $5 WHERE id = $1",
    )
    .bind(w.parent.id.0)
    .bind(tokens)
    .bind(cost)
    .bind(if cost.is_some() { 0 } else { spent })
    .bind(if cost.is_some() { spent } else { 0 })
    .execute(&w.pool)
    .await
    .unwrap();
}

async fn run_status(w: &W, id: Uuid) -> String {
    sqlx::query_scalar("SELECT status FROM agent_run WHERE id = $1")
        .bind(id)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

async fn parent_status(w: &W) -> String {
    sqlx::query_scalar("SELECT status FROM task WHERE id = $1")
        .bind(w.parent.id.0)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

/// The text the run ended with: the last line of its framed result (the frame's header names the run and its counts).
async fn run_text(w: &W, id: Uuid) -> String {
    let framed = task::api_result_text(&w.pool, id)
        .await
        .unwrap()
        .unwrap_or_default();
    framed.lines().last().unwrap_or_default().to_string()
}

async fn assert_failed_with(w: &W, id: Uuid, text: &str) {
    assert_eq!(run_status(w, id).await, "failed");
    assert_eq!(run_text(w, id).await, text);
}

#[tokio::test]
async fn child_run_stops_after_the_ceiling() {
    let w = world_opts(Opts {
        events: vec![call_with_usage("t1", 10), reply("NEVER")],
        ..Opts::default()
    })
    .await;
    // One token of room: the first call passes (spent = ceiling - 1) and spends 15, so the second is refused.
    set_budget(&w, Some(100), None, 99).await;
    let id = child(&w, "scan").await;
    run_pending(&w).await;
    assert_eq!(
        w.llm.requests().len(),
        1,
        "only the first call reached the model"
    );
    assert_failed_with(&w, id, TOKENS_TEXT).await;
    assert_eq!(
        parent_status(&w).await,
        "running",
        "the parent task is not ended by the refusal"
    );
}

#[tokio::test]
async fn cost_ceiling_refuses_with_the_cost_text() {
    let w = world_opts(Opts {
        events: vec![reply("NEVER")],
        ..Opts::default()
    })
    .await;
    set_budget(&w, None, Some(500), 500).await;
    let id = child(&w, "scan").await;
    run_pending(&w).await;
    assert_eq!(w.llm.requests().len(), 0, "the first call was refused");
    assert_failed_with(&w, id, COST_TEXT).await;
}

#[tokio::test]
async fn a_run_with_room_is_not_refused() {
    let w = world_opts(Opts {
        events: vec![call_with_usage("t1", 10), reply("REPORT")],
        ..Opts::default()
    })
    .await;
    set_budget(&w, Some(100), None, 0).await;
    let id = child(&w, "scan").await;
    run_pending(&w).await;
    assert_eq!(run_status(&w, id).await, "completed");
    assert_eq!(w.llm.requests().len(), 2);
}

#[tokio::test]
async fn run_compaction_is_checked() {
    // Window 200k: a measured prompt of 146k on the second call crosses the compaction trigger on the third iteration.
    let w = world_opts(Opts {
        events: vec![
            call_with_usage("t1", 10),
            call_with_usage("t2", 146_000),
            vec![
                StreamEvent::TextDelta("SUMMARY".into()),
                StreamEvent::End {
                    stop_reason: "end_turn".into(),
                },
            ],
            reply("NEVER"),
        ],
        ..Opts::default()
    })
    .await;
    // 15 + 146_005 = 146_020 is exactly the ceiling after the second call.
    set_budget(&w, Some(146_020), None, 0).await;
    let id = child(&w, "scan").await;
    run_pending(&w).await;
    assert_eq!(
        w.llm.requests().len(),
        2,
        "the summariser call never reached the model"
    );
    assert_failed_with(&w, id, TOKENS_TEXT).await;
}

#[tokio::test]
async fn the_final_report_is_checked() {
    let w = world_opts(Opts {
        events: vec![call_with_usage("t1", 10), reply("REPORT")],
        ..Opts::default()
    })
    .await;
    sqlx::query("UPDATE agent_profile SET max_iterations = 1 WHERE name = 'general'")
        .execute(&w.pool)
        .await
        .unwrap();
    set_budget(&w, Some(15), None, 0).await;
    let id = child(&w, "scan").await;
    run_pending(&w).await;
    assert_eq!(w.llm.requests().len(), 1, "no report call was made");
    assert_failed_with(&w, id, TOKENS_TEXT).await;
}

/// A text reply that measures `input` prompt tokens and 5 output tokens.
fn text_with_usage(text: &str, input: u32) -> Vec<StreamEvent> {
    vec![
        StreamEvent::usage(input, Some(5)),
        StreamEvent::TextDelta(text.into()),
        StreamEvent::End {
            stop_reason: "end_turn".into(),
        },
    ]
}

async fn root_spent_tokens(w: &W) -> i64 {
    sqlx::query_scalar("SELECT spent_tokens FROM task WHERE id = $1")
        .bind(w.parent.id.0)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_summariser_call_is_counted_on_the_root() {
    // The same shape as `run_compaction_is_checked`, with room: the summariser call runs and its spend lands on the root too.
    let w = world_opts(Opts {
        events: vec![
            call_with_usage("t1", 10),
            call_with_usage("t2", 146_000),
            text_with_usage("SUMMARY", 20),
            text_with_usage("REPORT", 30),
        ],
        ..Opts::default()
    })
    .await;
    set_budget(&w, Some(10_000_000), None, 0).await;
    let id = child(&w, "scan").await;
    run_pending(&w).await;
    assert_eq!(run_status(&w, id).await, "completed");
    assert_eq!(w.llm.requests().len(), 4);
    // 15 + 146_005 for the two loop calls, 25 for the summariser, 35 for the last loop call.
    assert_eq!(root_spent_tokens(&w).await, 15 + 146_005 + 25 + 35);
}

#[tokio::test]
async fn the_final_report_call_is_counted_on_the_root() {
    let w = world_opts(Opts {
        events: vec![call_with_usage("t1", 10), text_with_usage("REPORT", 7)],
        ..Opts::default()
    })
    .await;
    sqlx::query("UPDATE agent_profile SET max_iterations = 1 WHERE name = 'general'")
        .execute(&w.pool)
        .await
        .unwrap();
    set_budget(&w, Some(10_000_000), None, 0).await;
    child(&w, "scan").await;
    run_pending(&w).await;
    assert_eq!(w.llm.requests().len(), 2, "the loop call and the report");
    // 15 for the loop call, 12 for the report.
    assert_eq!(root_spent_tokens(&w).await, 15 + 12);
}

#[tokio::test]
async fn an_unbudgeted_run_is_never_checked() {
    let w = world_opts(Opts {
        events: vec![call_with_usage("t1", 10), reply("REPORT")],
        ..Opts::default()
    })
    .await;
    // The parent has no budget: the run has no root and finishes untouched (the helper's own tests prove it never reads the store).
    let id = child(&w, "scan").await;
    run_pending(&w).await;
    assert_eq!(run_status(&w, id).await, "completed");
    assert_eq!(w.llm.requests().len(), 2);
    let spent: i64 = sqlx::query_scalar("SELECT spent_tokens FROM task WHERE id = $1")
        .bind(w.parent.id.0)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(spent, 0);
}

#[tokio::test]
async fn a_budgeted_run_fails_closed_on_a_store_error() {
    let w = world_opts(Opts {
        events: vec![call_with_usage("t1", 10), reply("NEVER")],
        hold_from: 1,
        ..Opts::default()
    })
    .await;
    set_budget(&w, Some(1_000_000), None, 0).await;
    let id = child(&w, "scan").await;
    let breaker = async {
        w.gate.wait_entered(1).await;
        // The first check has passed; the root row is gone for the next one (its children are kept by dropping the cascade first).
        sqlx::query("ALTER TABLE task DROP CONSTRAINT task_parent_task_id_fkey")
            .execute(&w.pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM task WHERE id = $1")
            .bind(w.parent.id.0)
            .execute(&w.pool)
            .await
            .unwrap();
        w.gate.release();
    };
    tokio::join!(run_pending(&w), breaker);
    assert_eq!(w.llm.requests().len(), 1);
    assert_failed_with(&w, id, UNAVAILABLE_TEXT).await;
}

#[tokio::test]
async fn the_user_budget_check_still_runs_first_and_still_fails_open() {
    use kubeclaw_store::usage::{BudgetSubject, Metric, Period};
    // First: a user budget that the first call uses up, with the task ceiling also reached: the user text wins.
    let w = world_opts(Opts {
        events: vec![call_with_usage("t1", 10), reply("NEVER")],
        ..Opts::default()
    })
    .await;
    set_budget(&w, Some(10), None, 0).await;
    kubeclaw_store::usage::put_budget(
        &w.pool,
        &BudgetSubject::User("alice".into()),
        Metric::Tokens,
        Period::Day,
        10,
    )
    .await
    .unwrap();
    let id = child(&w, "scan").await;
    run_pending(&w).await;
    let text = run_text(&w, id).await;
    assert!(
        text.starts_with("usage budget reached (user alice, day)"),
        "{text}"
    );

    // Second: the user budget table is gone (that read fails open); the task ceiling still refuses.
    let w = world_opts(Opts {
        events: vec![call_with_usage("t1", 10), reply("NEVER")],
        ..Opts::default()
    })
    .await;
    set_budget(&w, Some(10), None, 0).await;
    sqlx::query("DROP TABLE usage_budget")
        .execute(&w.pool)
        .await
        .unwrap();
    let id = child(&w, "scan").await;
    run_pending(&w).await;
    assert_failed_with(&w, id, TOKENS_TEXT).await;
}

#[tokio::test]
async fn the_run_view_does_not_show_the_budget() {
    let (w, h) = http_world().await;
    set_budget(&w, Some(1_000_000), None, 5).await;
    let id = child(&w, "scan").await;
    let (status, _, v) = get_run(&w, &h, &run_path(id)).await;
    assert_eq!(status, 200, "{v}");
    let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    assert!(
        !keys.is_empty()
            && !keys
                .iter()
                .any(|k| k.contains("budget") || k.contains("spent")),
        "{keys:?}"
    );
}

#[tokio::test]
async fn a_counter_write_after_an_erase_lands_on_the_kept_row_and_after_a_delete_matches_no_row() {
    let w = world_opts(Opts {
        events: vec![reply("x")],
        ..Opts::default()
    })
    .await;
    set_budget(&w, Some(1_000_000), None, 0).await;
    let root = w.parent.id.0;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.alice.0)
        .execute(&w.pool)
        .await
        .unwrap();
    kubeclaw_store::principal_erase::erase_principal_rows(&w.pool, w.alice.0, w.alice, "admin")
        .await
        .unwrap();
    // The row survives the erase (cancelled), so a late counter write lands without error and the admin view still reads.
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM task WHERE id = $1")
        .bind(root)
        .fetch_optional(&w.pool)
        .await
        .unwrap();
    assert_eq!(status.as_deref(), Some("cancelled"));
    assert_eq!(
        kubeclaw_store::task_budget::add_spend(&w.pool, root, 15, 4)
            .await
            .unwrap(),
        1
    );
    let spend = kubeclaw_store::task_budget::read_spend(&w.pool, root)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((spend.spent_tokens, spend.spent_cost_microusd), (15, 4));
    kubeclaw_store::seed_admin(&w.pool, "root", "pw-root-admin-1")
        .await
        .unwrap();
    let addr = common::spawn_admin_server(w.pool.clone()).await;
    let tok = common::http_login(addr, "root", "pw-root-admin-1").await;
    let v: serde_json::Value = reqwest::Client::new()
        .get(format!("http://{addr}/admin/tasks/{root}"))
        .bearer_auth(tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["spent"], json!({"tokens": 15, "cost_microusd": 4}), "{v}");
    // A user delete cascades the row: a counter write then affects zero rows and is not an error.
    sqlx::query(r#"DELETE FROM "user" WHERE id = $1"#)
        .bind(w.alice.0)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        kubeclaw_store::task_budget::add_spend(&w.pool, root, 1, 1)
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn usage_retention_does_not_lower_the_counter() {
    let w = world_opts(Opts {
        events: vec![call_with_usage("t1", 10), reply("done")],
        ..Opts::default()
    })
    .await;
    set_budget(&w, Some(1_000_000), None, 0).await;
    child(&w, "scan").await;
    run_pending(&w).await;
    let before = kubeclaw_store::task_budget::read_spend(&w.pool, w.parent.id.0)
        .await
        .unwrap()
        .unwrap();
    assert!(
        before.spent_tokens >= 15,
        "positive control: the run's calls were counted ({before:?})"
    );
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM llm_usage")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert!(rows > 0, "positive control: the ledger has rows to prune");
    sqlx::query("UPDATE llm_usage SET created_at = now() - interval '3 days'")
        .execute(&w.pool)
        .await
        .unwrap();
    let pruned = kubeclaw_store::retention::prune_usage_batch(
        &w.pool,
        std::time::Duration::from_secs(86_400),
        1000,
    )
    .await
    .unwrap();
    assert!(pruned > 0, "the prune removed ledger rows");
    let after = kubeclaw_store::task_budget::read_spend(&w.pool, w.parent.id.0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after, before);
}

#[tokio::test]
async fn a_task_created_inside_a_tree_has_its_own_budget() {
    let w = world_opts(Opts {
        events: vec![reply("x")],
        ..Opts::default()
    })
    .await;
    set_budget(&w, Some(1_000_000), Some(77), 0).await;
    let own = kubeclaw_store::registry::TaskBudgetDecl::effective(
        Some(&kubeclaw_store::registry::TaskBudgetDecl {
            tokens: Some(500),
            cost_microusd: None,
        }),
        None,
    );
    let conv = w.conv;
    let made = match task::create_task(
        &w.pool,
        &task::NewTask {
            scope_from: Some(w.parent.id.0),
            budget: own,
            max_running_per_principal: task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
            source: "capability",
            id: None,
            global_cap: None,
            capability: "echo",
            external_id: "inner",
            principal: w.alice,
            channel_instance: "chan-1",
            conversation_ref: "c1",
            conversation_id: conv.0,
            origin_turn_id: "turn-0",
            description: "inner",
            deadline_seconds: 3600,
            refuse: None,
            origin_tool: None,
            parent: None,
        },
    )
    .await
    .unwrap()
    {
        task::CreateOutcome::Created(r) => r,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        (made.budget_tokens, made.budget_cost_microusd),
        (Some(500), None),
        "its own ceilings, not the parent's"
    );
    let parent = kubeclaw_store::task_budget::read_spend(&w.pool, w.parent.id.0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (parent.budget_tokens, parent.budget_cost_microusd),
        (Some(1_000_000), Some(77)),
        "the parent is unchanged"
    );
}
