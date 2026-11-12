// e2e/tests/capability.rs
//
// Proves the M2b capability system (docs/specs/2026-09-14-v2-m2b-capabilities.md)
// against a REAL Kubernetes cluster: a real MCP capability
// (reference/capability-echo), dialled over the network by the real
// coordinator, offering a real tool and a real hook, verifying a real
// identity token minted by the real broker.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` with
// e2e/manifests/capability-echo.yaml applied, and must run with
// `--test-threads=1` (see e2e/tests/egress.rs's own header reasoning,
// which applies identically here).
mod support;

use std::io::Write;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use kubeclaw_broker::KeyRing;

use support::*;

/// The fully-qualified in-cluster endpoint the coordinator dials -- a
/// bare short name would not resolve: like broker.yaml/coordinator.yaml,
/// e2e/manifests/capability-echo.yaml runs with `dnsPolicy: "None"` and no
/// search domains, only a pinned nameserver, so every hostname it (or its
/// callers) resolve must already be fully qualified.
const CAPABILITY_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";

fn broker_and_coordinator() -> &'static KeyRing {
    static KEYRING: OnceLock<KeyRing> = OnceLock::new();
    KEYRING.get_or_init(|| {
        adopt_or_bring_up().map(|(ring, _)| ring)
            .expect("failed to seed the shared signing key and bring up broker + coordinator")
    })
}

fn write_credential_file(name: &str, credential: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-capability-credential-{name}-{}",
        std::process::id()
    ));
    let mut f = std::fs::File::create(&path).expect("failed to create credential temp file");
    f.write_all(credential.as_bytes())
        .expect("failed to write channel credential to temp file");
    path
}

/// The UUID `seed-e2e-fixture` assigned this principal. The identity
/// token's `sub` claim is the coordinator's own `PrincipalId` -- a UUID
/// (crates/store/src/ids.rs), minted from `ctx.principal.0.to_string()`
/// (crates/coordinator/src/turn/mod.rs) -- never the human-readable
/// username. This is what `capability-echo` actually verifies and echoes
/// back, so it is what these tests must assert against, not the literal
/// username string.
fn principal_uuid(username: &str) -> Result<String> {
    let id = psql_scalar(&format!(
        "SELECT id FROM \"user\" WHERE username = '{username}'"
    ))?;
    if id.is_empty() {
        bail!(
            "no user row found for username '{username}' - a seed-e2e-fixture problem, \
             not a test result"
        );
    }
    Ok(id)
}

/// Waits for `deployment/capability-echo` to report Ready. Its own
/// `main.rs` does not bind a listener at all until it has fetched a key
/// set from the broker, so a Ready result here already proves it reached
/// the broker -- not merely that the container started.
fn wait_for_capability_echo() -> Result<()> {
    let outcome = wait_for_deployment("capability-echo", Duration::from_secs(90));
    if outcome != RolloutOutcome::Ready {
        bail!(
            "HARNESS_BROKEN: deployment/capability-echo never became Ready -- is \
             e2e/manifests/capability-echo.yaml applied, and its image built \
             (`docker build -t capability-echo:e2e ...`)?"
        );
    }
    Ok(())
}

// ---------- test 1: a real capability tool AND hook, with a verified identity ----------

#[test]
fn a_capability_tool_and_hook_both_run_with_the_pinned_identity() -> Result<()> {
    let _ring = broker_and_coordinator();
    wait_for_capability_echo()?;

    let credential = seed_e2e_fixture_with_capability(
        "http-e2e-cap",
        "cap-user",
        &["capability:echo"],
        &[("echo", CAPABILITY_ENDPOINT, &["kubeclaw/on_turn_pre"])],
    )?;
    let principal = principal_uuid("cap-user")?;
    let credential_file = write_credential_file("cap", &credential);

    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter =
        ChannelHttpProcess::start(&binary, &coordinator_addr, "http-e2e-cap", &credential_file)?;

    let client = reqwest::blocking::Client::new();
    let resp = client
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&serde_json::json!({
            "user": "e2e-user",
            "conversation": "conv-cap",
            "text": "CALL_TOOL:echo__echo:{\"text\":\"hi\"}",
            "idempotency_key": "turn-cap-1"
        }))
        .timeout(Duration::from_secs(60))
        .send()
        .context("POST /message failed")?;
    assert!(
        resp.status().is_success(),
        "channel-http returned {}",
        resp.status()
    );
    let body = resp.text().context("reading SSE body")?;
    let events = parse_sse_events(&body);
    let done = events.last().unwrap_or_else(|| {
        panic!(
            "no SSE events at all - the coordinator link or the turn itself \
             never produced anything: {body}"
        )
    });

    let text = done["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no 'text' field in the terminal SSE event: {done:?}"));
    assert!(
        text.contains("hi"),
        "the capability tool's output must come back through the turn loop: {done:?}"
    );
    // The capability echoes the principal it VERIFIED from the identity
    // token -- never anything from the model-supplied arguments -- so this
    // is a real test of identity passing, not a restatement of the unit
    // tests that already cover VerifyingKeyRing in isolation.
    assert!(
        text.contains(&principal),
        "the capability must have verified the pinned principal ({principal}): {done:?}"
    );

    // Positive control, in the SAME test, for the hook path: this
    // capability's manifest declares `kubeclaw/on_turn_pre` as a hook, so
    // step 7 of the SAME turn above called it too, fail-open
    // (architecture spec S6.3) -- a silent failure there would not show up
    // in `done["text"]` at all. capability-echo's own logs are the only
    // place a genuine call is distinguishable from "the hook never ran".
    let logs = deployment_logs("capability-echo")?;
    assert!(
        logs.contains("kubeclaw/on_turn_pre") && logs.contains(&principal),
        "the on_turn_pre hook must have actually been called, with the same \
         verified principal, not merely have failed open silently: {logs}"
    );

    Ok(())
}

