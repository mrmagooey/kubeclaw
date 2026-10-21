// e2e/tests/system_prompt_turn_pre_args.rs
//
// The operator system prompt and the `kubeclaw/on_turn_pre` arguments
// (docs/specs/2026-10-20-v2-system-prompt-and-turn-pre-args.md §6):
// - a channel instance's `system_prompt`, set through the real admin `channel-instance put`, is what the model sees
//   (fake-llm answers `system: <system>` to a last user text of exactly `SHOW_SYSTEM`); a PUT without it clears it
//   and the deployment default (`KUBECLAW_DEFAULT_SYSTEM_PROMPT=e2e-default`, e2e/manifests/kustomization.yaml) shows
//   instead.
// - capability-echo, registered through the real admin `registry put capability`, receives `{turn_kind, first_turn}`
//   and, after a re-put with `hook_config include_text`, also `text`. The coordinator splices the hook's output as
//   the last user message and fake-llm echoes every text block of it, so the turn's final text carries echo's
//   `on_turn_pre args: <json>`.
//
// The system-prompt test uses an instance with NO on_turn_pre capability: the hook's injection would otherwise be the
// last user message and `SHOW_SYSTEM` would not be the directive. Registers capability `echo` (the vehicle verifies
// `aud == echo`) and restores its original registration on drop.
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
const ADMIN_PASSWORD: &str = "correct-horse-battery-tpa-e2e";

fn temp_file(name: &str, contents: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("kubeclaw-e2e-tpa-{name}-{}", std::process::id()));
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

/// Puts the instance back with its current id/type/config/ceiling_role plus `system_prompt` when given (a PUT is a full
/// replace, so omitting it clears it).
fn put_instance(admin: &AdminSession, id: &str, system_prompt: Option<&str>) -> Result<()> {
    let current = admin.json(&["channel-instance", "get", id])?;
    let mut body = json!({
        "id": id,
        "type": current["type"],
        "config": current.get("config").cloned().unwrap_or_else(|| json!({})),
    });
    if let Some(role) = current.get("ceiling_role").filter(|v| v.is_string()) {
        body["ceiling_role"] = role.clone();
    }
    if let Some(p) = system_prompt {
        body["system_prompt"] = json!(p);
    }
    admin_put(admin, &["channel-instance", "put"], &body)
}

fn echo_manifest(hook_config: Option<Value>) -> Value {
    let mut m = json!({
        "name": "echo", "image": format!("ghcr.io/kubeclaw/echo@sha256:{DIGEST}"),
        "endpoint": ECHO_ENDPOINT, "credentials": [], "hooks": ["kubeclaw/on_turn_pre"],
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
            .map(|_| ()),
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
    assert!(status.is_success(), "channel-http returned {status}: {body}");
    let events = parse_sse_events(&body);
    let done = events
        .iter()
        .find(|e| e["done"] == true)
        .ok_or_else(|| anyhow!("HARNESS_BROKEN: no done event in SSE stream: {body}"))?;
    Ok(done["text"].as_str().unwrap_or_default().to_string())
}

/// The JSON object after echo's `on_turn_pre args: ` prefix in a turn's reply text.
fn hook_args(reply: &str) -> Value {
    const PREFIX: &str = "on_turn_pre args: ";
    let at = reply
        .find(PREFIX)
        .unwrap_or_else(|| panic!("no `{PREFIX}` block in the reply, so echo's hook did not run: {reply}"));
    serde_json::Deserializer::from_str(&reply[at + PREFIX.len()..])
        .into_iter::<Value>()
        .next()
        .unwrap_or_else(|| panic!("no JSON after the prefix: {reply}"))
        .unwrap_or_else(|e| panic!("unparsable args JSON ({e}): {reply}"))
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

/// The instance prompt reaches the model as `system`; a PUT without it clears it and the deployment default shows.
#[test]
fn an_instance_system_prompt_is_what_the_model_sees_and_a_put_without_it_falls_back_to_the_default() -> Result<()> {
    ensure_control_plane()?;
    let instance = "http-e2e-sysprompt";
    let credential = seed_e2e_fixture_with_capability(instance, "sysprompt-user", &[], &[])?;
    let admin = admin_session("tpa-admin-sysprompt", ADMIN_PASSWORD)?;
    let marker = format!("tpa-marker-{}", std::process::id());
    put_instance(&admin, instance, Some(&marker))?;
    let (adapter, _pf) = start_adapter(instance, &credential)?;

    let got = say(&adapter, "conv-sp-1", "sp-1", "SHOW_SYSTEM")?;
    assert!(got.contains(&format!("system: {marker}")), "the instance prompt must be the request's system, got: {got}");

    // Read per turn: the PUT below takes effect on the next turn with no restart.
    put_instance(&admin, instance, None)?;
    let got = say(&adapter, "conv-sp-2", "sp-2", "SHOW_SYSTEM")?;
    assert!(
        got.contains("system: e2e-default") && !got.contains(&marker),
        "a PUT without system_prompt clears it, so the deployment default shows, got: {got}"
    );
    Ok(())
}

/// echo gets `{turn_kind, first_turn}` and no `text` by default; after a re-put with `include_text` the next turn of the same
/// conversation shows `first_turn: false` and the sent text.
#[test]
fn on_turn_pre_receives_turn_kind_and_first_turn_and_text_only_after_include_text() -> Result<()> {
    ensure_control_plane()?;
    echo_ready()?;
    let instance = "http-e2e-tpa-args";
    // Snapshot before the fixture seeds `echo`, so the restore target is the pre-test state.
    let admin = admin_session("tpa-admin-args", ADMIN_PASSWORD)?;
    let _restore = RestoreEcho::snapshot(&admin);
    let credential = seed_e2e_fixture_with_capability(
        instance,
        "tpa-args-user",
        &["capability:echo"],
        &[("echo", ECHO_ENDPOINT, &["kubeclaw/on_turn_pre"])],
    )?;
    // Through the real validation path: no hook_config yet.
    admin_put(&admin, &["registry", "put", "capability"], &echo_manifest(None))?;
    let (adapter, _pf) = start_adapter(instance, &credential)?;

    let first = hook_args(&say(&adapter, "conv-tpa", "tpa-1", "first words")?);
    assert_eq!(first["first_turn"], json!(true), "a fresh conversation's first turn: {first}");
    assert_eq!(first["turn_kind"], json!("inbound"), "{first}");
    assert!(first.get("text").is_none(), "without include_text the capability must not receive text: {first}");

    // Turn on include_text (the other hook spelling in the key: either is accepted).
    admin_put(
        &admin,
        &["registry", "put", "capability"],
        &echo_manifest(Some(json!({"kubeclaw.on_turn_pre": {"include_text": true}}))),
    )?;
    let second = hook_args(&say(&adapter, "conv-tpa", "tpa-2", "second words")?);
    assert_eq!(second["first_turn"], json!(false), "the same conversation's second turn: {second}");
    assert_eq!(second["turn_kind"], json!("inbound"), "{second}");
    assert_eq!(second["text"], json!("second words"), "with include_text the capability receives the sent text: {second}");
    Ok(())
}
