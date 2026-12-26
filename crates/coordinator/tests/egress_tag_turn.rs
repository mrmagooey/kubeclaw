//! E2 (docs/specs/2026-12-09-v2-egress-visibility.md V8, V9): a FAILED registry Job is tagged with the egress broker's refusals for it.
//! A real `run_turn` over Postgres with `FakeLlm` and `FakeJobRunner`; the broker's events are ingested into `egress_event` by a task that
//! waits for the Job's id to be known (the turn registers its workload before the Job runs), like the real broker reporting a moment late.
mod common;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{
    grant_both, insert_channel, insert_tool, insert_user, result_block, rich_deps, seed_capability,
    tool_call, RecordingSink,
};
use kubeclaw_coordinator::activity::access::Reader;
use kubeclaw_coordinator::activity::event::EventBody;
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::task::background;
use kubeclaw_coordinator::{run_turn, FakeCapability, TurnDeps};
use kubeclaw_store::egress::{ingest, DeniedSummary, NewEvent};
use kubeclaw_store::PrincipalId;
use sqlx::PgPool;

const CHAN: &str = "chan-1";

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    deps: TurnDeps,
    runner: Arc<FakeJobRunner>,
    llm: Arc<FakeLlm>,
    principal: PrincipalId,
}

fn stderr_job() -> JobResult {
    JobResult::Error {
        exit_code: 7,
        stderr_tail: "fetch failed".into(),
    }
}

/// alice with the registry tool `http_get`, whose Job answers `result`. `declares` makes the tool declare egress (a credential).
async fn world(result: JobResult, declares: bool, grace: Duration) -> W {
    world_held(result, declares, grace, Duration::ZERO).await
}

/// As `world`, with the Job staying in flight `hold` before it answers.
async fn world_held(result: JobResult, declares: bool, grace: Duration, hold: Duration) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let principal = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    sqlx::query("UPDATE channel_instance SET output = $2 WHERE id = $1")
        .bind(CHAN)
        .bind(serde_json::json!({"activity_detail": true, "activity_members": false}))
        .execute(&pool)
        .await
        .unwrap();
    insert_tool(&pool, "http_get").await;
    if declares {
        sqlx::query("UPDATE tool_manifest SET credentials = '{cred-x}' WHERE name = 'http_get'")
            .execute(&pool)
            .await
            .unwrap();
        grant_both(&pool, &principal, CHAN, "credential:cred-x").await;
    }
    grant_both(&pool, &principal, CHAN, "tool:http_get").await;
    seed_capability(&pool, "mail", "http://mail.test/mcp", &[]).await;
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "http_get", serde_json::json!({"url": "x"})),
        vec![
            StreamEvent::TextDelta("end".into()),
            StreamEvent::End {
                stop_reason: "end_turn".into(),
            },
        ],
    ]));
    let runner = Arc::new(
        FakeJobRunner::new(HashMap::from([("http_get".to_string(), result)]))
            .with_hold("http_get", hold),
    );
    let cap = Arc::new(FakeCapability::new(vec![], HashMap::new()));
    let mut deps = rich_deps(
        pool.clone(),
        llm.clone(),
        cap,
        Arc::new(RecordingSink::default()),
    );
    deps.jobs = runner.clone();
    deps.egress_tag_grace = grace;
    W {
        pool,
        _g: g,
        deps,
        runner,
        llm,
        principal,
    }
}

