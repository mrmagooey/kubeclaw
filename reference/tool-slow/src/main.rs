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
//! `arguments.introspect: true` adds `introspect: {uid, gid, groups, shm_bytes, tmp, workspace, broker}` (the
//! tool-pod-small e2e: who am I, how big is /dev/shm, can I write /tmp and the workspace, can I read the init
//! container's manifest, did my token reach the broker).
//! `arguments.fetch_attachment: "<handle>"` adds `attachment: {status, mime, size, sha256}` (or `{status, error}`): one GET of
//! `$KUBECLAW_GATEWAY_URL/v1/attachments/<handle>` with the Job's delegation (the manifest must declare `uses.attachments`).
//! `arguments.report = {note?, output_bytes?, print_oversize?}` (docs/specs/2026-10-30-v2-task-progress-and-output.md 5): one
//! progress POST, deterministic UTF-8 output uploaded in 4 MiB chunks and finished; every request retries on `503` per the
//! published rule; the output gains `report: {progress_status, chunks, finish_status, finish_ok, retries_503, resumed}`.
//! SIGTERM ends the sleep at once (the Job is deleted on cancel / timeout). Like every reference tool this crate stands
//! in for a INDEPENDENT tool: it depends on nothing of kubeclaw's.
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::time::Duration;

const MAX_SECONDS: u64 = 600;
/// Ticks per second in `llm` mode (one chat call per tick); one otherwise.
const LLM_TICKS_PER_SECOND: u64 = 4;
/// The delegation header the gateway reads (must match the gateway; an outside author gets it from published docs).
const DELEGATION_HEADER: &str = "x-kubeclaw-delegation";

