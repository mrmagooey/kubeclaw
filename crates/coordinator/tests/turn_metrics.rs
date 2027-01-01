//! Runtime visibility V6: a real `run_turn` over Postgres with `FakeLlm` moves `kubeclaw_turns_total`, `kubeclaw_turn_seconds` and
//! `kubeclaw_llm_requests_total`, and a tool call moves `kubeclaw_tool_call_seconds`. The families are process-global, so everything is asserted on deltas, and the whole scenario is
//! ONE test: this file's process runs nothing else that finishes a turn.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{
    done, grant_both, insert_channel, insert_tool, insert_user, rich_deps, tool_call, turn_ctx,
    RecordingSink,
};
use kubeclaw_coordinator::jobs::JobResult;
use kubeclaw_coordinator::llm::FakeLlm;
use kubeclaw_coordinator::{run_turn, FakeCapability, FakeJobRunner};
use serde_json::json;

const CHAN: &str = "chan-1";

fn sample(series: &str) -> f64 {
    kubeclaw_coordinator::metrics::render_all()
        .lines()
        .find_map(|l| l.strip_prefix(series).and_then(|r| r.strip_prefix(' ')))
        .map_or(0.0, |v| v.parse().unwrap())
}

#[tokio::test]
async fn a_turn_counts_once_and_its_llm_request_is_counted() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    grant_both(&pool, &alice, CHAN, "capability:echo").await;
    // One scripted reply; the second turn finds the script exhausted, so its LLM request fails.
    let llm = Arc::new(FakeLlm::scripted(vec![done()]));
    let deps = rich_deps(
        pool.clone(),
        llm,
        Arc::new(FakeCapability::new(vec![], Default::default())),
        Arc::new(RecordingSink::default()),
    );

    let completed = "kubeclaw_turns_total{kind=\"inbound\",outcome=\"completed\"}";
    let failed = "kubeclaw_turns_total{kind=\"inbound\",outcome=\"failed\"}";
    let llm_ok = "kubeclaw_llm_requests_total{outcome=\"ok\",provider=\"fake\"}";
    let llm_transport = "kubeclaw_llm_requests_total{outcome=\"transport\",provider=\"fake\"}";
    let (c0, f0, ok0, tr0, n0) = (
        sample(completed),
        sample(failed),
        sample(llm_ok),
        sample(llm_transport),
        sample("kubeclaw_turn_seconds_count"),
    );

    let ctx = turn_ctx(&pool, alice, CHAN, "c1").await;
    tokio::time::timeout(
        Duration::from_secs(30),
        run_turn(&deps, ctx, Some("go".into()), Vec::new()),
    )
    .await
    .expect("the turn hung")
    .expect("turn ends");
    assert_eq!(sample(completed) - c0, 1.0);
    assert_eq!(sample(failed) - f0, 0.0);
    assert_eq!(sample(llm_ok) - ok0, 1.0);
    assert_eq!(sample("kubeclaw_turn_seconds_count") - n0, 1.0);
    assert!(sample("kubeclaw_llm_request_seconds_count{provider=\"fake\"}") >= 1.0);

    let ctx = turn_ctx(&pool, alice, CHAN, "c2").await;
    tokio::time::timeout(
        Duration::from_secs(30),
        run_turn(&deps, ctx, Some("again".into()), Vec::new()),
    )
    .await
    .expect("the turn hung")
    .expect("turn ends");
    assert_eq!(
        sample(completed) - c0,
        1.0,
        "the failed turn is not a completed one"
    );
    assert_eq!(sample(failed) - f0, 1.0);
    assert_eq!(
        sample(llm_transport) - tr0,
        1.0,
        "a fake error is classified as transport"
    );
    assert_eq!(sample("kubeclaw_turn_seconds_count") - n0, 2.0);

    // A turn that calls a registry tool: one `kubeclaw_tool_call_seconds` observation for it (source registry, no capability).
    insert_tool(&pool, "reg").await;
    grant_both(&pool, &alice, CHAN, "tool:reg").await;
    let tool_ok =
        "kubeclaw_tool_call_seconds_count{source=\"registry\",capability=\"\",outcome=\"ok\"}";
    let t0 = sample(tool_ok);
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("t1", "reg", json!({})),
        done(),
    ]));
    let mut d = rich_deps(
        pool.clone(),
        llm,
        Arc::new(FakeCapability::new(vec![], Default::default())),
        Arc::new(RecordingSink::default()),
    );
    let ok =
        JobResult::Ok(json!({"content": [{"type": "text", "text": "job-ok"}], "isError": false}));
    d.jobs = Arc::new(FakeJobRunner::new(
        [("reg".to_string(), ok)].into_iter().collect(),
    ));
    let ctx = turn_ctx(&pool, alice, CHAN, "c3").await;
    tokio::time::timeout(
        Duration::from_secs(30),
        run_turn(&d, ctx, Some("call".into()), Vec::new()),
    )
    .await
    .expect("the turn hung")
    .expect("turn ends");
    assert!(
        sample(tool_ok) - t0 >= 1.0,
        "the tool call was not observed"
    );
}
