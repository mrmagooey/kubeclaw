// e2e/tests/turn_post_text.rs
//
// The `kubeclaw/on_turn_post` arguments (docs/specs/2026-10-21-v2-turn-post-text.md §9). capability-echo, registered
// through the real admin `registry put capability` with both turn hooks, records the arguments it gets on
// `on_turn_post` per conversation and shows them on that conversation's next `on_turn_pre` as
// `last on_turn_post args: <json>` (fake-llm echoes every text block, so the turn's final text carries it).
// Without an opt-in the report has exactly `turn_kind` and `outcome`; after a re-put with
// `kubeclaw.on_turn_post.include_text` it also has the turn's `text` and the delivered `reply`.
//
// on_turn_post runs after the reply is sent, so the tests send further turns until the report shows up.
// Registers capability `echo` (the vehicle verifies `aud == echo`) and restores its original registration on drop.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` with e2e/manifests/capability-echo.yaml applied, and must run
// with `--test-threads=1`.
mod support;

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};

use support::*;

const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const ADMIN_PASSWORD: &str = "correct-horse-battery-tpt-e2e";

fn temp_file(name: &str, contents: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("kubeclaw-e2e-tpt-{name}-{}", std::process::id()));
    let _ = std::fs::remove_file(&path);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .and_then(|mut f| f.write_all(contents.as_bytes()))
        .expect("write temp file");
    path
}

/// `kubeclaw-admin <args> --token <token>` with `--file <body>`; the temp file is removed afterwards.
fn admin_put(admin: &AdminSession, args: &[&str], body: &Value) -> Result<()> {
    let file = temp_file("body", &body.to_string());
    let mut full: Vec<&str> = args.to_vec();
    full.extend(["--file", file.to_str().unwrap(), "--token", &admin.token]);
    let result = run_admin_cli(&admin.binary, &admin.addr, &full, None);
    let _ = std::fs::remove_file(&file);
    let (ok, _out, stderr) = result?;
    if !ok {
        bail!("kubeclaw-admin {args:?} failed: {stderr}");
    }
    Ok(())
}

fn echo_manifest(hook_config: Option<Value>) -> Value {
    let mut m = json!({
        "name": "echo", "image": format!("ghcr.io/kubeclaw/echo@sha256:{DIGEST}"),
        "endpoint": ECHO_ENDPOINT, "credentials": [], "hooks": ["kubeclaw/on_turn_pre", "kubeclaw/on_turn_post"],
    });
    if let Some(c) = hook_config {
        m["hook_config"] = c;
    }
    m
}

/// On drop, puts the shared `echo` registration back as it was before this file touched it.
struct RestoreEcho<'a> {
    admin: &'a AdminSession,
    /// `Some(None)` = confirmed absent (delete on drop); `Some(Some(m))` = put `m` back; `None` = the snapshot
    /// failed, so restore nothing rather than delete a registration that may exist.
    original: Option<Option<Value>>,
}

impl<'a> RestoreEcho<'a> {
    fn snapshot(admin: &'a AdminSession) -> Self {
        let original = match admin.json(&["registry", "get", "capability", "--name", "echo"]) {
            Ok(mut v) => {
                if let Some(o) = v.as_object_mut() {
                    o.remove("health"); // served, not part of the manifest
                }
                Some(Some(v))
            }
            // The admin CLI prefixes a 404 with "not found:"; only that proves echo is absent.
            Err(e) if format!("{e:#}").contains("not found:") => Some(None),
            Err(e) => {
                eprintln!("RestoreEcho: snapshot of echo's registration failed, it will not be restored: {e:#}");
                None
            }
        };
        RestoreEcho { admin, original }
    }
}

impl Drop for RestoreEcho<'_> {
    fn drop(&mut self) {
        let result = match &self.original {
            None => return,
            Some(Some(m)) => admin_put(self.admin, &["registry", "put", "capability"], m),
            Some(None) => run_admin_cli(
                &self.admin.binary,
                &self.admin.addr,
                &["registry", "delete", "capability", "--name", "echo", "--token", &self.admin.token],
                None,
            )
            .and_then(|(ok, _out, stderr)| if ok { Ok(()) } else { Err(anyhow!("registry delete failed: {stderr}")) }),
        };
        if let Err(e) = result {
            eprintln!("RestoreEcho: restoring echo's registration failed: {e:#}");
        }
    }
}

fn echo_ready() -> Result<()> {
    if wait_for_deployment("capability-echo", Duration::from_secs(120)) != RolloutOutcome::Ready {
        bail!("HARNESS_BROKEN: deployment/capability-echo never became Ready");
    }
    Ok(())
}

/// One turn through channel-http; returns the terminal event's `text`.
fn say(adapter: &ChannelHttpProcess, conversation: &str, key: &str, text: &str) -> Result<String> {
    let resp = reqwest::blocking::Client::new()
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&json!({"user": "e2e-user", "conversation": conversation, "text": text, "idempotency_key": key}))
        .timeout(Duration::from_secs(60))
        .send()
        .context("POST /message failed")?;
    let status = resp.status();
    let body = resp.text()?;
    if !status.is_success() {
        bail!("channel-http returned {status}: {body}");
    }
    let events = parse_sse_events(&body);
    let done = events
        .iter()
        .find(|e| e["done"] == true)
        .ok_or_else(|| anyhow!("HARNESS_BROKEN: no done event in SSE stream: {body}"))?;
    Ok(done["text"].as_str().unwrap_or_default().to_string())
}