#[derive(Deserialize)]
struct Invocation {
    arguments: Value,
    #[serde(default)]
    workspace: Option<String>,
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
    gateway_url: Option<String>,
    chat_base_url: Option<String>,
    delegation: Option<String>,
    tmpdir: Option<String>,
    home: Option<String>,
    base_url: Option<String>,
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

/// The capability-token file and header (an independent tool gets both from published docs; deliberately literals here).
const TOKEN_PATH: &str = "/var/run/kubeclaw/token";
const TOKEN_HEADER: &str = "x-kubeclaw-token";

/// Real uid, real gid and supplementary groups from the text of `/proc/self/status`; `None` when a field is absent or
/// unparsable (a failed measurement is never reported as a plausible id).
fn parse_ids(status: &str) -> (Option<u32>, Option<u32>, Vec<u32>) {
    let field = |key: &str| status.lines().find_map(|l| l.strip_prefix(key)).unwrap_or("");
    let first = |key: &str| field(key).split_whitespace().next().and_then(|n| n.parse().ok());
    let groups = field("Groups:").split_whitespace().filter_map(|n| n.parse().ok()).collect();
    (first("Uid:"), first("Gid:"), groups)
}

/// Size in bytes of the filesystem at `path` (`statfs`: blocks x block size); `None` when `statfs` fails.
fn fs_size_bytes(path: &str) -> Option<u64> {
    let c = std::ffi::CString::new(path).ok()?;
    let mut s = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: `c` is NUL-terminated and `s` is only read after a successful statfs wrote it.
    if unsafe { libc::statfs(c.as_ptr(), s.as_mut_ptr()) } != 0 {
        return None;
    }
    let s = unsafe { s.assume_init() };
    Some((s.f_blocks as u64) * (s.f_bsize as u64))
}

/// Writes and reads back a small file in `dir`.
fn probe_write(dir: &str) -> Value {
    let path = std::path::Path::new(dir).join("introspect-probe");
    match std::fs::write(&path, b"ok").and_then(|()| std::fs::read(&path)) {
        Ok(b) if b == b"ok" => json!({"ok": true}),
        Ok(_) => json!({"ok": false, "error": "read back differs"}),
        Err(e) => json!({"ok": false, "error": e.to_string()}),
    }
}

/// Reads `<workspace>/attachments/manifest.json` (written by the init container): whether it was readable, how many entries
/// it has, and the uid that owns it (the init container's uid).
fn read_manifest(workspace: &str) -> Value {
    let p = std::path::Path::new(workspace).join("attachments/manifest.json");
    match std::fs::read_to_string(&p) {
        Ok(text) => json!({
            "read": true,
            "entries": serde_json::from_str::<Value>(&text).ok().and_then(|v| v.as_array().map(Vec::len)),
            "owner_uid": std::fs::metadata(&p).ok().map(|m| m.uid()),
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({"read": false, "absent": true}),
        Err(e) => json!({"read": false, "error": e.to_string()}),
    }
}

/// One GET of `<base>/get` with the capability token read from `token_path`: the status (0 on any failure) and the
/// token length. A 200 proves the token file was readable by this process AND accepted by the broker.
async fn broker_get(base: Option<&str>, token_path: &str) -> Value {
    let Some(base) = base else { return json!({"status": 0, "token_len": 0, "error": "no HTTP_GET_BASE_URL"}) };
    let token = match std::fs::read_to_string(token_path) {
        Ok(t) => t.trim().to_string(),
        Err(e) => return json!({"status": 0, "token_len": 0, "error": format!("reading the token: {e}")}),
    };
    let client = match reqwest::Client::builder().timeout(Duration::from_secs(10)).build() {
        Ok(c) => c,
        Err(e) => return json!({"status": 0, "token_len": token.len(), "error": e.to_string()}),
    };
    match client.get(format!("{base}/get")).header(TOKEN_HEADER, &token).send().await {
        Ok(r) => json!({"status": r.status().as_u16(), "token_len": token.len()}),
        Err(_) => json!({"status": 0, "token_len": token.len(), "error": "transport"}),
    }
}

async fn introspect(env: &Env, workspace: Option<&str>) -> Value {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let (uid, gid, groups) = parse_ids(&status);
    json!({
        "uid": uid, "gid": gid, "groups": groups,
        "shm_bytes": fs_size_bytes("/dev/shm"),
        "tmp": probe_write(env.tmpdir.as_deref().unwrap_or("/tmp")),
        "workspace": workspace.map(|w| json!({"write": probe_write(w), "manifest": read_manifest(w)})),
        "broker": broker_get(env.base_url.as_deref(), TOKEN_PATH).await,
    })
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

/// `arguments.fetch_attachment: "<handle>"` (attachment handles): ONE GET of `<KUBECLAW_GATEWAY_URL>/v1/attachments/<handle>` with
/// the Job's delegation. Reports `{status, mime, size, sha256}` on 200 and `{status, error: <code>}` otherwise (`status` 0 = never
/// got an answer); the bytes are hashed, never printed.
async fn fetch_attachment(env: &Env, handle: &str) -> Value {
    use sha2::Digest;
    let (Some(base), Some(token)) = (&env.gateway_url, &env.delegation) else {
        return json!({"status": 0, "error": "no gateway env"});
    };
    if handle.is_empty() || !handle.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return json!({"status": 0, "error": "invalid handle"});
    }
    let client = match reqwest::Client::builder().timeout(Duration::from_secs(20)).build() {
        Ok(c) => c,
        Err(e) => return json!({"status": 0, "error": e.to_string()}),
    };
    let resp = match client.get(format!("{base}/v1/attachments/{handle}")).header(DELEGATION_HEADER, token).send().await {
        Ok(r) => r,
        Err(_) => return json!({"status": 0, "error": "transport"}),
    };
    let status = resp.status().as_u16();
    let mime = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).map(str::to_string);
    let Ok(body) = resp.bytes().await else {
        return json!({"status": 0, "error": "unreadable body"});
    };
    if status == 200 {
        return json!({"status": status, "mime": mime, "size": body.len(), "sha256": format!("{:x}", sha2::Sha256::digest(&body))});
    }
    let code = serde_json::from_slice::<Value>(&body).ok().and_then(|v| v["error"]["message"].as_str().map(|m| m.split(':').next().unwrap_or("").to_string()));
    json!({"status": status, "error": code})
}

/// One chunk of the upload (the published limit: the coordinator refuses a body over 4 MiB).
const OUTPUT_CHUNK_BYTES: usize = 4 * 1024 * 1024;
/// The most `report.output_bytes` honoured (the operator cap's hard maximum).
const MAX_OUTPUT_BYTES: u64 = 64 * 1024 * 1024;
/// The published retry rule for `503` (and the reference for every tool author): sleep `Retry-After` (5 s when absent), at most
/// this many attempts per request, then report the failure.
const MAX_ATTEMPTS: u32 = 12;
const DEFAULT_RETRY_AFTER: Duration = Duration::from_secs(5);
/// A `409 offset_mismatch` is resumed at the returned size at most this often (a protocol bug must not loop).
const MAX_RESUMES: u32 = 3;

type Pause = std::sync::Arc<dyn Fn(Duration) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync>;

fn real_pause() -> Pause {
    std::sync::Arc::new(|d| Box::pin(tokio::time::sleep(d)))
}

/// Deterministic UTF-8 (ASCII) output: line `n` is `format!("{n:015}\n")` (16 bytes), so any cut is valid UTF-8 and any slice is
/// computable from its offset alone.
pub(crate) fn output_slice(offset: u64, len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    let mut pos = offset;
    while out.len() < len {
        let line = format!("{:015}\n", pos / 16);
        let skip = (pos % 16) as usize;
        let take = (len - out.len()).min(16 - skip);
        out.extend_from_slice(&line.as_bytes()[skip..skip + take]);
        pos += take as u64;
    }
    out
}

#[derive(Default)]
struct ReportStats {
    retries_503: u32,
    chunks: u32,
    resumed: u32,
}

struct Reply {
    status: u16,
    retry_after: Option<Duration>,
    body: Value,
}

/// One POST with the 503 retry loop (spec D13, a requirement): `Err` only for a transport failure.
async fn post_retrying(
    client: &reqwest::Client,
    url: &str,
    token: &str,
    content_type: &str,
    body: Vec<u8>,
    pause: &Pause,
    stats: &mut ReportStats,
) -> Result<Reply, String> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        let resp = client
            .post(url)
            .header(DELEGATION_HEADER, token)
            .header("content-type", content_type)
            .body(body.clone())
            .send()
            .await
            .map_err(|_| "transport".to_string())?;
        let status = resp.status().as_u16();
        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(Duration::from_secs);
        let text = resp.text().await.unwrap_or_default();
        if status == 503 && attempt < MAX_ATTEMPTS {
            stats.retries_503 += 1;
            pause(retry_after.unwrap_or(DEFAULT_RETRY_AFTER)).await;
            continue;
        }
        return Ok(Reply { status, retry_after, body: serde_json::from_str(&text).unwrap_or(Value::Null) });
    }
}

