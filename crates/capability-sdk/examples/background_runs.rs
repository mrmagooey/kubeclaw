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

/// Starts the run, sleeping and retrying while the gateway rate limits (`too_many_runs`, `concurrency_cap`).
async fn start_with_retry(
    runs: &AgentRuns,
    delegation: &TaskDelegation,
    req: &StartRun,
) -> Result<RunView, GatewayError> {
    loop {
        match runs.start(delegation, req).await {
            Ok(started) => return Ok(started.run),
            Err(GatewayError::RateLimited { retry_after }) => tokio::time::sleep(retry_after).await,
            Err(e) => return Err(e),
        }
    }
}

/// Long-polls the run until it is terminal. The gateway holds each request up to 25 seconds; a run that is still going when the
/// poll returns is read again.
async fn wait_for_run(
    runs: &AgentRuns,
    delegation: &TaskDelegation,
    mut run: RunView,
) -> Result<RunView, GatewayError> {
    while !run.terminal {
        run = runs.get(delegation, &run.id, Some(MAX_RUN_WAIT)).await?;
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
