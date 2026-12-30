//! A turn stopped at its round-trip limit ends with its own code and a fixed message naming the
//! background tasks it started that are still running.
mod common;

use common::*;
use kubeclaw_coordinator::llm::FakeLlm;
use kubeclaw_coordinator::turn::{
    round_trip_limit_message, MAX_TURN_ITERATIONS, TURN_ROUND_TRIP_LIMIT_CODE,
};
use kubeclaw_coordinator::{run_turn, CallResult, FakeCapability, TurnDeps};
use kubeclaw_store::task::{self, CreateOutcome, NewTask};
use serde_json::json;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    t: TaskWorld,
}

async fn world() -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    W { pool, _g: g, t }
}

fn fake(tools: &[(&str, Option<serde_json::Value>)], is_error: bool) -> Arc<FakeCapability> {
    let mut results = HashMap::new();
    for (name, _) in tools {
        results.insert(
            name.to_string(),
            CallResult {
                content: json!([{"type": "text", "text": "ok"}]),
                is_error,
                structured_content: None,
            },
        );
    }
    let mut f = FakeCapability::new(tools.iter().map(|(n, _)| tool(n)).collect(), results);
    for (name, meta) in tools {
        if let Some(m) = meta {
            f = f.with_meta(name, m.clone());
        }
    }
    Arc::new(f)
}

/// Seeds a task row of the given turn in `(chan-1, c1)`; `done` completes it.
async fn seed_task(w: &W, turn_id: &str, external_id: &str, done: bool) -> uuid::Uuid {
    let new = NewTask {
        scope_from: None,
        budget: None,
        max_running_per_principal: task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
        chain_depth: 0,
        source: "capability",
        id: None,
        global_cap: None,
        capability: "echo",
        external_id,
        principal: w.t.principal,
        channel_instance: "chan-1",
        conversation_ref: "c1",
        conversation_id: w.t.conv.0,
        origin_turn_id: turn_id,
        description: "seeded",
        deadline_seconds: 3600,
        refuse: None,
        origin_tool: None,
        parent: None,
    };
    let CreateOutcome::Created(row) = task::create_task(&w.pool, &new).await.unwrap() else {
        panic!("not created")
    };
    if done {
        task::complete_task(
            &w.pool,
            "capability",
            "echo",
            external_id,
            &json!([{"type": "text", "text": "x"}]),
            false,
            task::ResultFiltered::None,
        )
        .await
        .unwrap();
    }
    row.id.0
}

struct Ran {
    sink: Arc<RecordingSink>,
    llm: Arc<FakeLlm>,
}

