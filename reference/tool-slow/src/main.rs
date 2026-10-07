//! Reference BACKGROUND tool vehicle (G5c e2e). Reads the stdin invocation, sleeps `arguments.seconds` (capped at
//! 600), optionally calls the workload gateway's chat route once per second while it sleeps when `arguments.llm` is
//! true (using the Job's delegation: KUBECLAW_CHAT_BASE_URL + KUBECLAW_DELEGATION_TOKEN), and prints ONE JSON value:
//! {"echoed": <arguments.echo>, "slept": <n>, "llm": null | [{"status": <http status>}, ...]}.
//! In `llm` mode it calls (and ticks) every 250 ms so a refusal lands well before a reaper tick could stop the pod.
//! NOTE: the plain-JSON output is accepted by the coordinator (which wraps it) but is NOT the recommended tool-result
//! shape (`{"content":[...]}`, see `reference/tool-http-get`); do not copy it as a contract.
//! SIGTERM ends the sleep at once (the Job is deleted on cancel / timeout). Like every reference tool this crate stands
//! in for a THIRD-PARTY tool: it depends on nothing of kubeclaw's.
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::Read;
use std::time::Duration;

const MAX_SECONDS: u64 = 600;
/// Ticks per second in `llm` mode (one chat call per tick); one otherwise.
const LLM_TICKS_PER_SECOND: u64 = 4;
/// The delegation header the gateway reads (must match the gateway; a third party gets it from published docs).
const DELEGATION_HEADER: &str = "x-kubeclaw-delegation";

#[derive(Deserialize)]
struct Invocation {
    arguments: Value,
}

fn cap_seconds(requested: u64) -> u64 {
    requested.min(MAX_SECONDS)
}

struct Env {
    chat_base_url: Option<String>,
    delegation: Option<String>,
}

/// One chat call; the HTTP status (or 0 on a transport error) is all the e2e needs.
async fn chat_once(client: &reqwest::Client, env: &Env) -> Value {
    let (Some(base), Some(token)) = (&env.chat_base_url, &env.delegation) else {
        return json!({"status": 0, "error": "no gateway env"});
    };
    let body = json!({"model": "fake-chat-1", "max_tokens": 8, "messages": [{"role": "user", "content": "hi"}]});
    match client
        .post(format!("{base}/v1/chat/completions"))
        .header(DELEGATION_HEADER, token)
        .json(&body)
        .send()
        .await
    {
        Ok(r) => {
            let status = r.status().as_u16();
            let text = r.text().await.unwrap_or_default();
            let code = serde_json::from_str::<Value>(&text).ok().and_then(|v| {
                v["error"]["message"]
                    .as_str()
                    .map(|m| m.split(':').next().unwrap_or("").to_string())
            });
            json!({"status": status, "error": code})
        }
        Err(_) => json!({"status": 0, "error": "transport"}),
    }
}

type Tick = std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>>;

