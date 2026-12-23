//! A capability worker that runs one step of its task as a background agent run.
//!
//! Run it with `cargo run -p kubeclaw-capability-sdk --example background_runs --features gateway`, with
//! `KUBECLAW_GATEWAY_URL` (the broker's `kubeclaw-gateway` route), `KUBECLAW_SERVICE_TOKEN` (the capability's service token)
//! and `KUBECLAW_TASK_ID` (the external id of the task this worker is serving).
//!
//! The worker gets a task delegation, starts a run with an idempotency key derived from the task and the step (so a restarted
//! worker finds its run again instead of starting a second one), waits for it in 25 second long polls (a 429 `concurrency_cap`
//! of the gateway's waiter cap is slept off, then read without `wait`), reads the result and completes the parent task with it.
//! When the parent task ends first (cancelled, or past its deadline) every call answers `TaskEnded`: the worker stops without
//! retrying.

use std::time::Duration;

use kubeclaw_capability_sdk::{
    AgentRuns, GatewayError, RunView, StartRun, TaskDelegation, MAX_RUN_WAIT,
};
use serde_json::json;

/// Attempts `start_with_retry` makes before it returns the last error.
const START_ATTEMPTS: u32 = 5;
/// The longest pause between two attempts, whatever `Retry-After` says.
const MAX_PAUSE: Duration = Duration::from_secs(30);

/// Starts the run, retrying a bounded number of times. Retryable: a 429 (`concurrency_cap` of a permit pool clears within a
/// second; `capacity_reached` and `too_many_runs` clear when a run ends), 503 `start_busy` / `database_busy` and 409
/// `request_in_progress` (the same idempotency key is still being started). A 429 `task_budget_exceeded` is permanent (the
/// parent's nested-call budget is spent), so it is returned at once. Every refused start still spends its quota tokens, so the
/// attempt bound keeps both the retries and their cost finite.
async fn start_with_retry(
    runs: &AgentRuns,
    delegation: &TaskDelegation,
    req: &StartRun,
) -> Result<RunView, GatewayError> {
    let mut attempt = 1;
    loop {
        let err = match runs.start(delegation, req).await {
            Ok(started) => return Ok(started.run),
            Err(e) => e,
        };
        let pause = match &err {
            GatewayError::RateLimited { code, .. } if code == "task_budget_exceeded" => {
                return Err(err)
            }
            GatewayError::RateLimited { retry_after, .. } => *retry_after,
            GatewayError::Refused { code, .. }
                if matches!(
                    code.as_str(),
                    "start_busy" | "database_busy" | "request_in_progress"
                ) =>
            {
                Duration::from_secs(1)
            }
            _ => return Err(err),
        };
        if attempt == START_ATTEMPTS {
            return Err(err);
        }
        attempt += 1;
        tokio::time::sleep(pause.min(MAX_PAUSE)).await;
    }
}

/// Consecutive 429s of a long poll before the worker reads without `wait`.
const WAITER_RETRIES: u32 = 3;
/// The pause after a read without `wait` that found the run still going.
const PLAIN_POLL: Duration = Duration::from_secs(2);

/// Reads the run once (a long poll when `wait`). The gateway caps the long polls it holds (32 per replica and 8 per capability by
/// default, `429 concurrency_cap`): several users of one engine can reach the per-capability cap, so a 429 is not an error of the
/// run and this function never gives up on one. It sleeps `Retry-After` and asks again.
///
/// State machine: `limited` counts the 429s since the last answer. Below `WAITER_RETRIES` the read is a long poll. From then on
/// it is a plain read, which takes no waiter permit; a plain read that finds the run still going sleeps `PLAIN_POLL` and returns
/// it, so the caller polls every `PLAIN_POLL` and tries a long poll again (an answer resets the count). The loop ends when the
/// run is terminal or the parent ends (`TaskEnded`, final) or another error comes back.
async fn read_run(
    runs: &AgentRuns,
    delegation: &TaskDelegation,
    id: &str,
    wait: bool,
) -> Result<RunView, GatewayError> {
    let mut limited = 0;
    loop {
        let long_poll = wait && limited < WAITER_RETRIES;
        let wait_for = long_poll.then_some(MAX_RUN_WAIT);
        match runs.get(delegation, id, wait_for).await {
            Err(GatewayError::RateLimited { retry_after, .. }) => {
                limited += 1;
                tokio::time::sleep(retry_after.min(MAX_PAUSE)).await;
            }
            Ok(run) if !long_poll && !run.terminal => {
                tokio::time::sleep(PLAIN_POLL).await;
                return Ok(run);
            }
            other => return other,
        }
    }
}