/// `arguments.report`: the progress note, then the output upload. Never panics and never hides a refusal: every status is reported.
async fn report(env: &Env, spec: &Value, pause: &Pause) -> Value {
    let (Some(base), Some(token)) = (&env.gateway_url, &env.delegation) else {
        return json!({"error": "no gateway env"});
    };
    let client = match reqwest::Client::builder().timeout(Duration::from_secs(60)).build() {
        Ok(c) => c,
        Err(e) => return json!({"error": e.to_string()}),
    };
    let mut stats = ReportStats::default();
    let mut error: Option<String> = None;
    let mut progress_status = Value::Null;
    let mut finish_status = Value::Null;
    let mut finish_ok = false;
    if let Some(note) = spec["note"].as_str() {
        let url = format!("{base}/v1/tasks/self/progress");
        let body = json!({"note": note}).to_string().into_bytes();
        let mut status = 0;
        match post_retrying(&client, &url, token, "application/json", body.clone(), pause, &mut stats).await {
            Ok(first) if first.status == 429 => {
                // the published rule: sleep Retry-After and retry ONCE
                pause(first.retry_after.unwrap_or(Duration::from_secs(1))).await;
                status = match post_retrying(&client, &url, token, "application/json", body, pause, &mut stats).await {
                    Ok(second) => second.status,
                    Err(_) => 0,
                };
            }
            Ok(first) => status = first.status,
            Err(_) => {}
        }
        progress_status = json!(status);
    }
    if let Some(total) = spec["output_bytes"].as_u64().map(|n| n.min(MAX_OUTPUT_BYTES)) {
        let mut offset = 0u64;
        let mut failed = false;
        while offset < total && !failed {
            let len = (total - offset).min(OUTPUT_CHUNK_BYTES as u64) as usize;
            let url = format!("{base}/v1/tasks/self/output?offset={offset}");
            match post_retrying(&client, &url, token, "text/plain; charset=utf-8", output_slice(offset, len), pause, &mut stats).await {
                Ok(r) if r.status == 200 => {
                    offset += len as u64;
                    stats.chunks += 1;
                }
                Ok(r) if r.status == 409 && r.body["code"] == "offset_mismatch" && stats.resumed < MAX_RESUMES => {
                    match r.body["size"].as_u64().filter(|s| *s <= total) {
                        Some(size) => {
                            offset = size;
                            stats.resumed += 1;
                        }
                        None => {
                            error = Some("offset_mismatch with a size beyond the output".into());
                            failed = true;
                        }
                    }
                }
                Ok(r) => {
                    error = Some(format!("chunk at {offset} answered {}", r.status));
                    failed = true;
                }
                Err(e) => {
                    error = Some(format!("chunk at {offset}: {e}"));
                    failed = true;
                }
            }
        }
        if !failed {
            let url = format!("{base}/v1/tasks/self/output/finish");
            match post_retrying(&client, &url, token, "application/json", Vec::new(), pause, &mut stats).await {
                Ok(r) => {
                    finish_status = json!(r.status);
                    // a second finish (the first response was lost) is success
                    finish_ok = r.status == 200 || (r.status == 409 && r.body["code"] == "already_finished");
                    if !finish_ok {
                        error = Some(format!("finish answered {}", r.status));
                    }
                }
                Err(e) => {
                    finish_status = json!(0);
                    error = Some(format!("finish: {e}"));
                }
            }
        }
    }
    let mut out = json!({
        "progress_status": progress_status, "chunks": stats.chunks, "finish_status": finish_status, "finish_ok": finish_ok,
        "retries_503": stats.retries_503, "resumed": stats.resumed,
    });
    if let Some(e) = error {
        out["error"] = json!(e);
    }
    out
}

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
    if inv.arguments["introspect"].as_bool().unwrap_or(false) {
        out["introspect"] = introspect(&env, inv.workspace.as_deref()).await;
    }
    if let Some(handle) = inv.arguments["fetch_attachment"].as_str() {
        out["attachment"] = fetch_attachment(&env, handle).await;
    }
    if let Some(spec) = inv.arguments.get("report").filter(|v| v.is_object()) {
        out["report"] = report(&env, spec, &real_pause()).await;
        if spec["print_oversize"].as_bool().unwrap_or(false) {
            // a JSON value over the 8 MiB log cap: exercises the platform's result precedence (spec 4.6)
            out["pad"] = json!("x".repeat(8 * 1024 * 1024 + 1));
        }
    }
    out
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut raw = String::new();
    std::io::stdin().read_to_string(&mut raw)?;
    let inv: Invocation = serde_json::from_str(&raw)?;
    let env = Env {
        gateway_url: std::env::var("KUBECLAW_GATEWAY_URL").ok(),
        chat_base_url: std::env::var("KUBECLAW_CHAT_BASE_URL").ok(),
        delegation: std::env::var("KUBECLAW_DELEGATION_TOKEN").ok(),
        tmpdir: std::env::var("TMPDIR").ok(),
        home: std::env::var("HOME").ok(),
        base_url: std::env::var("HTTP_GET_BASE_URL").ok(),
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
    use std::sync::{Arc, Mutex};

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

    #[test]
    fn parse_ids_reads_the_real_ids_and_supplementary_groups_and_returns_none_when_absent() {
        let status = "Name:\ttool\nUid:\t1000\t1000\t1000\t1000\nGid:\t2000\t2000\t2000\t2000\nGroups:\t2000 3000 \n";
        assert_eq!(parse_ids(status), (Some(1000), Some(2000), vec![2000, 3000]));
        assert_eq!(
            parse_ids("Uid:\t65532\t65532\t65532\t65532\nGid:\t65532\t0\t0\t0\nGroups:\t\n"),
            (Some(65532), Some(65532), vec![])
        );
        assert_eq!(parse_ids(""), (None, None, vec![]), "an unreadable status is None, never a plausible id");
        assert_eq!(parse_ids("Uid:\tx\nGid:\t\n"), (None, None, vec![]));
    }

    #[test]
    fn fs_size_bytes_measures_a_real_mount_and_is_none_for_a_missing_path() {
        let n = fs_size_bytes("/dev/shm").or_else(|| fs_size_bytes("/tmp")).expect("statfs works on a Linux host");
        assert!(n > 0);
        assert_eq!(fs_size_bytes("/nonexistent-tool-slow-path"), None);
    }

    #[test]
    fn probe_write_reports_ok_in_a_writable_dir_and_the_error_in_a_missing_one() {
        let (_env, root) = scratch_env("probe");
        assert_eq!(probe_write(&root.join("tmp").to_string_lossy()), json!({"ok": true}));
        let bad = probe_write("/nonexistent-tool-slow-dir");
        assert_eq!(bad["ok"], false);
        assert!(bad["error"].as_str().is_some(), "{bad}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn read_manifest_reports_the_entries_and_the_owner_uid_and_absent_when_there_is_none() {
        use std::os::unix::fs::MetadataExt;
        let (_env, root) = scratch_env("manifest");
        let ws = root.join("home"); // any writable dir stands in for the workspace
        let ws_s = ws.to_string_lossy().to_string();
        assert_eq!(read_manifest(&ws_s), json!({"read": false, "absent": true}));
        std::fs::create_dir_all(ws.join("attachments")).unwrap();
        std::fs::write(ws.join("attachments/manifest.json"), br#"[{"mime":"image/png"}]"#).unwrap();
        let me = std::fs::metadata(ws.join("attachments/manifest.json")).unwrap().uid();
        assert_eq!(read_manifest(&ws_s), json!({"read": true, "entries": 1, "owner_uid": me}));
        std::fs::write(ws.join("attachments/manifest.json"), b"not json").unwrap();
        let bad = read_manifest(&ws_s);
        assert_eq!(bad["read"], true);
        assert_eq!(bad["entries"], serde_json::Value::Null, "unparsable content is null, not zero entries");
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn broker_get_sends_the_token_in_the_capability_header_and_reports_the_status() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/get"))
            .and(wiremock::matchers::header("x-kubeclaw-token", "tok-123"))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let (_env, root) = scratch_env("broker");
        let token = root.join("tmp/token");
        std::fs::write(&token, "tok-123\n").unwrap();
        let ok = broker_get(Some(&server.uri()), &token.to_string_lossy()).await;
        assert_eq!(ok, json!({"status": 200, "token_len": 7}));
        // A wrong token is not matched by the mock: wiremock answers 404, which must surface as a status.
        std::fs::write(&token, "other").unwrap();
        let wrong = broker_get(Some(&server.uri()), &token.to_string_lossy()).await;
        assert_eq!(wrong["status"], 404);
        // An unreadable token file or a missing base URL is status 0 with an error, never a plausible 200.
        let missing = broker_get(Some(&server.uri()), "/nonexistent-token").await;
        assert_eq!((missing["status"].clone(), missing["token_len"].clone()), (json!(0), json!(0)));
        assert!(missing["error"].as_str().is_some());
        assert_eq!(broker_get(None, &token.to_string_lossy()).await["status"], 0);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn introspect_adds_the_measurements_only_when_asked() {
        let (env, root) = scratch_env("introspect");
        let ws = root.join("home");
        let inv: Invocation = serde_json::from_value(
            json!({"arguments": {"introspect": true}, "workspace": ws.to_string_lossy()}),
        )
        .unwrap();
        let out = run(inv, env, no_wait()).await;
        let i = &out["introspect"];
        assert!(i["uid"].is_u64() && i["gid"].is_u64(), "{i}");
        assert!(i["groups"].is_array());
        assert_eq!(i["tmp"], json!({"ok": true}));
        assert_eq!(i["workspace"]["write"], json!({"ok": true}));
        assert_eq!(i["workspace"]["manifest"], json!({"read": false, "absent": true}));
        assert_eq!(i["broker"]["status"], 0, "no HTTP_GET_BASE_URL in this env");
        // Without `introspect` the output has no such key (the exact-output tests rely on it), and with no workspace
        // in the invocation the workspace probe is null.
        let (env, root2) = scratch_env("introspect2");
        let none: Invocation = serde_json::from_value(json!({"arguments": {"seconds": 0}})).unwrap();
        assert!(run(none, env, no_wait()).await.get("introspect").is_none());
        let (env, root3) = scratch_env("introspect3");
        let no_ws: Invocation = serde_json::from_value(json!({"arguments": {"introspect": true}})).unwrap();
        assert_eq!(run(no_ws, env, no_wait()).await["introspect"]["workspace"], serde_json::Value::Null);
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(root2);
        let _ = std::fs::remove_dir_all(root3);
    }

    #[tokio::test]
    async fn fetch_attachment_reports_status_size_sha256_and_mime_and_never_prints_bytes() {
        use sha2::Digest;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/v1/attachments/att_0123456789ab"))
            .and(wiremock::matchers::header("x-kubeclaw-delegation", "tok"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_raw(b"hello pdf".to_vec(), "application/pdf"))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/v1/attachments/att_000000000000"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_json(json!({"type": "error", "error": {"type": "not_found_error", "message": "attachment_not_found: x"}})))
            .mount(&server)
            .await;
        let env = || Env { gateway_url: Some(server.uri()), delegation: Some("tok".into()), ..Default::default() };
        let inv = |h: &str| -> Invocation { serde_json::from_value(json!({"arguments": {"fetch_attachment": h}})).unwrap() };
        let out = run(inv("att_0123456789ab"), env(), no_wait()).await;
        assert_eq!(out["attachment"], json!({"status": 200, "mime": "application/pdf", "size": 9, "sha256": format!("{:x}", sha2::Sha256::digest(b"hello pdf"))}));
        assert!(!out.to_string().contains("hello pdf"));
        let out = run(inv("att_000000000000"), env(), no_wait()).await;
        assert_eq!(out["attachment"], json!({"status": 404, "error": "attachment_not_found"}));
        // Control / absence: without the argument the output has no `attachment` key; without the env it is reported, not guessed.
        let plain: Invocation = serde_json::from_value(json!({"arguments": {}})).unwrap();
        assert!(run(plain, env(), no_wait()).await.get("attachment").is_none());
        let out = run(inv("att_0123456789ab"), Env::default(), no_wait()).await;
        assert_eq!(out["attachment"]["status"], 0);
        let out = run(inv("../x"), env(), no_wait()).await;
        assert_eq!(out["attachment"]["status"], 0, "a path-like handle is never sent");
    }

    fn recording_pause() -> (Pause, Arc<Mutex<Vec<Duration>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let l = log.clone();
        let pause: Pause = Arc::new(move |d| {
            l.lock().unwrap().push(d);
            Box::pin(async {})
        });
        (pause, log)
    }

    fn env_for(server: &wiremock::MockServer) -> Env {
        Env { gateway_url: Some(server.uri()), delegation: Some("tok".into()), ..Env::default() }
    }

    fn ok_json(status: u16, body: Value) -> wiremock::ResponseTemplate {
        wiremock::ResponseTemplate::new(status).set_body_json(body)
    }

    const MIB: usize = 1024 * 1024;

    #[test]
    fn output_slice_is_deterministic_ascii_and_concatenates_at_any_cut() {
        let whole = output_slice(0, 100);
        assert_eq!(&whole[..16], b"000000000000000\n");
        assert_eq!(&whole[16..32], b"000000000000001\n");
        assert!(whole.iter().all(u8::is_ascii));
        for cut in [1usize, 15, 16, 17, 50, 99] {
            let joined = [output_slice(0, cut), output_slice(cut as u64, 100 - cut)].concat();
            assert_eq!(joined, whole, "cut at {cut}");
        }
        assert_eq!(output_slice(4 * MIB as u64, 16), b"000000000262144\n".to_vec(), "line 262144 starts at 4 MiB");
    }

    #[tokio::test]
    async fn progress_429_sleeps_retry_after_and_retries_once() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/tasks/self/progress"))
            .and(wiremock::matchers::header("x-kubeclaw-delegation", "tok"))
            .respond_with(ok_json(429, json!({"error": {"message": "task_progress_rate_limited: x"}})).insert_header("retry-after", "3"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/tasks/self/progress"))
            .respond_with(ok_json(200, json!({"status": "recorded", "task_id": "t"})))
            .mount(&server)
            .await;
        let (pause, log) = recording_pause();
        let r = report(&env_for(&server), &json!({"note": "scanned 3 of 12"}), &pause).await;
        assert_eq!((r["progress_status"].clone(), r["chunks"].clone(), r["finish_status"].clone()), (json!(200), json!(0), Value::Null));
        assert_eq!(*log.lock().unwrap(), vec![Duration::from_secs(3)]);
        let bodies: Vec<Value> = server.received_requests().await.unwrap().iter().map(|q| serde_json::from_slice(&q.body).unwrap()).collect();
        assert_eq!(bodies, vec![json!({"note": "scanned 3 of 12"}); 2], "the same note, twice");
        // a refusal is reported, never hidden (the e2e not_declared case): 403 once, no retry
        let refused = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any()).respond_with(ok_json(403, json!({"error": {"message": "not_declared: x"}}))).mount(&refused).await;
        let r = report(&env_for(&refused), &json!({"note": "n"}), &recording_pause().0).await;
        assert_eq!(r["progress_status"], 403);
        assert_eq!(refused.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn output_is_uploaded_in_4_mib_chunks_in_order_then_finished() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/tasks/self/output"))
            .respond_with(ok_json(200, json!({"status": "staged"})))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/tasks/self/output/finish"))
            .respond_with(ok_json(200, json!({"status": "finished"})))
            .mount(&server)
            .await;
        let r = report(&env_for(&server), &json!({"output_bytes": 9 * MIB}), &recording_pause().0).await;
        assert_eq!((r["chunks"].clone(), r["finish_status"].clone(), r["finish_ok"].clone(), r["retries_503"].clone()), (json!(3), json!(200), json!(true), json!(0)));
        let reqs = server.received_requests().await.unwrap();
        let chunks: Vec<_> = reqs.iter().filter(|q| q.url.path() == "/v1/tasks/self/output").collect();
        assert_eq!(chunks.iter().map(|q| q.url.query().unwrap().to_string()).collect::<Vec<_>>(), ["offset=0", "offset=4194304", "offset=8388608"]);
        assert_eq!(chunks.iter().map(|q| q.body.len()).collect::<Vec<_>>(), [4 * MIB, 4 * MIB, MIB]);
        assert!(chunks.iter().all(|q| q.headers.get("content-type").unwrap().to_str().unwrap() == "text/plain; charset=utf-8"));
        let all: Vec<u8> = chunks.iter().flat_map(|q| q.body.clone()).collect();
        assert_eq!(all, output_slice(0, 9 * MIB), "the bytes are the deterministic text");
        assert_eq!(reqs.last().unwrap().url.path(), "/v1/tasks/self/output/finish");
        // the cap: 100 MiB is clamped to 64 MiB (16 chunks)
        let big = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any()).respond_with(ok_json(200, json!({}))).mount(&big).await;
        let r = report(&env_for(&big), &json!({"output_bytes": 100 * MIB}), &recording_pause().0).await;
        assert_eq!(r["chunks"], 16);
    }

    #[tokio::test]
    async fn a_503_on_a_chunk_and_on_finish_is_retried_after_retry_after_and_succeeds() {
        let server = wiremock::MockServer::start().await;
        for (path, retry) in [("/v1/tasks/self/output", Some("7")), ("/v1/tasks/self/output/finish", None)] {
            let mut busy = ok_json(503, json!({"error": {"message": "output_busy: x"}}));
            if let Some(r) = retry {
                busy = busy.insert_header("retry-after", r);
            }
            wiremock::Mock::given(wiremock::matchers::path(path)).respond_with(busy).up_to_n_times(1).mount(&server).await;
            wiremock::Mock::given(wiremock::matchers::path(path)).respond_with(ok_json(200, json!({"status": "ok"}))).mount(&server).await;
        }
        let (pause, log) = recording_pause();
        let r = report(&env_for(&server), &json!({"output_bytes": 1000}), &pause).await;
        assert_eq!((r["chunks"].clone(), r["finish_ok"].clone(), r["retries_503"].clone()), (json!(1), json!(true), json!(2)));
        assert_eq!(*log.lock().unwrap(), vec![Duration::from_secs(7), Duration::from_secs(5)], "Retry-After, then the 5 s default when absent");
    }

    #[tokio::test]
    async fn twelve_consecutive_503s_report_the_failure_and_stop() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any()).respond_with(ok_json(503, json!({}))).mount(&server).await;
        let (pause, log) = recording_pause();
        let r = report(&env_for(&server), &json!({"output_bytes": 1000}), &pause).await;
        assert_eq!(server.received_requests().await.unwrap().len(), 12, "12 attempts, no 13th");
        assert_eq!((r["chunks"].clone(), r["finish_status"].clone(), r["finish_ok"].clone()), (json!(0), Value::Null, json!(false)));
        assert_eq!(r["retries_503"], 11);
        assert_eq!(log.lock().unwrap().len(), 11);
        assert!(r["error"].is_string(), "the failure is reported: {r}");
    }

    #[tokio::test]
    async fn offset_mismatch_resumes_from_the_returned_size_and_already_finished_on_finish_is_success() {
        let server = wiremock::MockServer::start().await;
        // the first chunk's response was lost: the coordinator already holds the first 4 MiB and says so
        wiremock::Mock::given(wiremock::matchers::path("/v1/tasks/self/output"))
            .and(wiremock::matchers::query_param("offset", "0"))
            .respond_with(ok_json(409, json!({"code": "offset_mismatch", "size": 4 * MIB})))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::path("/v1/tasks/self/output"))
            .and(wiremock::matchers::query_param("offset", "4194304"))
            .respond_with(ok_json(200, json!({"status": "staged"})))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::path("/v1/tasks/self/output/finish"))
            .respond_with(ok_json(409, json!({"code": "already_finished"})))
            .mount(&server)
            .await;
        let r = report(&env_for(&server), &json!({"output_bytes": 5 * MIB}), &recording_pause().0).await;
        assert_eq!((r["resumed"].clone(), r["chunks"].clone(), r["finish_ok"].clone()), (json!(1), json!(1), json!(true)));
        let reqs = server.received_requests().await.unwrap();
        let second = reqs.iter().find(|q| q.url.query() == Some("offset=4194304")).unwrap();
        assert_eq!(second.body, output_slice(4 * MIB as u64, MIB), "resumed with the bytes at the returned size");
        // a nonsensical size (beyond the total) is a failure, not a loop
        let bad = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any()).respond_with(ok_json(409, json!({"code": "offset_mismatch", "size": 99 * MIB}))).mount(&bad).await;
        let r = report(&env_for(&bad), &json!({"output_bytes": MIB}), &recording_pause().0).await;
        assert_eq!(r["finish_ok"], false);
        assert!(bad.received_requests().await.unwrap().len() <= 2);
    }

    #[tokio::test]
    async fn run_adds_the_report_and_print_oversize_makes_the_value_larger_than_the_log_cap() {
        let inv: Invocation = serde_json::from_value(json!({"arguments": {"seconds": 0, "echo": 1, "report": {"print_oversize": true}}})).unwrap();
        let out = run(inv, Env::default(), no_wait()).await;
        assert!(out["pad"].as_str().unwrap().len() > 8 * MIB, "over the 8 MiB log cap");
        assert_eq!(out["report"]["error"], "no gateway env", "no gateway env is reported, not a panic");
        // positive control: without `report` nothing changes
        let inv: Invocation = serde_json::from_value(json!({"arguments": {"seconds": 1, "echo": {"a": 1}}})).unwrap();
        assert_eq!(run(inv, Env::default(), no_wait()).await, json!({"echoed": {"a": 1}, "slept": 1, "llm": null}));
    }
}