/// Once the Job of `http_get` is known (its workload is registered), waits `after`, then ingests broker refusals for it.
fn emit(
    w: &W,
    after: Duration,
    events: &[(&'static str, &'static str)],
) -> tokio::task::JoinHandle<()> {
    let (pool, runner, principal) = (w.pool.clone(), w.runner.clone(), w.principal.0);
    let events = events.to_vec();
    tokio::spawn(async move {
        let give_up = Instant::now() + Duration::from_secs(20);
        let job = loop {
            if let Some((Some(job), _)) = runner.job_ids_for("http_get").first().copied() {
                break job;
            }
            assert!(Instant::now() < give_up, "the Job never ran");
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        tokio::time::sleep(after).await;
        let evs: Vec<NewEvent> = events
            .iter()
            .map(|(dest, reason)| NewEvent {
                source: "broker",
                entry: "web".into(),
                dest: (*dest).into(),
                reason: (*reason).into(),
                workload: Some(job.to_string()),
                principal: Some(principal),
                turn: None,
                at: chrono::Utc::now(),
                count: 2,
            })
            .collect();
        ingest(&pool, &evs).await.expect("ingest");
    })
}

async fn turn(w: &W) -> (String, Duration) {
    let ctx = common::turn_ctx(&w.pool, w.principal, CHAN, "thread-1").await;
    let id = ctx.turn_id.0.clone();
    let start = Instant::now();
    tokio::time::timeout(
        Duration::from_secs(30),
        run_turn(&w.deps, ctx, Some("hi".to_string()), Vec::new()),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn");
    (id, start.elapsed())
}

/// The text of the tool_result of `c1` in the model's second request.
fn model_saw(w: &W) -> String {
    let block = result_block(&w.llm.requests()[1], "c1");
    match block["content"].as_str() {
        Some(s) => s.to_string(),
        None => block["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

/// `(ok, egress_denied, result_text)` of the `tool.finished` of `c1`.
fn finished(w: &W, turn: &str) -> (bool, Option<DeniedSummary>, String) {
    let reader = Reader {
        principal: w.principal,
        admin: false,
        members: HashSet::new(),
    };
    let view = w
        .deps
        .turn_control
        .activity()
        .turn_view(&reader, turn)
        .expect("the owner sees the entry");
    view.events
        .iter()
        .find_map(|e| match &e.body {
            EventBody::ToolFinished {
                call_id,
                ok,
                egress_denied,
                detail,
                ..
            } if call_id == "c1" => Some((
                *ok,
                egress_denied.clone(),
                detail
                    .as_ref()
                    .map(|d| d.result_text.clone())
                    .unwrap_or_default(),
            )),
            _ => None,
        })
        .expect("a tool.finished for c1")
}

const TWO: [(&str, &str); 2] = [
    ("evil.example:443", "not_admitted"),
    ("api.example:443", "invalid_token"),
];

#[tokio::test]
async fn a_failed_job_with_broker_events_carries_egress_denied_and_the_note() {
    let w = world(stderr_job(), true, Duration::from_secs(5)).await;
    let h = emit(&w, Duration::from_millis(150), &TWO);
    let (id, _) = turn(&w).await;
    h.await.unwrap();
    let (ok, denied, text) = finished(&w, &id);
    assert!(!ok);
    let d = denied.expect("tagged");
    assert_eq!(d.count, 4);
    assert_eq!(d.items.len(), 2);
    let seen = model_saw(&w);
    let note = seen.lines().last().unwrap();
    assert!(
        note.starts_with("[network: outbound connections were refused (") && note.ends_with(")]"),
        "{seen}"
    );
    assert!(
        note.contains("destination not permitted for this tool")
            && note.contains("credential token rejected"),
        "{note}"
    );
    assert!(
        seen.contains("fetch failed") && !seen.contains("evil.example"),
        "{seen}"
    );
    assert!(
        text.contains("[network: outbound connections were refused ("),
        "{text}"
    );
}

#[tokio::test]
async fn a_successful_job_with_events_is_not_tagged() {
    let ok = JobResult::Ok(
        serde_json::json!({"content": [{"type": "text", "text": "fine"}], "isError": false}),
    );
    let w = world(ok, true, Duration::from_secs(5)).await;
    let h = emit(&w, Duration::ZERO, &TWO);
    let (id, _) = turn(&w).await;
    h.await.unwrap();
    let events: i64 = sqlx::query_scalar("SELECT count(*) FROM egress_event")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert!(events > 0);
    let (ok, denied, text) = finished(&w, &id);
    assert!(
        ok && denied.is_none() && !text.contains("[network:"),
        "{text}"
    );
    assert_eq!(model_saw(&w), "fine");
}

#[tokio::test]
async fn a_failed_job_without_events_waits_at_most_the_grace_and_is_untagged() {
    let grace = Duration::from_millis(1200);
    let w = world(stderr_job(), true, grace).await;
    let (id, took) = turn(&w).await;
    assert!(took >= grace, "the call waited the grace: {took:?}");
    assert!(
        took < grace + Duration::from_secs(1),
        "and no longer: {took:?}"
    );
    let (ok, denied, text) = finished(&w, &id);
    assert!(
        !ok && denied.is_none() && !text.contains("[network:"),
        "{text}"
    );
    assert!(!model_saw(&w).contains("[network:"));
    assert!(model_saw(&w).contains("fetch failed"));
}

#[tokio::test]
async fn a_timed_out_job_queries_once_without_waiting() {
    let grace = Duration::from_secs(4);
    let w = world(JobResult::Timeout, true, grace).await;
    let h = emit(&w, Duration::from_millis(500), &TWO);
    let (id, took) = turn(&w).await;
    h.await.unwrap();
    assert!(took < grace, "a timed-out Job does not wait: {took:?}");
    let (_, denied, text) = finished(&w, &id);
    assert!(denied.is_none() && !text.contains("[network:"), "{text}");
}

#[tokio::test]
async fn a_tool_without_declared_egress_does_not_wait() {
    let grace = Duration::from_secs(4);
    let w = world(stderr_job(), false, grace).await;
    let h = emit(&w, Duration::from_millis(500), &TWO);
    let (id, took) = turn(&w).await;
    h.await.unwrap();
    assert!(took < grace, "no declared egress, no wait: {took:?}");
    let (ok, denied, _) = finished(&w, &id);
    assert!(!ok && denied.is_none());
}

#[tokio::test]
async fn the_note_reaches_the_persisted_tool_result_and_the_tap_detail() {
    let w = world(stderr_job(), true, Duration::from_secs(5)).await;
    let h = emit(
        &w,
        Duration::from_millis(100),
        &[("evil.example:443", "deny_list")],
    );
    let (id, _) = turn(&w).await;
    h.await.unwrap();
    let note = "[network: outbound connections were refused (destination blocked by policy)]";
    let rows: Vec<String> =
        sqlx::query_scalar("SELECT content::text FROM message WHERE role = 'tool' ORDER BY id")
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert!(rows.join("\n").contains(note), "{rows:?}");
    let (_, denied, text) = finished(&w, &id);
    assert!(text.ends_with(note), "{text}");
    let d = denied.unwrap();
    assert_eq!(
        (
            d.count,
            d.items[0].reason.as_str(),
            d.items[0].source.as_str()
        ),
        (2, "deny_list", "broker")
    );
    assert_eq!(model_saw(&w).lines().last().unwrap(), note);
}

#[tokio::test]
async fn a_failed_background_task_result_carries_the_note() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let principal = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    let row = common::create_job_row(&pool, principal, CHAN, "c1", "slow", None).await;
    let ev = NewEvent {
        source: "broker",
        entry: "web".into(),
        dest: "evil.example:443".into(),
        reason: "dial_failed".into(),
        workload: Some(row.id.0.to_string()),
        principal: Some(principal.0),
        turn: None,
        at: chrono::Utc::now(),
        count: 1,
    };
    kubeclaw_store::egress::register_live_workload(
        &pool,
        &kubeclaw_store::egress::Workload {
            job_id: row.id.0,
            principal: principal.0,
            turn_id: None,
            call_id: None,
            tool: Some("slow".into()),
            task_id: Some(row.id.0),
            agent_run_id: None,
        },
    )
    .await
    .unwrap();
    ingest(&pool, &[ev]).await.unwrap();
    assert!(background::finish_with(&pool, &row, stderr_job(), &[]).await);
    let content: serde_json::Value =
        sqlx::query_scalar("SELECT result_content FROM task WHERE id = $1")
            .bind(row.id.0)
            .fetch_one(&pool)
            .await
            .unwrap();
    let text = content
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.ends_with("[network: outbound connections were refused (could not connect)]"),
        "{text}"
    );
}

#[tokio::test]
async fn a_timed_out_job_with_events_is_tagged_by_its_one_query_without_waiting() {
    let grace = Duration::from_secs(4);
    let w = world_held(JobResult::Timeout, true, grace, Duration::from_millis(800)).await;
    let h = emit(&w, Duration::ZERO, &TWO);
    let (id, took) = turn(&w).await;
    h.await.unwrap();
    assert!(took < grace, "no wait: {took:?}");
    let (ok, denied, text) = finished(&w, &id);
    assert!(
        !ok && denied.as_ref().is_some_and(|d| d.count == 4),
        "{ok} {denied:?} {text}"
    );
    assert!(
        text.contains("[network: outbound connections were refused ("),
        "{text}"
    );
}

/// E3: a CNI drop that the flow reader posts for the Job's id (over the real route, with the reader's token) tags the failed call exactly as a
/// broker refusal does, and the stored row is scoped to the job.
#[tokio::test]
async fn cni_event_with_a_job_workload_is_scoped_to_the_job_and_tags_the_failed_call() {
    use kubeclaw_broker::KeyRing;
    use kubeclaw_coordinator::gateway::exchange::ManualClock;
    use kubeclaw_coordinator::gateway::token_review::FakeTokenReviewer;
    use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
    use kubeclaw_coordinator::turn::live::LiveTurns;
    use kubeclaw_policy::SqlPolicyEngine;

    let w = world(stderr_job(), true, Duration::from_secs(5)).await;
    let state = Arc::new(
        GatewayState::try_new(
            w.pool.clone(),
            Arc::new(SqlPolicyEngine::new(w.pool.clone())),
            Some(KeyRing::generate("k1")),
            Arc::new(LiveTurns::default()),
            GatewayConfig::from_lookup(|_| None).unwrap(),
            "http://127.0.0.1:1",
        )
        .unwrap()
        .with_egress_clock(ManualClock::default().clock())
        .with_token_reviewer(FakeTokenReviewer::trusting())
        .with_flow_reader(
            kubeclaw_coordinator::config::parse_flow_reader_service_account(Some(
                "kubeclaw-flow/reader",
            ))
            .unwrap(),
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(state);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (runner, pool) = (w.runner.clone(), w.pool.clone());
    let reader = tokio::spawn(async move {
        let give_up = Instant::now() + Duration::from_secs(20);
        let job = loop {
            if let Some((Some(job), _)) = runner.job_ids_for("http_get").first().copied() {
                break job;
            }
            assert!(Instant::now() < give_up, "the Job never ran");
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        tokio::time::sleep(Duration::from_millis(150)).await;
        let token = common::sa_token(common::sa_claims("kubeclaw-flow", "reader", 600));
        let body = serde_json::json!({"source": "cni", "events": [
            {"entry": "cni", "dest": "10.244.0.28:9003", "reason": "network_policy", "workload": job.to_string(), "at": chrono::Utc::now().to_rfc3339(), "count": 2}
        ]});
        let resp = reqwest::Client::new()
            .post(format!("http://{addr}/v1/egress-events"))
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status().as_u16(),
            200,
            "{}",
            resp.text().await.unwrap()
        );
        let scope: String =
            sqlx::query_scalar("SELECT scope FROM egress_event WHERE source = 'cni'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(scope, format!("job:{job}"));
    });
    let (id, _) = turn(&w).await;
    reader.await.unwrap();
    let (ok, denied, text) = finished(&w, &id);
    assert!(!ok);
    let d = denied.expect("tagged");
    assert_eq!((d.count, d.items.len()), (2, 1));
    assert_eq!(
        (d.items[0].source.as_str(), d.items[0].reason.as_str()),
        ("cni", "network_policy")
    );
    let seen = model_saw(&w);
    assert!(
        seen.lines()
            .last()
            .unwrap()
            .contains("destination blocked by network policy"),
        "{seen}"
    );
    assert!(
        !seen.contains("10.244.0.28"),
        "a destination never reaches the model: {seen}"
    );
    assert!(
        text.contains("destination blocked by network policy"),
        "{text}"
    );
}