/// Waits until the run is terminal and returns it WITH its result. The gateway holds each long poll up to 25 seconds and returns
/// early when the run enters `waiting` (parked on an approval the user must decide): the worker logs that and keeps polling,
/// because the run resumes once the user decides. A run that is already terminal when the start answers (a replayed key of a run
/// that ended while the worker was down) is read once more with a plain GET, so the result never depends on the start answer.
async fn wait_for_run(
    runs: &AgentRuns,
    delegation: &TaskDelegation,
    mut run: RunView,
) -> Result<RunView, GatewayError> {
    // The approval last announced, so a run that stays parked is logged once, not on every poll.
    let mut announced: Option<String> = None;
    if run.terminal {
        return read_run(runs, delegation, &run.id, false).await;
    }
    while !run.terminal {
        run = read_run(runs, delegation, &run.id, true).await?;
        if run.status == "waiting" && announced != run.pending_approval_id {
            println!(
                "run {} is waiting for the user's approval {}",
                run.id,
                run.pending_approval_id.as_deref().unwrap_or("(unknown)")
            );
            announced = run.pending_approval_id.clone();
        }
    }
    Ok(run)
}

/// The URL that completes the task. The external id is percent-encoded as one path segment (an id may hold `/`, `?` or `#`).
fn complete_url(gateway_url: &str, external_id: &str) -> anyhow::Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(gateway_url)?;
    url.path_segments_mut()
        .map_err(|_| anyhow::anyhow!("the gateway URL cannot be a base"))?
        .pop_if_empty()
        .extend(["v1", "tasks", external_id, "complete"]);
    Ok(url)
}

/// Completes the parent task with `text`. This route takes the service token itself, not the delegation.
async fn complete_with(
    http: &reqwest::Client,
    gateway_url: &str,
    service_token: &str,
    external_id: &str,
    text: &str,
    is_error: bool,
) -> anyhow::Result<()> {
    http.post(complete_url(gateway_url, external_id)?)
        .header("x-kubeclaw-delegation", service_token)
        .json(&json!({"content": [{"type": "text", "text": text}], "isError": is_error}))
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}

/// Completes the parent task with the run's result.
async fn complete_task(
    http: &reqwest::Client,
    gateway_url: &str,
    service_token: &str,
    external_id: &str,
    run: &RunView,
) -> anyhow::Result<()> {
    let text = run
        .result
        .clone()
        .unwrap_or_else(|| format!("the run ended {}", run.status));
    let is_error = run.is_error.unwrap_or(false);
    complete_with(
        http,
        gateway_url,
        service_token,
        external_id,
        &text,
        is_error,
    )
    .await
}