/// Runs one turn whose model calls `calls[i % calls.len()]` for `MAX_TURN_ITERATIONS` rounds.
async fn run(w: &W, f: Arc<FakeCapability>, calls: &[&str]) -> Ran {
    let script: Vec<_> = (0..MAX_TURN_ITERATIONS)
        .map(|i| tool_call(&format!("call-{i}"), calls[i % calls.len()], json!({})))
        .collect();
    let llm = Arc::new(FakeLlm::scripted(script));
    let sink = Arc::new(RecordingSink::default());
    let deps: TurnDeps = rich_deps(w.pool.clone(), llm.clone(), f, sink.clone());
    let ctx = turn_ctx(&w.pool, w.t.principal, "chan-1", "c1").await;
    tokio::time::timeout(
        std::time::Duration::from_secs(60),
        run_turn(&deps, ctx, Some("go".into()), Vec::new()),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn itself must not error");
    Ran { sink, llm }
}

async fn task_ids(pool: &PgPool, external_ids: &[&str]) -> Vec<uuid::Uuid> {
    let mut out = Vec::new();
    for e in external_ids {
        out.push(
            sqlx::query_scalar("SELECT id FROM task WHERE external_id = $1")
                .bind(e)
                .fetch_one(pool)
                .await
                .unwrap(),
        );
    }
    out
}

fn assert_limit_end(r: &Ran, ids: &[uuid::Uuid]) {
    let end = r.sink.last_end();
    assert_eq!(end.code.as_deref(), Some(TURN_ROUND_TRIP_LIMIT_CODE));
    assert_eq!(
        end.error.as_deref(),
        Some(round_trip_limit_message(ids).as_str())
    );
    assert_eq!(r.sink.ends().len(), 1, "exactly one End");
}

#[tokio::test]
async fn a_turn_at_the_limit_with_no_task_ends_coded_with_the_no_task_text() {
    let w = world().await;
    let r = run(
        &w,
        fake(&[("slow_task", None)], false),
        &["echo__slow_task"],
    )
    .await;
    assert_limit_end(&r, &[]);
    assert_eq!(r.llm.requests().len(), MAX_TURN_ITERATIONS);
}

#[tokio::test]
async fn a_task_the_turn_started_is_named() {
    let w = world().await;
    let f = fake(
        &[("slow_task", Some(slow_task_meta("ext-1", 600, "scan")))],
        false,
    );
    let r = run(&w, f, &["echo__slow_task"]).await;
    let ids = task_ids(&w.pool, &["ext-1"]).await;
    assert_limit_end(&r, &ids);
}

#[tokio::test]
async fn two_tasks_are_named_in_creation_order() {
    let w = world().await;
    let f = fake(
        &[
            ("slow_a", Some(slow_task_meta("ext-a", 600, "a"))),
            ("slow_b", Some(slow_task_meta("ext-b", 600, "b"))),
        ],
        false,
    );
    let r = run(&w, f, &["echo__slow_a", "echo__slow_b"]).await;
    let ids = task_ids(&w.pool, &["ext-a", "ext-b"]).await;
    assert_limit_end(&r, &ids);
}

#[tokio::test]
async fn a_task_that_already_ended_is_not_named() {
    let w = world().await;
    let f = fake(&[("slow_task", None)], false);
    let r = run_seeded(&w, f, "echo__slow_task", "done-1", true).await;
    assert_limit_end(&r, &[]);
}

#[tokio::test]
async fn a_running_row_of_the_same_turn_from_an_earlier_execution_is_named() {
    let w = world().await;
    let f = fake(&[("slow_task", None)], false);
    let r = run_seeded(&w, f, "echo__slow_task", "earlier-1", false).await;
    let ids = task_ids(&w.pool, &["earlier-1"]).await;
    assert_limit_end(&r, &ids);
}

#[tokio::test]
async fn the_end_carries_the_turns_tool_failures() {
    let w = world().await;
    let r = run(&w, fake(&[("slow_task", None)], true), &["echo__slow_task"]).await;
    assert_limit_end(&r, &[]);
    assert!(
        !r.sink.last_end().rich.tool_failures.is_empty(),
        "the failures ride the coded End"
    );
}

/// Like `run`, with a task row of the turn itself seeded before the turn runs.
async fn run_seeded(
    w: &W,
    f: Arc<FakeCapability>,
    call: &str,
    external_id: &str,
    done: bool,
) -> Ran {
    let script: Vec<_> = (0..MAX_TURN_ITERATIONS)
        .map(|i| tool_call(&format!("call-{i}"), call, json!({})))
        .collect();
    let llm = Arc::new(FakeLlm::scripted(script));
    let sink = Arc::new(RecordingSink::default());
    let deps: TurnDeps = rich_deps(w.pool.clone(), llm.clone(), f, sink.clone());
    let ctx = turn_ctx(&w.pool, w.t.principal, "chan-1", "c1").await;
    let turn_id = ctx.turn_id.0.clone();
    seed_task(w, &turn_id, external_id, done).await;
    tokio::time::timeout(
        std::time::Duration::from_secs(60),
        run_turn(&deps, ctx, Some("go".into()), Vec::new()),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn itself must not error");
    Ran { sink, llm }
}
