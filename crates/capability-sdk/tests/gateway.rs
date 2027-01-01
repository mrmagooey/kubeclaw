//! The `gateway` feature against a local fake gateway (axum on 127.0.0.1:0) that records every request.
#![cfg(feature = "gateway")]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use kubeclaw_capability_sdk::{
    AgentRuns, GatewayError, LastApproval, ListRuns, ListTasks, Notice, NoticeStatus, Notices,
    StartRun, TaskDelegation, Tasks, MAX_GATEWAY_BODY_BYTES,
};
use serde_json::{json, Value};

#[derive(Clone, Debug)]
struct Rec {
    method: String,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Rec {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }
}

#[derive(Clone)]
struct Reply {
    status: u16,
    body: String,
    headers: Vec<(&'static str, String)>,
    delay: Duration,
}

fn reply(status: u16, body: Value) -> Reply {
    Reply {
        status,
        body: body.to_string(),
        headers: vec![("content-type", "application/json".into())],
        delay: Duration::ZERO,
    }
}

fn err(status: u16, message: &str) -> Reply {
    reply(status, json!({"error": {"type": "x", "message": message}}))
}

#[derive(Default)]
struct Fake {
    recs: Mutex<Vec<Rec>>,
    replies: Mutex<VecDeque<Reply>>,
    default: Mutex<Option<Reply>>,
}

impl Fake {
    fn recs(&self) -> Vec<Rec> {
        self.recs.lock().unwrap().clone()
    }
    fn push(&self, r: Reply) {
        self.replies.lock().unwrap().push_back(r);
    }
    fn set_default(&self, r: Reply) {
        *self.default.lock().unwrap() = Some(r);
    }
    fn mints(&self) -> usize {
        self.recs()
            .iter()
            .filter(|r| r.path.ends_with("/delegation"))
            .count()
    }
}

async fn handle(State(f): State<Arc<Fake>>, req: Request<Body>) -> Response {
    let (parts, body) = req.into_parts();
    let body = to_bytes(body, usize::MAX).await.unwrap().to_vec();
    f.recs.lock().unwrap().push(Rec {
        method: parts.method.to_string(),
        path: parts.uri.path().to_string(),
        query: parts.uri.query().unwrap_or("").to_string(),
        headers: parts
            .headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string()))
            .collect(),
        body,
    });
    let next = f.replies.lock().unwrap().pop_front();
    let r = next
        .or_else(|| f.default.lock().unwrap().clone())
        .unwrap_or_else(|| err(500, "internal: no reply queued"));
    if !r.delay.is_zero() {
        tokio::time::sleep(r.delay).await;
    }
    let mut b = Response::builder().status(StatusCode::from_u16(r.status).unwrap());
    for (k, v) in r.headers {
        b = b.header(k, v);
    }
    b.body(Body::from(r.body)).unwrap().into_response()
}

