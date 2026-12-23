//! A capability worker that runs one step of its task as a background agent run.
//!
//! Run it with `cargo run -p kubeclaw-capability-sdk --example background_runs --features gateway`, with
//! `KUBECLAW_GATEWAY_URL` (the broker's `kubeclaw-gateway` route), `KUBECLAW_SERVICE_TOKEN` (the capability's service token)
//! and `KUBECLAW_TASK_ID` (the external id of the task this worker is serving).
//!
//! The worker gets a task delegation, starts a run with an idempotency key derived from the task and the step (so a restarted
//! worker finds its run again instead of starting a second one), waits for it in 25 second long polls, reads the result and
//! completes the parent task with it. When the parent task ends first (cancelled, or past its deadline) every call answers
//! `TaskEnded`: the worker stops without retrying.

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

/// Long-polls the run until it is terminal. The gateway holds each request up to 25 seconds and returns early when the run
/// enters `waiting` (parked on an approval the user must decide): the worker logs that and keeps polling, because the run
/// resumes once the user decides. A run that is still going when the poll returns is read again.
async fn wait_for_run(
    runs: &AgentRuns,
    delegation: &TaskDelegation,
    mut run: RunView,
) -> Result<RunView, GatewayError> {
    // The approval last announced, so a run that stays parked is logged once, not on every poll.
    let mut announced: Option<String> = None;
    while !run.terminal {
        run = runs.get(delegation, &run.id, Some(MAX_RUN_WAIT)).await?;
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

/// Completes the parent task with the run's result. This route takes the service token itself, not the delegation.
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
    http.post(format!("{gateway_url}/v1/tasks/{external_id}/complete"))
        .header("x-kubeclaw-delegation", service_token)
        .json(&json!({"content": [{"type": "text", "text": text}], "isError": run.is_error.unwrap_or(false)}))
        .send()
        .await?
        .error_for_status()?;
    Ok(())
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

    let outcome = async {
        let started = start_with_retry(&runs, &delegation, &request).await?;
        wait_for_run(&runs, &delegation, started).await
    }
    .await;

    match outcome {
        Ok(run) => {
            println!(
                "run {} ended {} after {} model calls",
                run.id, run.status, run.model_calls
            );
            complete_task(&http, &gateway_url, &service_token, &external_id, &run).await?;
        }
        // The parent task is over (cancelled or past its deadline): its runs were cancelled with it and nothing can be completed.
        Err(GatewayError::TaskEnded) => {
            println!("the task ended before the run finished; stopping")
        }
        Err(e) => return Err(e.into()),
    }
    Ok(())
}
