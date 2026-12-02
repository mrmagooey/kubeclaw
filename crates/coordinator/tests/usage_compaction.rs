//! R1 (docs/specs/2026-12-02-v2-runtime-safety.md section 6): a turn compaction call that is cancelled mid-stream (the turn is
//! dropped by its deadline or an abort) still records the usage it measured, or counts as unmeasured when it measured nothing,
//! exactly once, like every other model-call site (`usage::RecordOnDrop`).
mod common;

use async_trait::async_trait;
use common::{insert_channel, insert_user, turn_ctx, RecordingSink};
use kubeclaw_coordinator::llm::{CompletionRequest, CompletionStream, LlmProvider, StreamEvent};
use kubeclaw_coordinator::turn::run_turn;
use kubeclaw_coordinator::usage::{self, ModelPrices, UsageSettings};
use kubeclaw_store::usage::Source;
use sqlx::Row as _;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

const CHAN: &str = "chan-a";
const MODEL: &str = "test-model";

/// The unmeasured counter is process-global: the two tests take this lock.
static COUNTERS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Call 1 answers with a 60_000 token prompt (over the compaction threshold of a 64_000 window on the next turn); call 2 is the
/// compaction call: it optionally reports usage, then never ends.
struct StallsInCompaction {
    calls: AtomicUsize,
    report_usage: bool,
}

#[async_trait]
impl LlmProvider for StallsInCompaction {
    async fn complete(&self, _req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        use futures::StreamExt as _;
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            return Ok(Box::pin(futures::stream::iter(vec![
                Ok(StreamEvent::TextDelta("ok".into())),
                Ok(StreamEvent::usage(60_000, None)),
                Ok(StreamEvent::End {
                    stop_reason: "end_turn".into(),
                }),
            ])));
        }
        let mut first = vec![Ok(StreamEvent::TextDelta("SUMMARY: part".into()))];
        if self.report_usage {
            first.push(Ok(StreamEvent::usage(500, Some(40))));
        }
        Ok(Box::pin(
            futures::stream::iter(first).chain(futures::stream::pending()),
        ))
    }
}

/// Runs turn one to completion, then turn two with a timeout that cancels it inside the compaction call.
async fn cancelled_compaction(
    report_usage: bool,
) -> (
    sqlx::PgPool,
    kubeclaw_test_support::Guard,
    Arc<StallsInCompaction>,
) {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    let llm = Arc::new(StallsInCompaction {
        calls: AtomicUsize::new(0),
        report_usage,
    });
    let mut deps = common::rich_deps(
        pool.clone(),
        llm.clone(),
        Arc::new(kubeclaw_coordinator::FakeCapability::new(
            vec![],
            HashMap::new(),
        )),
        Arc::new(RecordingSink::default()),
    );
    deps.usage = Arc::new(UsageSettings {
        prices: ModelPrices::parse("test-model=1,2,0.5,0.1").unwrap(),
        deployment_models: vec![],
    });
    deps.context_window_tokens = 64_000;
    let ctx = turn_ctx(&pool, alice, CHAN, "room").await;
    tokio::time::timeout(
        Duration::from_secs(30),
        run_turn(&deps, ctx, Some("one".into()), Vec::new()),
    )
    .await
    .unwrap()
    .unwrap();
    let ctx = turn_ctx(&pool, alice, CHAN, "room").await;
    let ran = tokio::time::timeout(
        Duration::from_millis(1500),
        run_turn(&deps, ctx, Some("two".into()), Vec::new()),
    )
    .await;
    assert!(
        ran.is_err(),
        "turn two stalled in its compaction call and was cancelled"
    );
    assert_eq!(
        llm.calls.load(Ordering::SeqCst),
        2,
        "turn one's call and the compaction call"
    );
    (pool, g, llm)
}

async fn compaction_rows(pool: &sqlx::PgPool) -> Vec<(i64, i64, String)> {
    sqlx::query(
        "SELECT input_tokens, output_tokens, model FROM llm_usage WHERE source = 'compaction'",
    )
    .fetch_all(pool)
    .await
    .unwrap()
    .iter()
    .map(|r| {
        (
            r.get("input_tokens"),
            r.get("output_tokens"),
            r.get("model"),
        )
    })
    .collect()
}

#[tokio::test]
async fn a_compaction_cancelled_after_its_usage_event_still_records_that_call_once() {
    let _l = COUNTERS.lock().await;
    let (pool, _g, _llm) = cancelled_compaction(true).await;
    let mut rows = compaction_rows(&pool).await;
    for _ in 0..100 {
        if !rows.is_empty() {
            break;
        }
        // the guard's record runs on its own task once the future is dropped
        tokio::time::sleep(Duration::from_millis(50)).await;
        rows = compaction_rows(&pool).await;
    }
    assert_eq!(rows, vec![(500, 40, MODEL.to_string())]);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        compaction_rows(&pool).await.len(),
        1,
        "recorded exactly once"
    );
}

#[tokio::test]
async fn a_compaction_cancelled_before_any_usage_event_counts_unmeasured() {
    let _l = COUNTERS.lock().await;
    let before = usage::unmeasured_total(Source::Compaction);
    let (pool, _g, _llm) = cancelled_compaction(false).await;
    assert!(
        compaction_rows(&pool).await.is_empty(),
        "nothing measured, no row"
    );
    assert_eq!(usage::unmeasured_total(Source::Compaction), before + 1);
}