/// `tick` is awaited once per loop turn (1 s, or 250 ms in `llm` mode, in `main`; instant in tests); it returns `true` on SIGTERM.
async fn run(inv: Invocation, env: Env, mut tick: impl FnMut() -> Tick) -> Value {
    let seconds = cap_seconds(inv.arguments["seconds"].as_u64().unwrap_or(0));
    let llm = inv.arguments["llm"].as_bool().unwrap_or(false);
    // The client is built lazily, only when `llm` is true: a future TLS-provider unification would panic in Client::new()
    // even when no LLM call is made.
    let client = llm.then(reqwest::Client::new);
    let mut calls = Vec::new();
    let per_second = if llm { LLM_TICKS_PER_SECOND } else { 1 };
    let mut ticks = 0;
    while ticks < seconds * per_second {
        if llm {
            let r = chat_once(client.as_ref().expect("built when llm"), &env).await;
            let refused = r["status"]
                .as_u64()
                .is_some_and(|s| s == 401 || s == 403 || s == 429);
            calls.push(r);
            if refused {
                break; // the task ended (or the budget is used up): stop, and report what we saw
            }
        }
        if tick().await {
            break; // SIGTERM
        }
        ticks += 1;
    }
    json!({"echoed": inv.arguments["echo"], "slept": ticks / per_second, "llm": if llm { Value::Array(calls) } else { Value::Null }})
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut raw = String::new();
    std::io::stdin().read_to_string(&mut raw)?;
    let inv: Invocation = serde_json::from_str(&raw)?;
    let env = Env {
        chat_base_url: std::env::var("KUBECLAW_CHAT_BASE_URL").ok(),
        delegation: std::env::var("KUBECLAW_DELEGATION_TOKEN").ok(),
    };
    let tick_every = if inv.arguments["llm"].as_bool().unwrap_or(false) {
        Duration::from_millis(1000 / LLM_TICKS_PER_SECOND)
    } else {
        Duration::from_secs(1)
    };
    let term = std::sync::Arc::new(tokio::sync::Mutex::new(tokio::signal::unix::signal(
        tokio::signal::unix::SignalKind::terminate(),
    )?));
    let out = run(inv, env, move || {
        let term = term.clone();
        Box::pin(async move {
            let mut t = term.lock().await;
            tokio::select! {
                _ = tokio::time::sleep(tick_every) => false,
                _ = t.recv() => true,
            }
        })
    })
    .await;
    println!("{out}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_wait() -> impl FnMut() -> Tick {
        || Box::pin(async { false })
    }

    #[test]
    fn seconds_are_capped_at_600() {
        assert_eq!(
            (
                cap_seconds(0),
                cap_seconds(15),
                cap_seconds(600),
                cap_seconds(601),
                cap_seconds(u64::MAX)
            ),
            (0, 15, 600, 600, 600)
        );
    }

    #[tokio::test]
    async fn it_echoes_and_prints_one_json_value() {
        let inv: Invocation =
            serde_json::from_value(json!({"arguments": {"seconds": 3, "echo": {"a": 1}}})).unwrap();
        let out = run(
            inv,
            Env {
                chat_base_url: None,
                delegation: None,
            },
            no_wait(),
        )
        .await;
        assert_eq!(out, json!({"echoed": {"a": 1}, "slept": 3, "llm": null}));
    }

    #[tokio::test]
    async fn with_llm_it_calls_the_gateway_with_the_delegation_each_tick_and_stops_when_refused() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/chat/completions"))
            .and(wiremock::matchers::header("x-kubeclaw-delegation", "tok"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({"id": "c"})))
            .up_to_n_times(2)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/chat/completions"))
            .respond_with(
                wiremock::ResponseTemplate::new(401)
                    .set_body_json(json!({"error": {"message": "task_ended: x"}})),
            )
            .mount(&server)
            .await;
        let inv: Invocation =
            serde_json::from_value(json!({"arguments": {"seconds": 10, "llm": true}})).unwrap();
        let out = run(
            inv,
            Env {
                chat_base_url: Some(server.uri()),
                delegation: Some("tok".into()),
            },
            no_wait(),
        )
        .await;
        let calls = out["llm"].as_array().unwrap();
        assert_eq!(
            calls
                .iter()
                .map(|c| c["status"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            vec![200, 200, 401],
            "stops at the first refusal"
        );
        assert_eq!(calls[2]["error"], "task_ended");
        assert_eq!(
            out["slept"], 0,
            "2 ticks of 250 ms is under a second: it did not sleep out the remaining 10 s"
        );
    }

    #[tokio::test]
    async fn sigterm_ends_the_sleep_at_once() {
        let inv: Invocation =
            serde_json::from_value(json!({"arguments": {"seconds": 600}})).unwrap();
        let out = run(
            inv,
            Env {
                chat_base_url: None,
                delegation: None,
            },
            || Box::pin(async { true }),
        )
        .await;
        assert_eq!(out["slept"], 0);
    }
}
