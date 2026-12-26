//! The outcome counter of capability task-ended notices (docs/specs/2026-12-26-v2-guard-coverage.md GC19). One test in this
//! process, so the process-wide counters have exact deltas.
mod common;

use common::*;
use kubeclaw_coordinator::llm::FakeLlm;
use kubeclaw_coordinator::task::cap_notice::NOTICES;
use kubeclaw_coordinator::task::task_tick_and_wait;
use kubeclaw_coordinator::FakeCapability;
use kubeclaw_store::task;
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;

/// The counters are process-wide: the tests of this binary run one at a time.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn value(outcome: &str) -> u64 {
    NOTICES.with(&[outcome]).get()
}

#[tokio::test]
async fn a_scripted_scenario_moves_each_outcome_by_its_exact_count() {
    let _serial = SERIAL.lock().await;
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    let cap = Arc::new(FakeCapability::new(vec![], HashMap::new()));
    let deps = Arc::new(rich_deps(
        pool.clone(),
        Arc::new(FakeLlm::scripted(vec![])),
        cap.clone(),
        Arc::new(RecordingSink::default()),
    ));
    let names = ["delivered", "retried", "expired", "skipped"];
    let before: Vec<u64> = names.iter().map(|n| value(n)).collect();
    let tick = || async { task_tick_and_wait(&deps).await };
    let cancelled = |ext: &'static str| {
        let (pool, p) = (pool.clone(), t.principal);
        async move { create_task_row(&pool, p, "chan-1", "c1", "echo", ext, Some("quota")).await }
    };

    // Two failed attempts of one row.
    cap.set_notices_failing(true);
    let flaky = cancelled("flaky").await;
    tick().await;
    sqlx::query("UPDATE task SET cap_notify_next_at = now() - interval '1 second' WHERE id = $1")
        .bind(flaky.id.0)
        .execute(&pool)
        .await
        .unwrap();
    tick().await;
    cap.set_notices_failing(false);

    // One delivery, one expiry and two skips (the flaky row is not due again for a while).
    cancelled("delivered").await;
    let old = cancelled("old").await;
    sqlx::query("UPDATE task SET ended_at = now() - interval '25 hours' WHERE id = $1")
        .bind(old.id.0)
        .execute(&pool)
        .await
        .unwrap();
    for (ext, by) in [
        ("erased-a", "system:principal_erased"),
        ("erased-b", "self:someone"),
    ] {
        let r = cancelled(ext).await;
        sqlx::query("UPDATE task SET cancelled_by = $2 WHERE id = $1")
            .bind(r.id.0)
            .bind(by)
            .execute(&pool)
            .await
            .unwrap();
    }
    tick().await;

    let after: Vec<u64> = names.iter().map(|n| value(n)).collect();
    let delta: Vec<u64> = after.iter().zip(&before).map(|(a, b)| a - b).collect();
    assert_eq!(
        delta,
        vec![1, 2, 1, 2],
        "delivered, retried, expired, skipped"
    );
    let flaky = task::get_task(&pool, flaky.id).await.unwrap().unwrap();
    assert!(flaky.cap_notified_at.is_none());

    let text = kubeclaw_coordinator::metrics::render_all();
    for n in names {
        assert!(
            text.contains(&format!(
                "kubeclaw_capability_cancel_notices_total{{outcome=\"{n}\"}} "
            )),
            "{n}: {text}"
        );
    }
}

/// A row another replica (or the expiry) closes while a call is in flight is counted by whoever closed it, not again here.
#[tokio::test]
async fn a_row_closed_during_the_call_is_not_counted_again() {
    let _serial = SERIAL.lock().await;
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    let cap = Arc::new(FakeCapability::new(vec![], HashMap::new()));
    let deps = Arc::new(rich_deps(
        pool.clone(),
        Arc::new(FakeLlm::scripted(vec![])),
        cap.clone(),
        Arc::new(RecordingSink::default()),
    ));
    let hook_pool = pool.clone();
    cap.set_notice_hook(Some(Arc::new(move || {
        let pool = hook_pool.clone();
        Box::pin(async move {
            sqlx::query("UPDATE task SET cap_notified_at = now() WHERE cap_notified_at IS NULL")
                .execute(&pool)
                .await
                .unwrap();
        })
    })));
    let before = (value("delivered"), value("retried"));
    // The call fails after the row was closed: nothing is rescheduled, nothing is counted.
    cap.set_notices_failing(true);
    create_task_row(
        &pool,
        t.principal,
        "chan-1",
        "c1",
        "echo",
        "late-fail",
        Some("quota"),
    )
    .await;
    task_tick_and_wait(&deps).await;
    // The call succeeds after the row was closed: the closer counted it, this call does not.
    cap.set_notices_failing(false);
    create_task_row(
        &pool,
        t.principal,
        "chan-1",
        "c1",
        "echo",
        "late-ok",
        Some("quota"),
    )
    .await;
    task_tick_and_wait(&deps).await;
    assert_eq!(cap.task_notices().len(), 2);
    assert_eq!((value("delivered"), value("retried")), before);
}
