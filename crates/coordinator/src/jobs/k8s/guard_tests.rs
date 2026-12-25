//! The foreground cleanup guard ends the Job's registry row before it deletes the Job and the Secret, on every way out.

use super::background::background_tests::{
    global_log, inv, path_of, pod_json, pod_list, route_client, status_json, tool,
};
use super::pod_record::fake::FakeRegistry;
use super::*;
use crate::jobs::JobResult;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

type Events = Arc<Mutex<Vec<String>>>;

/// The registry and the apiserver write one shared event list: `end` for a registry write, `delete job` / `delete secret`
/// for the cleanup requests.
fn setup(
    job: u128,
    end_failures: u32,
    hang_pod: bool,
    job_status: u16,
) -> (
    K8sJobRunner,
    Arc<FakeRegistry>,
    Events,
    ToolManifestRow,
    ToolInvocation,
) {
    let events: Events = Arc::default();
    let registry = FakeRegistry::arc();
    *registry.end_failures.lock().unwrap() = end_failures;
    let log = events.clone();
    *registry.on_end.lock().unwrap() =
        Some(Box::new(move || log.lock().unwrap().push("end".into())));
    let log = events.clone();
    let lists = std::sync::atomic::AtomicUsize::new(0);
    let (client, _seen) = route_client(move |method, path, body| match (method, path_of(path)) {
        ("GET", p) if p.ends_with("/pods") => {
            let first = lists.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
            if first || hang_pod {
                // The recorder finds an addressed pod; a hanging attempt then keeps waiting on a pod that never runs.
                (200, pod_list(vec![pod_json("Pending", Value::Null)]))
            } else {
                (500, status_json(500))
            }
        }
        ("POST", p) if p.ends_with("/jobs") => {
            if job_status != 201 {
                return (job_status, status_json(job_status));
            }
            let mut j: Value = serde_json::from_slice(body).unwrap();
            j["metadata"]["uid"] = json!("job-uid-1");
            (201, j.to_string())
        }
        ("POST", p) if p.ends_with("/secrets") => (201, String::from_utf8_lossy(body).to_string()),
        ("DELETE", p) => {
            let what = if p.contains("/secrets/") {
                "delete secret"
            } else {
                "delete job"
            };
            log.lock().unwrap().push(what.into());
            (200, "{}".to_string())
        }
        _ => (500, status_json(500)),
    });
    let runner = K8sJobRunner::new(
        client,
        "kubeclaw".into(),
        KeyRing::generate("k1"),
        Catalog::default(),
        "10.96.0.53".into(),
        "kubeclaw-coordinator:test".into(),
    )
    .with_job_registry(registry.clone());
    let mut i = inv();
    i.job_id = Some(uuid::Uuid::from_u128(job));
    let mut t = tool();
    t.timeout_seconds = 1;
    (runner, registry, events, t, i)
}

fn principal() -> PrincipalId {
    PrincipalId(uuid::Uuid::new_v4())
}

/// Lets the guard's detached task run to completion (time is paused, so the one-second pauses cost nothing).
async fn settle() {
    tokio::time::sleep(Duration::from_secs(30)).await;
}

fn assert_end_first(events: &Events, registry: &FakeRegistry, job: u128) {
    assert_eq!(
        events.lock().unwrap().clone(),
        vec!["end", "delete job", "delete secret"],
        "the row ends before the Job and the Secret are deleted"
    );
    assert_eq!(
        registry.ended.lock().unwrap().clone(),
        vec![uuid::Uuid::from_u128(job)]
    );
}

#[tokio::test(start_paused = true)]
async fn foreground_guard_ends_the_row_before_the_delete() {
    let (r, registry, events, t, i) = setup(0xe1, 0, false, 201);
    // The attempt returns normally (the pod list fails after the recorder's).
    let out = r
        .attempt(&t, &i, &principal(), &[], None, None)
        .await
        .unwrap();
    assert!(matches!(out, JobResult::Error { .. }), "{out:?}");
    settle().await;
    assert_end_first(&events, &registry, 0xe1);
}

#[tokio::test(start_paused = true)]
async fn the_guard_ends_the_row_when_the_attempt_times_out() {
    let (r, registry, events, t, i) = setup(0xe2, 0, true, 201);
    let out = r.run(&t, &i, &principal(), &[], None, None).await.unwrap();
    assert_eq!(out, JobResult::Timeout);
    settle().await;
    assert_end_first(&events, &registry, 0xe2);
}

#[tokio::test(start_paused = true)]
async fn the_guard_ends_the_row_when_the_future_is_dropped() {
    let (r, registry, events, t, i) = setup(0xe3, 0, true, 201);
    let waited = timeout(
        Duration::from_millis(500),
        r.attempt(&t, &i, &principal(), &[], None, None),
    )
    .await;
    assert!(waited.is_err(), "the attempt was still waiting for the pod");
    settle().await;
    assert_end_first(&events, &registry, 0xe3);
}

#[tokio::test(start_paused = true)]
async fn the_guard_ends_the_row_when_the_turn_is_cancelled() {
    let (r, registry, events, t, i) = setup(0xe4, 0, true, 201);
    let handle =
        tokio::spawn(async move { r.attempt(&t, &i, &principal(), &[], None, None).await });
    tokio::time::sleep(Duration::from_secs(1)).await;
    handle.abort();
    assert!(handle.await.unwrap_err().is_cancelled());
    settle().await;
    assert_end_first(&events, &registry, 0xe4);
}

#[tokio::test(start_paused = true)]
async fn the_end_write_failing_three_times_still_deletes_the_job() {
    let log = global_log();
    let (r, registry, events, t, i) = setup(0xe5, 3, false, 201);
    r.attempt(&t, &i, &principal(), &[], None, None)
        .await
        .unwrap();
    settle().await;
    assert_eq!(
        events.lock().unwrap().clone(),
        vec!["end", "end", "end", "delete job", "delete secret"],
        "three attempts, then the deletes"
    );
    let calls = registry.end_calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[1] - calls[0], Duration::from_secs(1));
    assert_eq!(calls[2] - calls[1], Duration::from_secs(1));
    assert!(registry.ended.lock().unwrap().is_empty());
    let text = String::from_utf8_lossy(&log.0.lock().unwrap()).to_string();
    let job = uuid::Uuid::from_u128(0xe5).to_string();
    assert!(
        text.lines().any(|l| l.contains("WARN")
            && l.contains(&job)
            && l.contains(
                "ending a job's registry row failed after 3 attempts; the sweep ends it"
            )),
        "the warning names the job: {text}"
    );
}

#[tokio::test(start_paused = true)]
async fn the_end_write_succeeding_on_the_second_attempt_ends_once_and_deletes() {
    let (r, registry, events, t, i) = setup(0xe6, 1, false, 201);
    r.attempt(&t, &i, &principal(), &[], None, None)
        .await
        .unwrap();
    settle().await;
    assert_eq!(
        events.lock().unwrap().clone(),
        vec!["end", "end", "delete job", "delete secret"]
    );
    assert_eq!(registry.ended.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_reused_job_id_conflict_leaves_the_earlier_jobs_row_alone() {
    let (r, registry, events, t, i) = setup(0xe7, 0, false, 409);
    r.attempt(&t, &i, &principal(), &[], None, None)
        .await
        .unwrap();
    settle().await;
    assert!(
        events.lock().unwrap().is_empty(),
        "nothing ended or deleted: {:?}",
        events.lock().unwrap()
    );
    assert!(registry.ended.lock().unwrap().is_empty());
}