async fn serve() -> (Arc<Fake>, String) {
    let fake = Arc::new(Fake::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().fallback(handle).with_state(fake.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (fake, url)
}

/// No idle connections: with paused time an idle-pool timer must not move the clock under the tests.
fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .build()
        .unwrap()
}

fn minted(token: &str, ttl: u64) -> Reply {
    reply(
        200,
        json!({"delegation": token, "expires_in_seconds": ttl, "deadline_at": "2026-12-22T10:00:00+00:00"}),
    )
}

fn run_json(id: &str, status: &str, terminal: bool) -> Value {
    json!({
        "id": id, "status": status, "terminal": terminal, "profile": "researcher", "is_error": null,
        "created_at": "2026-12-22T09:00:00Z", "started_at": null, "ended_at": null, "deadline_at": null,
        "parent_task": {"id": "t-1", "external_id": "job-1"}, "started_via": "capability:demo",
        "iterations": 0, "tool_calls": 0, "model_calls": 0, "input_tokens": 0, "output_tokens": 0,
        "result": null, "result_source": null
    })
}

async fn delegation(fake: &Fake, url: &str) -> TaskDelegation {
    fake.set_default(minted("d-1", 900));
    TaskDelegation::new(http(), url, "svc-1", "job-1")
}

#[tokio::test]
async fn delegation_is_cached_then_refreshed_under_threshold() {
    let (fake, url) = serve().await;
    let d = TaskDelegation::new(http(), &url, "svc-1", "job-1");
    fake.push(minted("d-1", 600));
    fake.push(minted("d-2", 600));
    tokio::time::pause();
    assert_eq!(d.token().await.unwrap(), "d-1");
    assert_eq!(
        d.deadline_at().as_deref(),
        Some("2026-12-22T10:00:00+00:00")
    );
    // 121 s left of 600: the threshold is max(60 s, 120 s) = 120 s, so no refresh.
    tokio::time::advance(Duration::from_secs(479)).await;
    assert_eq!(d.token().await.unwrap(), "d-1");
    assert_eq!(fake.mints(), 1);
    // 119 s left: refresh.
    tokio::time::advance(Duration::from_secs(2)).await;
    assert_eq!(d.token().await.unwrap(), "d-2");
    assert_eq!(fake.mints(), 2);
    let r = &fake.recs()[0];
    assert_eq!(r.method, "POST");
    assert_eq!(r.path, "/v1/tasks/job-1/delegation");
    assert_eq!(r.header("x-kubeclaw-delegation"), Some("svc-1"));
    assert!(r.body.is_empty());
}

#[tokio::test]
async fn short_lifetime_uses_the_sixty_second_floor() {
    let (fake, url) = serve().await;
    let d = TaskDelegation::new(http(), &url, "svc-1", "job-1");
    fake.push(minted("d-1", 100));
    fake.push(minted("d-2", 100));
    tokio::time::pause();
    d.token().await.unwrap();
    // 61 s left of 100: the floor is 60 s (20% is 20 s): no refresh.
    tokio::time::advance(Duration::from_secs(39)).await;
    assert_eq!(d.token().await.unwrap(), "d-1");
    assert_eq!(fake.mints(), 1);
    // 59 s left: refresh.
    tokio::time::advance(Duration::from_secs(2)).await;
    assert_eq!(d.token().await.unwrap(), "d-2");
    assert_eq!(fake.mints(), 2);
}

#[tokio::test]
async fn a_delegation_of_sixty_seconds_or_less_is_minted_on_every_call() {
    let (fake, url) = serve().await;
    let d = TaskDelegation::new(http(), &url, "svc-1", "job-1");
    fake.push(minted("d-1", 30));
    fake.push(minted("d-2", 30));
    assert_eq!(d.token().await.unwrap(), "d-1");
    assert_eq!(d.token().await.unwrap(), "d-2");
    assert_eq!(fake.mints(), 2);
}

#[tokio::test]
async fn concurrent_token_calls_refresh_once() {
    let (fake, url) = serve().await;
    let mut slow = minted("d-1", 900);
    slow.delay = Duration::from_millis(150);
    fake.push(slow);
    let d = Arc::new(TaskDelegation::new(http(), &url, "svc-1", "job-1"));
    let tasks: Vec<_> = (0..16)
        .map(|_| {
            let d = d.clone();
            tokio::spawn(async move { d.token().await.unwrap() })
        })
        .collect();
    for t in tasks {
        assert_eq!(t.await.unwrap(), "d-1");
    }
    assert_eq!(fake.mints(), 1);
}

#[tokio::test]
async fn task_ended_is_final_and_not_retried() {
    for (status, msg) in [
        (
            409,
            "task_not_running: the task is not running; do not retry",
        ),
        (
            401,
            "task_ended: the task this token was issued for has ended",
        ),
    ] {
        let (fake, url) = serve().await;
        let d = TaskDelegation::new(http(), &url, "svc-1", "job-1");
        fake.push(err(status, msg));
        assert!(matches!(d.token().await, Err(GatewayError::TaskEnded)));
        assert_eq!(fake.mints(), 1, "not retried");
        // Not cached: a later call asks again.
        fake.push(minted("d-9", 900));
        assert_eq!(d.token().await.unwrap(), "d-9");
        assert_eq!(fake.mints(), 2);
    }
}

#[tokio::test]
async fn set_service_token_is_used_for_next_refresh() {
    let (fake, url) = serve().await;
    let d = TaskDelegation::new(http(), &url, "svc-old", "job-1");
    fake.push(minted("d-1", 100));
    fake.push(minted("d-2", 100));
    tokio::time::pause();
    d.token().await.unwrap();
    d.set_service_token("svc-new");
    tokio::time::advance(Duration::from_secs(50)).await;
    d.token().await.unwrap();
    let recs = fake.recs();
    assert_eq!(recs[0].header("x-kubeclaw-delegation"), Some("svc-old"));
    assert_eq!(recs[1].header("x-kubeclaw-delegation"), Some("svc-new"));
}

#[tokio::test]
async fn start_request_shape() {
    let (fake, url) = serve().await;
    let d = delegation(&fake, &url).await;
    let runs = AgentRuns::new(http(), &url);
    fake.push(minted("d-1", 900));
    fake.push(reply(202, run_json("r-1", "pending", false)));
    runs.start(
        &d,
        &StartRun {
            profile: "researcher".into(),
            task: "look it up".into(),
            attachments: vec!["a1".into()],
            deadline_seconds: Some(120),
            idempotency_key: Some("job-1:3".into()),
            max_iterations: Some(4),
        },
    )
    .await
    .unwrap();
    let r = fake.recs().pop().unwrap();
    assert_eq!(
        (r.method.as_str(), r.path.as_str()),
        ("POST", "/v1/agent-runs")
    );
    assert_eq!(r.header("x-kubeclaw-delegation"), Some("d-1"));
    assert_eq!(r.header("idempotency-key"), Some("job-1:3"));
    assert_eq!(
        r.json(),
        json!({"background": true, "profile": "researcher", "task": "look it up",
               "attachments": ["a1"], "deadline_seconds": 120, "max_iterations": 4})
    );

    fake.push(reply(202, run_json("r-2", "pending", false)));
    runs.start(
        &d,
        &StartRun {
            profile: "p".into(),
            task: "t".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let r = fake.recs().pop().unwrap();
    assert_eq!(
        r.json(),
        json!({"background": true, "profile": "p", "task": "t"})
    );
    assert_eq!(r.header("idempotency-key"), None);
}

#[tokio::test]
async fn start_202_vs_200_replayed() {
    let (fake, url) = serve().await;
    let d = delegation(&fake, &url).await;
    let runs = AgentRuns::new(http(), &url);
    let req = StartRun {
        profile: "p".into(),
        task: "t".into(),
        ..Default::default()
    };
    fake.push(minted("d-1", 900));
    fake.push(reply(202, run_json("r-1", "pending", false)));
    fake.push(reply(200, run_json("r-1", "running", false)));
    let a = runs.start(&d, &req).await.unwrap();
    let b = runs.start(&d, &req).await.unwrap();
    assert!(!a.replayed);
    assert!(b.replayed);
    assert_eq!(b.run.id, "r-1");
    assert_eq!(b.run.parent_task.external_id, "job-1");
}

#[tokio::test]
async fn get_wait_query_clamped_and_timeout_set() {
    let (fake, url) = serve().await;
    let d = delegation(&fake, &url).await;
    let runs = AgentRuns::new(http(), &url);
    fake.push(minted("d-1", 900));
    for _ in 0..4 {
        fake.push(reply(200, run_json("r-1", "running", false)));
    }
    runs.get(&d, "r-1", Some(Duration::from_secs(60)))
        .await
        .unwrap();
    runs.get(&d, "r-1", Some(Duration::from_secs(7)))
        .await
        .unwrap();
    runs.get(&d, "r-1", Some(Duration::ZERO)).await.unwrap();
    runs.get(&d, "r-1", None).await.unwrap();
    let recs: Vec<_> = fake
        .recs()
        .into_iter()
        .filter(|r| r.path == "/v1/agent-runs/r-1")
        .collect();
    assert_eq!(recs[0].query, "wait=25");
    assert_eq!(recs[1].query, "wait=7");
    assert_eq!(recs[2].query, "");
    assert_eq!(recs[3].query, "");
    assert_eq!(recs[0].method, "GET");
    assert_eq!(recs[0].header("x-kubeclaw-delegation"), Some("d-1"));

    // A gateway that sits on the request past wait + 10 s is a transport error (time is paused: the timeout fires first).
    let (slow_fake, slow_url) = serve().await;
    slow_fake.push(minted("d-1", 900));
    let mut slow = reply(200, run_json("r-1", "running", false));
    slow.delay = Duration::from_secs(600);
    slow_fake.push(slow);
    let d2 = TaskDelegation::new(http(), &slow_url, "svc-1", "job-1");
    let runs2 = AgentRuns::new(http(), &slow_url);
    d2.token().await.unwrap();
    tokio::time::pause();
    let e = runs2
        .get(&d2, "r-1", Some(Duration::from_secs(1)))
        .await
        .unwrap_err();
    assert!(matches!(e, GatewayError::Transport(_)), "{e:?}");
}

#[tokio::test]
async fn list_query_shape_and_page() {
    let (fake, url) = serve().await;
    let d = delegation(&fake, &url).await;
    let runs = AgentRuns::new(http(), &url);
    fake.push(minted("d-1", 900));
    fake.push(reply(
        200,
        json!({"items": [run_json("r-2", "running", false), run_json("r-1", "completed", true)],
               "next_cursor": "abc"}),
    ));
    fake.push(reply(200, json!({"items": [], "next_cursor": null})));
    let page = runs
        .list(
            &d,
            &ListRuns {
                status: Some("running".into()),
                limit: Some(2),
                cursor: Some("c0".into()),
            },
        )
        .await
        .unwrap();
    assert_eq!(page.items.len(), 2);
    assert_eq!(page.next_cursor.as_deref(), Some("abc"));
    let empty = runs.list(&d, &ListRuns::default()).await.unwrap();
    assert!(empty.items.is_empty() && empty.next_cursor.is_none());
    let recs: Vec<_> = fake
        .recs()
        .into_iter()
        .filter(|r| r.path == "/v1/agent-runs")
        .collect();
    assert_eq!(recs[0].query, "status=running&limit=2&cursor=c0");
    assert_eq!(recs[1].query, "");
}

#[tokio::test]
async fn cancel_202_and_200_already_ended() {
    let (fake, url) = serve().await;
    let d = delegation(&fake, &url).await;
    let runs = AgentRuns::new(http(), &url);
    fake.push(minted("d-1", 900));
    fake.push(reply(202, run_json("r-1", "cancelled", true)));
    fake.push(reply(200, run_json("r-1", "completed", true)));
    let a = runs.cancel(&d, "r-1").await.unwrap();
    let b = runs.cancel(&d, "r-1").await.unwrap();
    assert!(!a.already_ended);
    assert!(b.already_ended);
    let r = fake.recs().pop().unwrap();
    assert_eq!(
        (r.method.as_str(), r.path.as_str()),
        ("POST", "/v1/agent-runs/r-1/cancel")
    );
}

#[tokio::test]
async fn rate_limited_with_retry_after_and_default() {
    let (fake, url) = serve().await;
    let d = delegation(&fake, &url).await;
    let runs = AgentRuns::new(http(), &url);
    fake.push(minted("d-1", 900));
    let mut with = err(429, "too_many_runs: slow down");
    with.headers.push(("retry-after", "7".into()));
    fake.push(with);
    fake.push(err(429, "concurrency_cap: busy"));
    fake.push(err(
        429,
        "task_budget_exceeded: the nested-call budget is spent",
    ));
    // A huge `Retry-After` is clamped to 60 s; a capacity refusal's 5 passes through.
    let mut huge = err(
        429,
        "capacity_reached: too many subagents are running; try later",
    );
    huge.headers.push(("retry-after", "86400".into()));
    fake.push(huge);
    let mut five = err(
        429,
        "capacity_reached: too many subagents are running; try later",
    );
    five.headers.push(("retry-after", "5".into()));
    fake.push(five);
    for (want, want_code) in [
        (7, "too_many_runs"),
        (1, "concurrency_cap"),
        (1, "task_budget_exceeded"),
        (60, "capacity_reached"),
        (5, "capacity_reached"),
    ] {
        match runs.get(&d, "r-1", None).await {
            Err(GatewayError::RateLimited { retry_after, code }) => {
                assert_eq!(retry_after, Duration::from_secs(want));
                assert_eq!(code, want_code);
            }
            other => panic!("{other:?}"),
        }
    }
}

#[tokio::test]
async fn error_code_parsed_before_first_colon() {
    let (fake, url) = serve().await;
    let d = delegation(&fake, &url).await;
    let runs = AgentRuns::new(http(), &url);
    fake.push(minted("d-1", 900));
    fake.push(err(
        403,
        "not_declared: profile x is not in uses.agents: really",
    ));
    match runs.get(&d, "r-1", None).await {
        Err(GatewayError::Refused {
            status,
            code,
            message,
        }) => {
            assert_eq!(status, 403);
            assert_eq!(code, "not_declared");
            assert_eq!(
                message,
                "not_declared: profile x is not in uses.agents: really"
            );
        }
        other => panic!("{other:?}"),
    }
    // A run route's 401 task_ended / 409 task_not_running is TaskEnded too.
    fake.push(err(401, "task_ended: gone"));
    assert!(matches!(
        runs.get(&d, "r-1", None).await,
        Err(GatewayError::TaskEnded)
    ));
    // Other 409 and 401 codes stay Refused.
    fake.push(err(409, "idempotency_key_used: reused"));
    assert!(matches!(
        runs.get(&d, "r-1", None).await,
        Err(GatewayError::Refused { status: 409, .. })
    ));
}

#[tokio::test]
async fn unknown_response_fields_land_in_extra() {
    let (fake, url) = serve().await;
    let d = delegation(&fake, &url).await;
    let runs = AgentRuns::new(http(), &url);
    let mut v = run_json("r-1", "completed", true);
    v["result"] = json!("done");
    v["result_source"] = json!("final");
    v["is_error"] = json!(false);
    v["brand_new_field"] = json!({"a": 1});
    fake.push(minted("d-1", 900));
    fake.push(reply(200, v));
    let run = runs.get(&d, "r-1", None).await.unwrap();
    assert_eq!(run.result.as_deref(), Some("done"));
    assert_eq!(run.is_error, Some(false));
    assert_eq!(run.extra["brand_new_field"], json!({"a": 1}));
    assert!(!run.extra.contains_key("status"));
}

#[tokio::test]
async fn oversized_body_is_transport_error() {
    let (fake, url) = serve().await;
    let d = delegation(&fake, &url).await;
    let runs = AgentRuns::new(http(), &url);
    fake.push(minted("d-1", 900));
    let mut big = reply(200, json!({}));
    big.body = "x".repeat(MAX_GATEWAY_BODY_BYTES + 1);
    fake.push(big.clone());
    match runs.get(&d, "r-1", None).await {
        Err(GatewayError::Transport(m)) => assert_eq!(m, "response body too large"),
        other => panic!("{other:?}"),
    }
    // An oversized error body too.
    big.status = 500;
    fake.push(big);
    assert!(matches!(
        runs.get(&d, "r-1", None).await,
        Err(GatewayError::Transport(_))
    ));
}

#[tokio::test]
async fn transport_error_on_closed_port() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    drop(l);
    let d = TaskDelegation::new(http(), &url, "svc-1", "job-1");
    assert!(matches!(d.token().await, Err(GatewayError::Transport(_))));
}

#[tokio::test]
async fn error_display_never_contains_the_token() {
    let (fake, url) = serve().await;
    let d = delegation(&fake, &url).await;
    let runs = AgentRuns::new(http(), &url);
    fake.push(minted("secret-delegation-token", 900));
    fake.push(err(403, "not_declared: nope"));
    let e = runs.get(&d, "r-1", None).await.unwrap_err();
    for text in [e.to_string(), format!("{e:?}"), format!("{d:?}")] {
        assert!(!text.contains("secret-delegation-token"), "{text}");
        assert!(!text.contains("svc-1"), "{text}");
    }
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead = format!("http://{}", l.local_addr().unwrap());
    drop(l);
    let d2 = TaskDelegation::new(http(), &dead, "svc-secret", "job-1");
    let e = d2.token().await.unwrap_err();
    assert!(!e.to_string().contains("svc-secret"));
    assert!(!format!("{e:?}").contains("svc-secret"));
}

#[tokio::test]
async fn run_view_pending_approval_id_present_absent_and_null() {
    let (fake, url) = serve().await;
    let d = delegation(&fake, &url).await;
    let runs = AgentRuns::new(http(), &url);
    fake.push(minted("d-1", 900));

    // Present: a waiting run names the approval it is parked on.
    let mut waiting = run_json("r-1", "waiting", false);
    waiting["pending_approval_id"] = json!("a-1");
    fake.push(reply(200, waiting));

    // Absent: an older coordinator omits the field.
    fake.push(reply(200, run_json("r-1", "running", false)));

    // Null: a run that is not waiting says so with null.
    let mut null = run_json("r-1", "running", false);
    null["pending_approval_id"] = Value::Null;
    fake.push(reply(200, null));

    let w = runs.get(&d, "r-1", None).await.unwrap();
    assert_eq!(w.status, "waiting");
    assert!(!w.terminal, "a waiting run is not terminal");
    assert_eq!(w.pending_approval_id.as_deref(), Some("a-1"));

    let absent = runs.get(&d, "r-1", None).await.unwrap();
    assert_eq!(absent.pending_approval_id, None);

    let null = runs.get(&d, "r-1", None).await.unwrap();
    assert_eq!(null.pending_approval_id, None);
    // The field is a known field now, so it is not kept in `extra`.
    assert!(!null.extra.contains_key("pending_approval_id"));
}

#[tokio::test]
async fn run_view_last_approval_present_absent_and_null() {
    let (fake, url) = serve().await;
    let d = delegation(&fake, &url).await;
    let runs = AgentRuns::new(http(), &url);
    fake.push(minted("d-1", 900));
    let mut decided = run_json("r-1", "completed", true);
    decided["last_approval"] =
        json!({"id": "a-1", "outcome": "refused", "decided_at": "2027-01-01T00:00:00Z"});
    fake.push(reply(200, decided));
    fake.push(reply(200, run_json("r-1", "running", false)));
    let mut null = run_json("r-1", "running", false);
    null["last_approval"] = Value::Null;
    fake.push(reply(200, null));

    let got = runs.get(&d, "r-1", None).await.unwrap();
    assert_eq!(
        got.last_approval,
        Some(LastApproval {
            id: "a-1".into(),
            outcome: "refused".into(),
            decided_at: "2027-01-01T00:00:00Z".into()
        })
    );
    assert_eq!(
        runs.get(&d, "r-1", None).await.unwrap().last_approval,
        None,
        "absent: an older coordinator"
    );
    let null = runs.get(&d, "r-1", None).await.unwrap();
    assert_eq!(null.last_approval, None);
    assert!(!null.extra.contains_key("last_approval"));
}

#[tokio::test]
async fn a_401_on_a_run_route_drops_the_cached_delegation() {
    let (fake, url) = serve().await;
    let d = delegation(&fake, &url).await;
    let runs = AgentRuns::new(http(), &url);
    fake.push(minted("d-1", 900));
    fake.push(err(401, "invalid_token: the delegation was revoked"));
    let first = runs.get(&d, "run-1", None).await;
    assert!(
        matches!(first, Err(GatewayError::Refused { status: 401, .. })),
        "{first:?}"
    );
    assert_eq!(fake.mints(), 1);
    // The revoked token is not reused: the next call mints a new one.
    fake.push(minted("d-2", 900));
    fake.push(reply(200, run_json("run-1", "running", false)));
    runs.get(&d, "run-1", None).await.unwrap();
    assert_eq!(fake.mints(), 2, "the 401 dropped the cached delegation");
    let recs = fake.recs();
    assert_eq!(
        recs.last().unwrap().header("x-kubeclaw-delegation"),
        Some("d-2")
    );
}

fn task_json(id: &str, status: &str) -> Value {
    json!({"external_id": id, "status": status, "deadline_at": "2026-12-27T10:00:00+00:00",
        "ended_at": null, "end_reason": null, "actor": null, "future_member": 1})
}

fn empty(status: u16) -> Reply {
    Reply {
        status,
        body: String::new(),
        headers: vec![],
        delay: Duration::ZERO,
    }
}

#[tokio::test]
async fn delegation_and_agent_runs_error_mapping_is_unchanged() {
    let (fake, url) = serve().await;
    let d = delegation(&fake, &url).await;
    let runs = AgentRuns::new(http(), &url);
    fake.push(minted("d-1", 900));
    // The empty 404 stays Refused for a run route and for the delegation route.
    fake.push(empty(404));
    match runs.get(&d, "r-1", None).await {
        Err(GatewayError::Refused {
            status: 404,
            code,
            message,
        }) => assert!(code.is_empty() && message.is_empty()),
        other => panic!("{other:?}"),
    }
    fake.push(err(409, "task_not_running: over"));
    assert!(matches!(
        runs.get(&d, "r-1", None).await,
        Err(GatewayError::TaskEnded)
    ));
    fake.push(err(401, "task_ended: over"));
    assert!(matches!(
        runs.get(&d, "r-1", None).await,
        Err(GatewayError::TaskEnded)
    ));
    fake.push(err(429, "concurrency_cap: busy"));
    assert!(matches!(
        runs.get(&d, "r-1", None).await,
        Err(GatewayError::RateLimited { .. })
    ));
    fake.push(err(
        400,
        "invalid_deadline: deadline_seconds must be an integer from 1 to 604800",
    ));
    assert!(matches!(
        runs.get(&d, "r-1", None).await,
        Err(GatewayError::Refused { status: 400, .. })
    ));
    // The delegation route: the same mapping, on a fresh source with nothing cached.
    let fresh = TaskDelegation::new(http(), &url, "svc-1", "job-1");
    fake.push(empty(404));
    assert!(matches!(
        fresh.token().await,
        Err(GatewayError::Refused { status: 404, .. })
    ));
    fake.push(err(409, "task_not_running: over"));
    assert!(matches!(fresh.token().await, Err(GatewayError::TaskEnded)));
    fake.push(err(
        400,
        "invalid_deadline: the new deadline cannot be earlier than the current one",
    ));
    assert!(matches!(
        fresh.token().await,
        Err(GatewayError::Refused { status: 400, .. })
    ));
}

#[tokio::test]
async fn tasks_cancel_sends_the_path_and_the_optional_body() {
    let (fake, url) = serve().await;
    let tasks = Tasks::new(http(), format!("{url}/"), "svc-TOKEN");
    fake.push(reply(200, task_json("t1", "cancelled")));
    let t = tasks.cancel("t1", None).await.unwrap();
    assert_eq!(t.status, "cancelled");
    let r = fake.recs().pop().unwrap();
    assert_eq!(
        (r.method.as_str(), r.path.as_str()),
        ("POST", "/v1/tasks/t1/cancel")
    );
    assert_eq!(r.header("x-kubeclaw-delegation"), Some("svc-TOKEN"));
    assert!(r.body.is_empty(), "a body was sent without a reason");
    fake.push(reply(200, task_json("a b", "cancelled")));
    tasks.cancel("a b", Some(" x ")).await.unwrap();
    let r = fake.recs().pop().unwrap();
    assert_eq!(r.path, "/v1/tasks/a%20b/cancel");
    assert_eq!(r.json(), json!({"reason": " x "}));
}

#[tokio::test]
async fn tasks_cancel_maps_the_refusals() {
    let (fake, url) = serve().await;
    let tasks = Tasks::new(http(), &url, "svc-1");
    fake.push(err(409, "task_not_running: over"));
    assert!(matches!(
        tasks.cancel("t1", None).await,
        Err(GatewayError::TaskEnded)
    ));
    fake.push(err(401, "task_ended: over"));
    assert!(matches!(
        tasks.cancel("t1", None).await,
        Err(GatewayError::TaskEnded)
    ));
    fake.push(empty(404));
    assert!(matches!(
        tasks.cancel("t1", None).await,
        Err(GatewayError::NotFound)
    ));
    fake.push(err(
        400,
        "invalid_request_error: reason must be 1 to 200 characters with no control characters",
    ));
    assert!(matches!(
        tasks.cancel("t1", Some("")).await,
        Err(GatewayError::Refused { status: 400, .. })
    ));
    fake.push(err(429, "concurrency_cap: busy"));
    assert!(matches!(
        tasks.cancel("t1", None).await,
        Err(GatewayError::RateLimited { .. })
    ));
    fake.push(reply(200, json!({"other": 1})));
    assert!(matches!(
        tasks.cancel("t1", None).await,
        Err(GatewayError::Transport(_))
    ));
}

#[tokio::test]
async fn an_empty_id_sends_no_request_for_cancel() {
    let (fake, url) = serve().await;
    let tasks = Tasks::new(http(), &url, "svc-1");
    match tasks.cancel("", Some("x")).await {
        Err(GatewayError::Transport(m)) => assert!(m.contains("task id is empty"), "{m}"),
        other => panic!("{other:?}"),
    }
    assert!(fake.recs().is_empty());
}

#[tokio::test]
async fn tasks_get_extend_list_against_the_fake() {
    let (fake, url) = serve().await;
    let tasks = Tasks::new(http(), format!("{url}/"), "svc-TOKEN");
    // get: unknown members are ignored; the id is one encoded path segment.
    fake.push(reply(200, task_json("a/b c", "running")));
    let t = tasks.get("a/b c").await.unwrap();
    assert_eq!((t.external_id.as_str(), t.is_running()), ("a/b c", true));
    let r = &fake.recs()[0];
    assert_eq!(
        (r.method.as_str(), r.path.as_str()),
        ("GET", "/v1/tasks/a%2Fb%20c")
    );
    assert_eq!(r.header("x-kubeclaw-delegation"), Some("svc-TOKEN"));
    // an empty id is refused client-side, with no request.
    let sent = fake.recs().len();
    for e in [
        tasks.get("").await.map(|_| ()),
        tasks.extend("", 60).await.map(|_| ()),
    ] {
        match e {
            Err(GatewayError::Transport(m)) => assert!(m.contains("task id is empty"), "{m}"),
            other => panic!("expected a client-side refusal, got {other:?}"),
        }
    }
    assert_eq!(fake.recs().len(), sent, "an empty id sent a request");
    // an empty 404 is NotFound; a 404 with a body stays Refused.
    fake.push(empty(404));
    assert!(matches!(tasks.get("x").await, Err(GatewayError::NotFound)));
    fake.push(err(404, "not_found: nope"));
    assert!(matches!(
        tasks.get("x").await,
        Err(GatewayError::Refused { status: 404, .. })
    ));
    // extend
    fake.push(reply(
        200,
        json!({"deadline_at": "2026-12-27T12:00:00+00:00"}),
    ));
    assert_eq!(
        tasks.extend("t1", 7200).await.unwrap(),
        "2026-12-27T12:00:00+00:00"
    );
    let r = fake.recs().pop().unwrap();
    assert_eq!(
        (r.method.as_str(), r.path.as_str()),
        ("POST", "/v1/tasks/t1/extend")
    );
    assert_eq!(r.json(), json!({"deadline_seconds": 7200}));
    for m in [
        "invalid_deadline: deadline_seconds must be an integer from 1 to 604800",
        "invalid_deadline: the new deadline cannot be earlier than the current one",
    ] {
        fake.push(err(400, m));
        match tasks.extend("t1", 1).await {
            Err(GatewayError::InvalidDeadline(got)) => assert_eq!(got, m),
            other => panic!("{other:?}"),
        }
    }
    fake.push(err(409, "task_not_running: over"));
    assert!(matches!(
        tasks.extend("t1", 1).await,
        Err(GatewayError::TaskEnded)
    ));
    fake.push(err(401, "task_ended: over"));
    assert!(matches!(
        tasks.extend("t1", 1).await,
        Err(GatewayError::TaskEnded)
    ));
    fake.push(err(429, "concurrency_cap: busy"));
    assert!(matches!(
        tasks.extend("t1", 1).await,
        Err(GatewayError::RateLimited { .. })
    ));
    fake.push(reply(200, json!({"other": 1})));
    assert!(matches!(
        tasks.extend("t1", 1).await,
        Err(GatewayError::Transport(_))
    ));
    // list: only Some fields; a hostile cursor round-trips through the encoder.
    fake.push(reply(
        200,
        json!({"items": [task_json("a", "completed")], "next_cursor": null}),
    ));
    let page = tasks.list(&ListTasks::default()).await.unwrap();
    assert_eq!((page.items.len(), page.next_cursor), (1, None));
    assert_eq!(fake.recs().pop().unwrap().query, "");
    let mut q = ListTasks::default();
    q.status = Some("running".into());
    q.limit = Some(2);
    q.cursor = Some("a+b/c=d&e".into());
    fake.push(reply(200, json!({"items": [], "next_cursor": "n+/=&"})));
    let page = tasks.list(&q).await.unwrap();
    assert_eq!(page.next_cursor.as_deref(), Some("n+/=&"));
    let query = fake.recs().pop().unwrap().query;
    let pairs: Vec<(String, String)> = reqwest::Url::parse(&format!("http://x/?{query}"))
        .unwrap()
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    assert_eq!(
        pairs,
        vec![
            ("status".into(), "running".into()),
            ("limit".into(), "2".into()),
            ("cursor".into(), "a+b/c=d&e".into())
        ]
    );
    // The token is in the header only: no request carried it in a path or query, and no error shows it.
    for r in fake.recs() {
        assert!(!r.path.contains("TOKEN") && !r.query.contains("TOKEN"));
        assert_eq!(r.header("x-kubeclaw-delegation"), Some("svc-TOKEN"));
    }
    fake.push(err(
        403,
        "not_declared: the capability does not declare tasks",
    ));
    let e = tasks.get("x").await.unwrap_err();
    for e in [
        e,
        GatewayError::NotFound,
        GatewayError::InvalidDeadline("invalid_deadline: x".into()),
    ] {
        assert!(!format!("{e:?}").contains("TOKEN") && !e.to_string().contains("TOKEN"));
    }
    assert!(!format!("{tasks:?}").contains("TOKEN"));
    // a malformed body is a transport error
    fake.push(Reply {
        status: 200,
        body: "not json".into(),
        headers: vec![],
        delay: Duration::ZERO,
    });
    assert!(matches!(
        tasks.get("x").await,
        Err(GatewayError::Transport(_))
    ));
}

const UID: &str = "6f9a1c1e-0b7e-4c53-9d0c-2f1b8f3a7e10";

#[tokio::test]
async fn send_maps_queued_and_duplicate() {
    let (fake, url) = serve().await;
    let n = Notices::new(http(), format!("{url}/"), "svc-TOKEN");
    fake.push(reply(202, json!({"status": "queued"})));
    fake.push(reply(202, json!({"status": "duplicate"})));
    assert_eq!(
        n.send(&Notice::new(UID, "hello")).await.unwrap(),
        NoticeStatus::Queued
    );
    assert_eq!(
        n.send(&Notice::new(UID, "hello")).await.unwrap(),
        NoticeStatus::Duplicate
    );
    let r = &fake.recs()[0];
    assert_eq!(
        (r.method.as_str(), r.path.as_str()),
        ("POST", "/v1/notices")
    );
    assert_eq!(r.header("x-kubeclaw-delegation"), Some("svc-TOKEN"));
}

#[tokio::test]
async fn send_maps_the_empty_404_to_not_granted() {
    let (fake, url) = serve().await;
    let n = Notices::new(http(), &url, "svc-1");
    fake.push(empty(404));
    assert!(matches!(
        n.send(&Notice::new(UID, "x")).await,
        Err(GatewayError::NotGranted)
    ));
    fake.push(err(404, "not_found: nope"));
    assert!(matches!(
        n.send(&Notice::new(UID, "x")).await,
        Err(GatewayError::Refused { status: 404, .. })
    ));
}

#[tokio::test]
async fn send_maps_429_to_rate_limited_with_retry_after() {
    let (fake, url) = serve().await;
    let n = Notices::new(http(), &url, "svc-1");
    let mut limited = err(
        429,
        "rate_limited: at most 20 notices per user per capability per hour; see retry-after",
    );
    limited.headers.push(("retry-after", "42".into()));
    fake.push(limited);
    match n.send(&Notice::new(UID, "x")).await {
        Err(GatewayError::RateLimited { code, retry_after }) => {
            assert_eq!(code, "rate_limited");
            assert_eq!(retry_after, Duration::from_secs(42));
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn send_keeps_invalid_text_and_not_declared_as_refused() {
    let (fake, url) = serve().await;
    let n = Notices::new(http(), &url, "svc-1");
    for (status, message, code) in [
        (
            400,
            "invalid_text: text is empty after cleaning",
            "invalid_text",
        ),
        (
            400,
            "invalid_request_error: principal must be a UUID string",
            "invalid_request_error",
        ),
        (
            403,
            "not_declared: this capability does not declare uses.notices",
            "not_declared",
        ),
        (
            413,
            "payload_too_large: body too large",
            "payload_too_large",
        ),
    ] {
        fake.push(err(status, message));
        match n.send(&Notice::new(UID, "x")).await {
            Err(GatewayError::Refused {
                status: s,
                code: c,
                message: m,
            }) => assert_eq!((s, c.as_str(), m.as_str()), (status, code, message)),
            other => panic!("{other:?}"),
        }
    }
}

#[tokio::test]
async fn send_sends_the_token_in_the_header_and_never_in_an_error() {
    let (fake, url) = serve().await;
    let token = "tok-SECRET-VALUE";
    let n = Notices::new(http(), &url, token);
    fake.push(reply(202, json!({"status": "queued"})));
    n.send(&Notice::new(UID, "x")).await.unwrap();
    let r = fake.recs().pop().unwrap();
    assert_eq!(r.header("x-kubeclaw-delegation"), Some(token));
    assert!(!r.path.contains("SECRET") && r.query.is_empty());
    assert!(!String::from_utf8_lossy(&r.body).contains("SECRET"));
    // Every error shape, and the client itself, stay free of the token.
    fake.push(empty(404));
    fake.push(err(403, "not_declared: no"));
    fake.push(err(429, "rate_limited: slow"));
    fake.push(reply(202, json!({"status": "other"})));
    let mut errors = Vec::new();
    for _ in 0..4 {
        errors.push(n.send(&Notice::new(UID, "x")).await.unwrap_err());
    }
    let dead = Notices::new(http(), "http://127.0.0.1:1", token);
    errors.push(dead.send(&Notice::new(UID, "x")).await.unwrap_err());
    for e in errors {
        assert!(!format!("{e:?}").contains("SECRET"), "{e:?}");
        assert!(!e.to_string().contains("SECRET"), "{e}");
    }
    assert!(!format!("{n:?}").contains("SECRET"));
}

#[tokio::test]
async fn send_omits_dedupe_key_when_none_and_sends_it_when_some() {
    let (fake, url) = serve().await;
    let n = Notices::new(http(), &url, "svc-1");
    fake.set_default(reply(202, json!({"status": "queued"})));
    n.send(&Notice::new(UID, "plain")).await.unwrap();
    n.send(&Notice::new(UID, "keyed").with_dedupe_key("k-1"))
        .await
        .unwrap();
    let recs = fake.recs();
    assert_eq!(recs[0].json(), json!({"principal": UID, "text": "plain"}));
    assert_eq!(
        recs[1].json(),
        json!({"principal": UID, "text": "keyed", "dedupe_key": "k-1"})
    );
}

#[tokio::test]
async fn a_malformed_202_is_a_malformed_response() {
    let (fake, url) = serve().await;
    let n = Notices::new(http(), &url, "svc-1");
    for body in [
        json!({"status": "sent"}),
        json!({}),
        json!({"status": 1}),
        json!("queued"),
    ] {
        fake.push(reply(202, body));
        match n.send(&Notice::new(UID, "x")).await {
            Err(GatewayError::Transport(m)) => assert_eq!(m, "malformed response body"),
            other => panic!("{other:?}"),
        }
    }
}

#[tokio::test]
async fn tasks_and_agent_runs_error_mapping_is_unchanged() {
    let (fake, url) = serve().await;
    let d = delegation(&fake, &url).await;
    let runs = AgentRuns::new(http(), &url);
    let tasks = Tasks::new(http(), &url, "svc-1");
    let td = TaskDelegation::new(http(), &url, "svc-1", "job-1");
    fake.push(minted("d-1", 900));
    fake.push(empty(404));
    assert!(matches!(
        runs.get(&d, "r-1", None).await,
        Err(GatewayError::Refused {
            status: 404,
            ref code,
            ref message
        }) if code.is_empty() && message.is_empty()
    ));
    fake.push(empty(404));
    assert!(matches!(
        td.token().await,
        Err(GatewayError::Refused {
            status: 404,
            ref code,
            ref message
        }) if code.is_empty() && message.is_empty()
    ));
    fake.push(empty(404));
    assert!(matches!(tasks.get("x").await, Err(GatewayError::NotFound)));
}

#[tokio::test]
async fn notices_retry_after_passes_up_to_3600_and_other_routes_clamp_to_60() {
    let (fake, url) = serve().await;
    let n = Notices::new(http(), &url, "svc-1");
    for (header, want) in [("3600", 3600), ("86400", 3600), ("1800", 1800)] {
        let mut r = err(429, "rate_limited: slow");
        r.headers.push(("retry-after", header.into()));
        fake.push(r);
        match n.send(&Notice::new(UID, "x")).await {
            Err(GatewayError::RateLimited { retry_after, .. }) => {
                assert_eq!(retry_after, Duration::from_secs(want), "{header}")
            }
            other => panic!("{other:?}"),
        }
    }
    let tasks = Tasks::new(http(), &url, "svc-1");
    let mut r = err(429, "rate_limited: slow");
    r.headers.push(("retry-after", "3600".into()));
    fake.push(r);
    assert!(matches!(
        tasks.get("x").await,
        Err(GatewayError::RateLimited { retry_after, .. }) if retry_after == Duration::from_secs(60)
    ));
    let d = delegation(&fake, &url).await;
    let runs = AgentRuns::new(http(), &url);
    fake.push(minted("d-1", 900));
    let mut r = err(429, "too_many_runs: slow");
    r.headers.push(("retry-after", "3600".into()));
    fake.push(r);
    assert!(matches!(
        runs.get(&d, "r-1", None).await,
        Err(GatewayError::RateLimited { retry_after, .. }) if retry_after == Duration::from_secs(60)
    ));
}
