//! Reference BACKGROUND tool vehicle (G5c e2e). Reads the stdin invocation, sleeps `arguments.seconds` (capped at
//! 600), optionally calls the workload gateway's chat route once per second while it sleeps when `arguments.llm` is
//! true (using the Job's delegation: KUBECLAW_CHAT_BASE_URL + KUBECLAW_DELEGATION_TOKEN), and prints ONE JSON value:
//! {"echoed": <arguments.echo>, "slept": <n>, "llm": null | [{"status": <http status>}, ...]}.
//! In `llm` mode it calls (and ticks) every 250 ms so a refusal lands well before a reaper tick could stop the pod.
//! NOTE: the plain-JSON output is accepted by the coordinator (which wraps it) but is NOT the recommended tool-result
//! shape (`{"content":[...]}`, see `reference/tool-http-get`); do not copy it as a contract.
//! `arguments.scratch_bytes` writes that many bytes to `$TMPDIR/scratch.bin` (capped at 1 GiB) and a small file under
//! `$HOME/.cache/`, and `arguments.hold_seconds` then holds the file for up to that long in 1 s steps (SIGTERM ends the
//! hold and the tool still exits 0 with valid JSON: the scratch-eviction e2e depends on it); the output gains
//! `scratch: {tmpdir, home, written}` only when `scratch_bytes` is given.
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

/// The largest `scratch_bytes` honoured (1 GiB).
const MAX_SCRATCH_BYTES: u64 = 1 << 30;

fn cap_scratch_bytes(requested: u64) -> u64 {
    requested.min(MAX_SCRATCH_BYTES)
}

#[derive(Default)]
struct Env {
    chat_base_url: Option<String>,
    delegation: Option<String>,
    tmpdir: Option<String>,
    home: Option<String>,
}

