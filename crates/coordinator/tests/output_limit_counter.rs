//! `OUTPUT_LIMIT_TRUNCATIONS` (docs/specs/2026-10-29-v2-small-interface-items.md B6) is a process-global counter, so "incremented once per
//! truncated response" is only checkable in a test binary where no other test truncates. One test, on purpose.
mod common;

use std::sync::atomic::Ordering;
use std::sync::Arc;

use common::{insert_channel, insert_user, test_deps, turn_ctx, NoopSink};
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::turn::{run_turn, OUTPUT_LIMIT_TRUNCATIONS};

#[tokio::test]
async fn the_counter_increments_exactly_once_per_truncated_response_and_never_for_a_whole_one() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, "chan-1").await;
    let script = vec![
        vec![StreamEvent::TextDelta("whole".into()), StreamEvent::End { stop_reason: "end_turn".into() }],
        vec![StreamEvent::TextDelta("cut".into()), StreamEvent::End { stop_reason: "max_tokens".into() }],
    ];
    let mut deps = test_deps(pool.clone());
    deps.llm = Arc::new(FakeLlm::scripted(script));
    deps.outbound = Arc::new(NoopSink);
    assert_eq!(OUTPUT_LIMIT_TRUNCATIONS.load(Ordering::Relaxed), 0);
    run_turn(&deps, turn_ctx(&pool, alice, "chan-1", "c1").await, Some("one".into()), vec![]).await.unwrap();
    assert_eq!(OUTPUT_LIMIT_TRUNCATIONS.load(Ordering::Relaxed), 0, "a whole reply does not count (control)");
    run_turn(&deps, turn_ctx(&pool, alice, "chan-1", "c1").await, Some("two".into()), vec![]).await.unwrap();
    assert_eq!(OUTPUT_LIMIT_TRUNCATIONS.load(Ordering::Relaxed), 1);
}