// ---------- test 2: a hook is never offered to the model as a tool ----------

#[test]
fn a_capability_hook_is_never_offered_to_the_model() -> Result<()> {
    let _ring = broker_and_coordinator();
    wait_for_capability_echo()?;

    let credential = seed_e2e_fixture_with_capability(
        "http-e2e-cap-hook",
        "cap-hook-user",
        &["capability:echo"],
        &[("echo", CAPABILITY_ENDPOINT, &["kubeclaw/on_turn_pre"])],
    )?;
    let principal = principal_uuid("cap-hook-user")?;
    let credential_file = write_credential_file("cap-hook", &credential);

    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter = ChannelHttpProcess::start(
        &binary,
        &coordinator_addr,
        "http-e2e-cap-hook",
        &credential_file,
    )?;
    let client = reqwest::blocking::Client::new();

    // Positive control, in the SAME test: this capability's own ordinary
    // tool IS callable and does verify identity end to end. Without this,
    // a broken client/dispatch could make the assertion below pass
    // vacuously -- "the hook name didn't resolve" proves nothing if
    // NOTHING on this capability resolves.
    let control_resp = client
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&serde_json::json!({
            "user": "e2e-user",
            "conversation": "conv-cap-hook",
            "text": "CALL_TOOL:echo__echo:{\"text\":\"control\"}",
            "idempotency_key": "turn-cap-hook-control"
        }))
        .timeout(Duration::from_secs(60))
        .send()
        .context("POST /message (control) failed")?;
    let control_body = control_resp.text().context("reading control SSE body")?;
    let control_done = parse_sse_events(&control_body)
        .into_iter()
        .last()
        .unwrap_or_else(|| panic!("no SSE events for the control call: {control_body}"));
    let control_text = control_done["text"].as_str().unwrap_or_default();
    assert!(
        control_text.contains("control") && control_text.contains(&principal),
        "control: this capability's own tool must be callable and verify identity \
         before the negative assertion below means anything: {control_done:?}"
    );

    // The claim under test: the reserved hook name must not resolve as a
    // model-facing tool, even though it demonstrably exists and runs (the
    // control call above proves the capability is live; test 1's
    // capability-echo log assertion proves this exact hook executes).
    let resp = client
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&serde_json::json!({
            "user": "e2e-user",
            "conversation": "conv-cap-hook",
            "text": "CALL_TOOL:kubeclaw/on_turn_pre:{}",
            "idempotency_key": "turn-cap-hook-1"
        }))
        .timeout(Duration::from_secs(60))
        .send()
        .context("POST /message failed")?;
    let body = resp.text().context("reading SSE body")?;
    let done = parse_sse_events(&body)
        .into_iter()
        .last()
        .unwrap_or_else(|| panic!("no SSE events for the hook-as-tool call: {body}"));
    let text = done["text"].as_str().unwrap_or_default();
    assert!(
        text.to_lowercase().contains("unknown tool") || done["error"].is_object(),
        "a hook must not be invocable as a model-facing tool: {done:?}"
    );

    Ok(())
}

// ---------- per-tool grants (docs/specs/2026-10-24-v2-tool-grants-and-task-progress.md) ----------

struct Rig {
    adapter: ChannelHttpProcess,
    _coord_pf: PortForward,
    principal: String,
    /// `max(authz_audit.id)` taken after seeding, before any turn: only later rows count.
    audit_after_id: i64,
}

/// One user holding `grants` on its own channel, with `echo` registered (declaring `hooks`).
fn rig(channel: &str, user: &str, grants: &[&str], hooks: &[&str]) -> Result<Rig> {
    wait_for_capability_echo()?;
    let credential = seed_e2e_fixture_with_capability(channel, user, grants, &[("echo", CAPABILITY_ENDPOINT, hooks)])?;
    let principal = principal_uuid(user)?;
    let credential_file = write_credential_file(channel, &credential);
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &binary,
        &format!("http://127.0.0.1:{}", coord_pf.local_port),
        channel,
        &credential_file,
    )?;
    let audit_after_id = psql_scalar("SELECT coalesce(max(id), 0) FROM authz_audit")?
        .parse::<i64>()
        .context("max(authz_audit.id)")?;
    Ok(Rig { adapter, _coord_pf: coord_pf, principal, audit_after_id })
}