/// Writes `bytes` of non-zero data to `<tmpdir>/scratch.bin` and `ok` to `<home>/.cache/probe` (creating `.cache`).
fn write_scratch(env: &Env, requested: u64) -> Value {
    let tmpdir = env.tmpdir.clone().unwrap_or_default();
    let home = env.home.clone().unwrap_or_default();
    let bytes = cap_scratch_bytes(requested);
    let result = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut f = std::fs::File::create(std::path::Path::new(&tmpdir).join("scratch.bin"))?;
        let chunk = vec![0xA5u8; 1 << 20];
        let mut left = bytes;
        while left > 0 {
            let n = left.min(chunk.len() as u64) as usize;
            f.write_all(&chunk[..n])?;
            left -= n as u64;
        }
        f.sync_all()?;
        let cache = std::path::Path::new(&home).join(".cache");
        std::fs::create_dir_all(&cache)?;
        std::fs::write(cache.join("probe"), b"ok")
    })();
    match result {
        Ok(()) => json!({"tmpdir": tmpdir, "home": home, "written": bytes}),
        Err(e) => json!({"tmpdir": tmpdir, "home": home, "written": 0, "error": e.to_string()}),
    }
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
    let scratch = inv.arguments["scratch_bytes"]
        .as_u64()
        .map(|b| write_scratch(&env, b));
    if scratch.is_some() {
        // Hold the file in 1 s steps; SIGTERM ends the hold (the tool then still prints valid JSON and exits 0).
        for _ in 0..cap_seconds(inv.arguments["hold_seconds"].as_u64().unwrap_or(0)) {
            if tick().await {
                break;
            }
        }
    }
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
    let mut out = json!({"echoed": inv.arguments["echo"], "slept": ticks / per_second, "llm": if llm { Value::Array(calls) } else { Value::Null }});
    if let Some(s) = scratch {
        out["scratch"] = s;
    }
    out
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut raw = String::new();
    std::io::stdin().read_to_string(&mut raw)?;
    let inv: Invocation = serde_json::from_str(&raw)?;
    let env = Env {
        chat_base_url: std::env::var("KUBECLAW_CHAT_BASE_URL").ok(),
        delegation: std::env::var("KUBECLAW_DELEGATION_TOKEN").ok(),
        tmpdir: std::env::var("TMPDIR").ok(),
        home: std::env::var("HOME").ok(),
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
            Env::default(),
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
                ..Env::default()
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
            Env::default(),
            || Box::pin(async { true }),
        )
        .await;
        assert_eq!(out["slept"], 0);
    }

    fn scratch_env(tag: &str) -> (Env, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("tool-slow-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("tmp")).unwrap();
        std::fs::create_dir_all(root.join("home")).unwrap();
        (
            Env {
                tmpdir: Some(root.join("tmp").to_string_lossy().into_owned()),
                home: Some(root.join("home").to_string_lossy().into_owned()),
                ..Env::default()
            },
            root,
        )
    }

    #[tokio::test]
    async fn scratch_bytes_writes_the_file_creates_home_cache_and_reports() {
        let (env, root) = scratch_env("write");
        let inv: Invocation =
            serde_json::from_value(json!({"arguments": {"scratch_bytes": 3_000_000}})).unwrap();
        let out = run(inv, env, no_wait()).await;
        assert_eq!(std::fs::metadata(root.join("tmp/scratch.bin")).unwrap().len(), 3_000_000);
        assert_eq!(std::fs::read(root.join("home/.cache/probe")).unwrap(), b"ok");
        assert_eq!(out["scratch"]["written"], 3_000_000);
        assert_eq!(out["scratch"]["tmpdir"], json!(root.join("tmp").to_string_lossy().to_string()));
        assert_eq!(out["scratch"]["home"], json!(root.join("home").to_string_lossy().to_string()));
        assert!(out["scratch"].get("error").is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn without_scratch_bytes_the_output_has_no_scratch_key_and_nothing_is_written() {
        let (env, root) = scratch_env("none");
        let inv: Invocation = serde_json::from_value(json!({"arguments": {"seconds": 1}})).unwrap();
        let out = run(inv, env, no_wait()).await;
        assert!(out.get("scratch").is_none(), "{out}");
        assert!(!root.join("tmp/scratch.bin").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn a_write_failure_is_reported_not_a_panic() {
        let env = Env {
            tmpdir: Some("/nonexistent-tool-slow-dir".into()),
            home: Some("/nonexistent-tool-slow-home".into()),
            ..Env::default()
        };
        let inv: Invocation = serde_json::from_value(json!({"arguments": {"scratch_bytes": 10}})).unwrap();
        let out = run(inv, env, no_wait()).await;
        assert_eq!(out["scratch"]["written"], 0);
        assert!(out["scratch"]["error"].as_str().is_some(), "{out}");
    }

    #[test]
    fn scratch_bytes_are_capped_at_one_gibibyte() {
        assert_eq!(
            (cap_scratch_bytes(0), cap_scratch_bytes(5), cap_scratch_bytes(1 << 30), cap_scratch_bytes(u64::MAX)),
            (0, 5, 1 << 30, 1 << 30)
        );
    }

    #[tokio::test]
    async fn hold_seconds_ticks_once_per_second_and_sigterm_ends_the_hold() {
        let (env, root) = scratch_env("hold");
        let ticks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let t = ticks.clone();
        let inv: Invocation =
            serde_json::from_value(json!({"arguments": {"scratch_bytes": 10, "hold_seconds": 5}})).unwrap();
        run(inv, env, move || {
            let t = t.clone();
            Box::pin(async move {
                t.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                false
            })
        })
        .await;
        assert_eq!(ticks.load(std::sync::atomic::Ordering::SeqCst), 5, "one tick per held second");
        // SIGTERM on the 2nd tick ends the hold: the tool still prints its JSON and returns normally (it exits 0).
        let (env, root2) = scratch_env("hold2");
        let ticks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let t = ticks.clone();
        let inv: Invocation =
            serde_json::from_value(json!({"arguments": {"scratch_bytes": 10, "hold_seconds": 100}})).unwrap();
        let out = run(inv, env, move || {
            let t = t.clone();
            Box::pin(async move { t.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1 >= 2 })
        })
        .await;
        assert_eq!(ticks.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(out["scratch"]["written"], 10, "valid output after SIGTERM: exit 0, the eviction scenario");
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(root2);
    }
}