/// The give-up path for every error but `TaskEnded`: cancel the run (so it stops spending the user's quota) and fail the parent
/// task, both best effort. A worker that just returns the error leaves the parent running with nobody to complete it, until its
/// deadline.
async fn abandon(
    runs: &AgentRuns,
    delegation: &TaskDelegation,
    http: &reqwest::Client,
    (gateway_url, service_token, external_id): (&str, &str, &str),
    run_id: Option<&str>,
    reason: &str,
) {
    if let Some(id) = run_id {
        let _ = runs.cancel(delegation, id).await;
    }
    let text = format!("background run could not be awaited: {reason}");
    let _ = complete_with(http, gateway_url, service_token, external_id, &text, true).await;
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let gateway_url = std::env::var("KUBECLAW_GATEWAY_URL")?;
    let service_token = std::env::var("KUBECLAW_SERVICE_TOKEN")?;
    let external_id = std::env::var("KUBECLAW_TASK_ID")?;

    // Your own client: set timeouts so a hung gateway cannot hang the worker. The long poll adds its own, longer one.
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(30))
        .build()?;
    let delegation = TaskDelegation::new(http.clone(), &gateway_url, &service_token, &external_id);
    let runs = AgentRuns::new(http.clone(), &gateway_url);

    let step = 1;
    let request = StartRun {
        profile: "researcher".into(),
        task: "Summarise the open incidents in the on-call notes.".into(),
        deadline_seconds: Some(600),
        idempotency_key: Some(format!("{external_id}:{step}")),
        ..Default::default()
    };

    // Held outside the async block so the give-up path can cancel the run whatever failed after the start.
    let mut run_id: Option<String> = None;
    let outcome = async {
        let started = start_with_retry(&runs, &delegation, &request).await?;
        run_id = Some(started.id.clone());
        wait_for_run(&runs, &delegation, started).await
    }
    .await;
    let endpoint = (&*gateway_url, &*service_token, &*external_id);

    match outcome {
        Ok(run) => {
            println!(
                "run {} ended {} after {} model calls",
                run.id, run.status, run.model_calls
            );
            if let Err(e) =
                complete_task(&http, &gateway_url, &service_token, &external_id, &run).await
            {
                // Completing failed (the gateway is unreachable, or refused): stop the run and try to fail the parent instead.
                let reason = format!("completing the task failed: {e}");
                abandon(
                    &runs,
                    &delegation,
                    &http,
                    endpoint,
                    run_id.as_deref(),
                    &reason,
                )
                .await;
                return Err(e);
            }
        }
        // The parent task is over (cancelled or past its deadline): its runs were cancelled with it and nothing can be completed.
        Err(GatewayError::TaskEnded) => {
            println!("the task ended before the run finished; stopping")
        }
        Err(e) => {
            abandon(
                &runs,
                &delegation,
                &http,
                endpoint,
                run_id.as_deref(),
                &e.to_string(),
            )
            .await;
            return Err(e.into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::Router;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    type Script = Arc<
        Mutex<(
            VecDeque<(u16, serde_json::Value)>,
            Vec<String>,
            Vec<(String, String, String)>,
        )>,
    >;

    /// A gateway that answers the delegation mint, then the queued replies in order, and records `path?query` of every request.
    async fn gateway(replies: Vec<(u16, serde_json::Value)>) -> (Script, String) {
        let script: Script = Arc::new(Mutex::new((replies.into(), vec![], vec![])));
        let state = script.clone();
        let app = Router::new().fallback(move |req: Request<Body>| {
            let state = state.clone();
            async move {
                let path = req.uri().path_and_query().unwrap().to_string();
                let method = req.method().to_string();
                let body = axum::body::to_bytes(req.into_body(), usize::MAX).await.unwrap();
                if path.ends_with("/delegation") {
                    return axum::Json(
                        json!({"delegation": "d-1", "expires_in_seconds": 900, "deadline_at": "2026-12-22T10:00:00Z"}),
                    )
                    .into_response();
                }
                let mut g = state.lock().unwrap();
                g.2.push((method, path.clone(), String::from_utf8_lossy(&body).into_owned()));
                g.1.push(path);
                let (status, body) = g.0.pop_front().expect("a reply is queued");
                let mut resp: Response =
                    (StatusCode::from_u16(status).unwrap(), axum::Json(body)).into_response();
                if status == 429 {
                    resp.headers_mut().insert("retry-after", "0".parse().unwrap());
                }
                resp
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (script, url)
    }

    fn run(status: &str, terminal: bool, result: Option<&str>) -> serde_json::Value {
        json!({
            "id": "run-1", "status": status, "terminal": terminal, "profile": "researcher", "is_error": false,
            "created_at": "2026-12-22T09:00:00Z", "started_at": null, "ended_at": null, "deadline_at": null,
            "parent_task": {"id": "t-1", "external_id": "job-1"}, "started_via": "capability:demo",
            "iterations": 1, "tool_calls": 0, "model_calls": 1, "input_tokens": 0, "output_tokens": 0,
            "result": result, "result_source": result.map(|_| "task")
        })
    }

    fn clients(url: &str) -> (AgentRuns, TaskDelegation) {
        let http = reqwest::Client::new();
        (
            AgentRuns::new(http.clone(), url),
            TaskDelegation::new(http, url, "svc", "job-1"),
        )
    }

    fn view(v: serde_json::Value) -> RunView {
        serde_json::from_value(v).unwrap()
    }

    #[tokio::test]
    async fn a_terminal_start_answer_is_read_again_for_its_result() {
        let (script, url) = gateway(vec![(200, run("completed", true, Some("the report")))]).await;
        let (runs, delegation) = clients(&url);
        // A replayed start of a run that ended while the worker was down, answered without a result.
        let stale = view(run("completed", true, None));
        let got = wait_for_run(&runs, &delegation, stale).await.unwrap();
        assert_eq!(got.result.as_deref(), Some("the report"));
        assert_eq!(script.lock().unwrap().1, ["/v1/agent-runs/run-1"]);
    }

    #[tokio::test]
    async fn a_waiter_cap_429_is_slept_off_and_then_read_without_wait() {
        let refused = (
            429,
            json!({"error": {"type": "x", "message": "concurrency_cap: too many waiters"}}),
        );
        let (script, url) = gateway(vec![
            refused.clone(),
            refused.clone(),
            refused,
            (200, run("running", false, None)),
            (200, run("completed", true, Some("done"))),
        ])
        .await;
        let (runs, delegation) = clients(&url);
        tokio::time::pause();
        let got = wait_for_run(&runs, &delegation, view(run("running", false, None)))
            .await
            .unwrap();
        assert_eq!(got.result.as_deref(), Some("done"));
        let seen = script.lock().unwrap().1.clone();
        let waited: Vec<bool> = seen.iter().map(|p| p.contains("wait=")).collect();
        assert_eq!(waited, [true, true, true, false, true], "{seen:?}");
    }

    #[test]
    fn the_external_id_is_one_encoded_path_segment() {
        let url = complete_url("https://gw.example/base/", "a/b?c#d e").unwrap();
        assert_eq!(
            url.as_str(),
            "https://gw.example/base/v1/tasks/a%2Fb%3Fc%23d%20e/complete"
        );
    }

    #[tokio::test]
    async fn a_waiter_cap_429_never_ends_the_wait() {
        let refused = (
            429,
            json!({"error": {"type": "x", "message": "concurrency_cap: too many waiters"}}),
        );
        let mut replies = vec![refused; 12];
        replies.push((200, run("completed", true, Some("done"))));
        let (_script, url) = gateway(replies).await;
        let (runs, delegation) = clients(&url);
        tokio::time::pause();
        let got = wait_for_run(&runs, &delegation, view(run("running", false, None)))
            .await
            .unwrap();
        assert_eq!(got.result.as_deref(), Some("done"));
    }

    #[tokio::test]
    async fn giving_up_cancels_the_run_and_fails_the_parent() {
        let (script, url) =
            gateway(vec![(202, run("cancelled", true, None)), (200, json!({}))]).await;
        let (runs, delegation) = clients(&url);
        let http = reqwest::Client::new();
        abandon(
            &runs,
            &delegation,
            &http,
            (&url, "svc", "job-1"),
            Some("run-1"),
            "the gateway refused the request (500): internal",
        )
        .await;
        let seen = script.lock().unwrap().2.clone();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert_eq!(
            (seen[0].0.as_str(), seen[0].1.as_str()),
            ("POST", "/v1/agent-runs/run-1/cancel")
        );
        assert_eq!(
            (seen[1].0.as_str(), seen[1].1.as_str()),
            ("POST", "/v1/tasks/job-1/complete")
        );
        let body: serde_json::Value = serde_json::from_str(&seen[1].2).unwrap();
        assert_eq!(body["isError"], true);
        assert!(body["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("could not be awaited"));
    }
}