fn audit_count(r: &Rig, resource: &str, verdict: &str) -> Result<i64> {
    let (principal, after) = (&r.principal, r.audit_after_id);
    psql_scalar(&format!(
        "SELECT count(*) FROM authz_audit WHERE id > {after} AND principal = '{principal}' AND resource = '{resource}' AND verdict = '{verdict}'"
    ))?
    .parse::<i64>()
    .context("count(authz_audit)")
}

#[test]
fn a_per_tool_grant_runs_the_granted_tool_and_the_ungranted_tool_is_not_offered() -> Result<()> {
    ensure_control_plane()?;
    let _ring = broker_and_coordinator();
    let pid = std::process::id();
    let r = rig(&format!("http-e2e-pertool-{pid}"), &format!("pertool-user-{pid}"), &["capability:echo/echo"], &[])?;
    // The control: the granted tool runs and the capability verified the pinned principal.
    let ok = r.adapter.say("e2e-user", "conv-pt", "CALL_TOOL:echo__echo:{\"text\":\"hi\"}", "pt-1")?;
    assert!(ok.contains("hi") && ok.contains(&r.principal), "granted tool must run: {ok}");
    // The ungranted tool was never offered to the model, so the turn reports an unknown tool.
    let refused = r.adapter.say("e2e-user", "conv-pt", "CALL_TOOL:echo__whoami:{}", "pt-2")?;
    assert!(
        refused.to_lowercase().contains("unknown tool"),
        "an ungranted tool must not be offered (same leniency as the sibling test in this file): {refused}"
    );
    assert!(audit_count(&r, "capability:echo/echo", "allow")? >= 1);
    assert!(audit_count(&r, "capability:echo/whoami", "deny")? >= 1, "the per-tool deny is audited");
    Ok(())
}

#[test]
fn a_capability_level_grant_still_calls_every_tool_and_audits_the_per_tool_resource() -> Result<()> {
    ensure_control_plane()?;
    let _ring = broker_and_coordinator();
    let pid = std::process::id();
    let r = rig(&format!("http-e2e-levelgrant-{pid}"), &format!("levelgrant-user-{pid}"), &["capability:echo"], &[])?;
    let a = r.adapter.say("e2e-user", "conv-lg", "CALL_TOOL:echo__echo:{\"text\":\"hi\"}", "lg-1")?;
    assert!(a.contains("hi"), "{a}");
    let b = r.adapter.say("e2e-user", "conv-lg", "CALL_TOOL:echo__whoami:{}", "lg-2")?;
    // `whoami` returns the channel-trust claims (not the principal); only a real call produces that object.
    assert!(
        b.contains("\"channel_trust\"") && !b.to_lowercase().contains("unknown tool"),
        "the capability-level grant also calls whoami: {b}"
    );
    // Each call's row names the tool (`capability:echo/<tool>`), not just the capability.
    assert!(audit_count(&r, "capability:echo/echo", "allow")? >= 1);
    assert!(audit_count(&r, "capability:echo/whoami", "allow")? >= 1);
    Ok(())
}

#[test]
fn a_per_tool_user_gets_no_hook_call() -> Result<()> {
    ensure_control_plane()?;
    let _ring = broker_and_coordinator();
    let pid = std::process::id();
    let hooks = ["kubeclaw/on_turn_pre"];
    let level = rig(&format!("http-e2e-hook-level-{pid}"), &format!("hook-level-user-{pid}"), &["capability:echo"], &hooks)?;
    let per_tool = rig(&format!("http-e2e-hook-pertool-{pid}"), &format!("hook-pertool-user-{pid}"), &["capability:echo/echo"], &hooks)?;
    // One predicate for both users. If the CONTROL below fails, the log layout differs from this assumption: read the
    // capability-echo log and adapt this single closure.
    let hook_logged = |principal: &str, l: &str| l.contains("kubeclaw/on_turn_pre") && l.contains(principal);
    let level_before = count_matching_log_lines("capability-echo", |l| hook_logged(&level.principal, l))?;
    let per_tool_before = count_matching_log_lines("capability-echo", |l| hook_logged(&per_tool.principal, l))?;
    // Order matters: the per-tool turn runs FIRST, so once the later level-user hook line is visible in the (ordered)
    // pod log, any per-tool hook line would be visible too; kubectl log lag cannot make the negative check vacuous.
    per_tool.adapter.say("e2e-user", "conv-hp", "CALL_TOOL:echo__echo:{\"text\":\"b\"}", "hp-1")?;
    level.adapter.say("e2e-user", "conv-hl", "CALL_TOOL:echo__echo:{\"text\":\"a\"}", "hl-1")?;
    // Control: the capability-level user's hook produced a NEW line (polled; a stale line cannot satisfy it).
    wait_for_a_new_matching_log_line(
        "capability-echo",
        level_before,
        |l| hook_logged(&level.principal, l),
        Duration::from_secs(30),
    )
    .context("control: the capability-level user's on_turn_pre hook must run")?;
    let per_tool_after = count_matching_log_lines("capability-echo", |l| hook_logged(&per_tool.principal, l))?;
    assert_eq!(per_tool_after, per_tool_before, "G2: a per-tool-only user is not covered by the capability's hooks");
    Ok(())
}