/// The JSON object after echo's `last on_turn_post args: ` prefix in a turn's reply text, if present.
fn post_args(reply: &str) -> Option<Value> {
    const PREFIX: &str = "last on_turn_post args: ";
    let at = reply.find(PREFIX)?;
    serde_json::Deserializer::from_str(&reply[at + PREFIX.len()..]).into_iter::<Value>().next()?.ok()
}

/// Echo's `on_turn_post` request log lines (the `tool` field names the hook; `on_turn_pre` lines do not match).
fn is_post_line(l: &str) -> bool {
    l.contains("capability-echo handled request") && l.contains("on_turn_post")
}

/// Sends turns and, after each, waits for echo to have handled that turn's `on_turn_post` (it runs after the reply is
/// sent), so the next turn's `on_turn_pre` always sees it and no later post can overwrite a record unread.
struct Turns<'a> {
    adapter: &'a ChannelHttpProcess,
    posts_seen: usize,
}

impl<'a> Turns<'a> {
    fn new(adapter: &'a ChannelHttpProcess) -> Result<Self> {
        Ok(Turns { adapter, posts_seen: count_matching_log_lines("capability-echo", is_post_line)? })
    }

    fn say_settled(&mut self, conversation: &str, key: &str, text: &str) -> Result<String> {
        let reply = say(self.adapter, conversation, key, text)?;
        wait_for_a_new_matching_log_line("capability-echo", self.posts_seen, is_post_line, Duration::from_secs(30))?;
        self.posts_seen = count_matching_log_lines("capability-echo", is_post_line)?;
        Ok(reply)
    }

    /// Settled turns until a reply carries a report accepted by `ok`; with settling the first poll should match, the
    /// bounded loop is only a guard.
    fn poll_report(&mut self, conversation: &str, tag: &str, ok: impl Fn(&Value) -> bool) -> Result<Value> {
        for n in 1..=5 {
            let reply = self.say_settled(conversation, &format!("{tag}-poll-{n}"), &format!("{tag} poll {n}"))?;
            if let Some(v) = post_args(&reply).filter(|v| ok(v)) {
                return Ok(v);
            }
        }
        bail!("no matching `last on_turn_post args:` report after 5 settled turns")
    }
}

fn start_adapter(instance: &str, credential: &str) -> Result<(ChannelHttpProcess, PortForward)> {
    let credential_file = temp_file(&format!("{instance}-credential"), credential);
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &channel_http_binary()?,
        &format!("http://127.0.0.1:{}", coord_pf.local_port),
        instance,
        &credential_file,
    )?;
    // Kept: channel-http reads the credential file per request, not once at start.
    Ok((adapter, coord_pf))
}

#[test]
fn on_turn_post_receives_outcome_and_text_and_reply_only_after_include_text() -> Result<()> {
    ensure_control_plane()?;
    echo_ready()?;
    let instance = "http-e2e-tpt";
    // Snapshot before the fixture seeds `echo`, so the restore target is the pre-test state.
    let admin = admin_session("tpt-admin", ADMIN_PASSWORD)?;
    let _restore = RestoreEcho::snapshot(&admin);
    let credential = seed_e2e_fixture_with_capability(
        instance,
        "tpt-user",
        &["capability:echo"],
        &[("echo", ECHO_ENDPOINT, &["kubeclaw/on_turn_pre", "kubeclaw/on_turn_post"])],
    )?;
    // Through the real validation path: no hook_config yet.
    admin_put(&admin, &["registry", "put", "capability"], &echo_manifest(None))?;
    let (adapter, _pf) = start_adapter(instance, &credential)?;

    // Phase 1: no opt-in. Exactly the two base keys.
    let mut turns = Turns::new(&adapter)?;
    turns.say_settled("conv-tpt-1", "tpt-1", "first words")?;
    let base = turns.poll_report("conv-tpt-1", "tpt-1", |_| true)?;
    let mut keys: Vec<&str> = base.as_object().expect("report is an object").keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(keys, ["outcome", "turn_kind"], "without include_text only the base keys are sent: {base}");
    assert_eq!(base["turn_kind"], json!("inbound"), "{base}");
    assert_eq!(base["outcome"], json!("completed"), "{base}");

    // Phase 2: opt in (the dotted spelling in the key; either is accepted).
    admin_put(
        &admin,
        &["registry", "put", "capability"],
        &echo_manifest(Some(json!({"kubeclaw.on_turn_post": {"include_text": true}}))),
    )?;
    let text = format!("unique-words-{}", std::process::id());
    let reply = turns.say_settled("conv-tpt-2", "tpt-2", &text)?;
    let full = turns.poll_report("conv-tpt-2", "tpt-2", |v| v["text"] == json!(text))?;
    assert_eq!(full["turn_kind"], json!("inbound"), "{full}");
    assert_eq!(full["outcome"], json!("completed"), "{full}");
    assert_eq!(full["reply"], json!(reply), "reply is the final text as delivered to the channel: {full}");
    Ok(())
}
