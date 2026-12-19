//! G5b final fix B: a batch of due task results never holds more than ONE result in memory. The queue read is
//! metadata only and the content is fetched per row, at injection. This is the ONLY test of its binary because it
//! observes a process-wide counter (`RESULT_CONTENT_LOADS`) that parallel tests would disturb.
mod common;

use common::*;
use kubeclaw_coordinator::task::delivery::{deliver_pending, DeliveryOutcome};
use kubeclaw_coordinator::turn::control::SlotKey;
use kubeclaw_coordinator::FakeCapability;
use kubeclaw_store::task::{self, DeliveryStatus, RESULT_CONTENT_LOADS};
use serde_json::json;
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

#[tokio::test]
async fn a_batch_of_large_results_loads_only_the_injected_rows_content() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    // A gated LLM keeps the started follow-up (and so the conversation slot) parked until the test releases it:
    // the other three rows are deferred deterministically, whatever the host load.
    let (llm, mut llm_started, release) = gated();
    let sink = Arc::new(RecordingSink::default());
    let deps = Arc::new(rich_deps(
        pool.clone(),
        llm,
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        sink,
    ));
    // Four due rows of the SAME conversation, each with an 8 MiB result: one slot, so one starts, three defer.
    let big = |c: &str| json!([{"type": "text", "text": c.repeat(8 * 1024 * 1024)}]);
    let mut ids = Vec::new();
    for (i, c) in ["a", "b", "c", "d"].iter().enumerate() {
        let r = completed_task(&pool, t.principal, "c1", &format!("big-{i}"), big(c), false).await;
        ids.push(r.id);
    }
    // The queue read itself carries no content (4 x 8 MiB would otherwise be in memory).
    let due = task::pending_deliveries(&pool, 20, None).await.unwrap();
    assert_eq!(due.len(), 4);
    assert!(due.iter().all(|r| r.result_content.is_none()));

    let before = RESULT_CONTENT_LOADS.load(Ordering::Relaxed);
    let outcomes = deliver_pending(&deps, chrono::Utc::now()).await.unwrap();
    let started = outcomes
        .iter()
        .filter(|(_, o)| *o == DeliveryOutcome::Started)
        .count();
    let deferred = outcomes
        .iter()
        .filter(|(_, o)| *o == DeliveryOutcome::Deferred)
        .count();
    assert_eq!((started, deferred), (1, 3), "{outcomes:?}");
    // The started follow-up reaches the (gated) model: its content was loaded, the injection is built.
    tokio::time::timeout(Duration::from_secs(60), llm_started.recv())
        .await
        .expect("the follow-up reaches the model")
        .unwrap();
    assert_eq!(
        RESULT_CONTENT_LOADS.load(Ordering::Relaxed) - before,
        1,
        "only the injected row's content was fetched; the three deferred rows' never"
    );
    release.add_permits(1);
    tokio::time::timeout(
        Duration::from_secs(60),
        deps.turn_control.wait_idle(&SlotKey::new("chan-1", "c1")),
    )
    .await
    .expect("the follow-up finishes");
    // The injected one is delivered (content dropped); the deferred three are still pending with their content.
    let mut delivered = 0;
    for id in ids {
        let r = task::get_task(&pool, id).await.unwrap().unwrap();
        if r.delivery == DeliveryStatus::Delivered {
            delivered += 1;
            assert!(r.result_content.is_none());
        } else {
            assert_eq!(r.delivery, DeliveryStatus::Pending);
            assert!(
                r.result_content.is_some(),
                "a deferred row keeps its result"
            );
        }
    }
    assert_eq!(delivered, 1);
}
