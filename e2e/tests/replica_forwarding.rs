// e2e/tests/replica_forwarding.rs
//
// Coordinator HA R10 (docs/specs/2026-12-11-v2-coordinator-ha.md, "2-replica e2e smoke: a forwarded gateway call"): with TWO active
// coordinator replicas, a turn-mode gateway call sent to the replica that does NOT own the turn is handed to the owner and answered.
// The turn is held in capability-echo's `sleep` tool (as in `replica_recovery.rs`) while a turn-mode delegation, minted with the e2e
// keyring, calls `POST /v1/messages` on pod 1's gateway listener (container port `gateway`, 9003) through a port-forward straight to the pod.
//
// The overlay for the replica profile carries the `coordinator-peers` component (pod IP from the downward API, peer NetworkPolicy), so the
// pods can reach each other. The test switches the Deployment to two active replicas itself (`support::replicas::ensure_active_replicas`)
// and restores single mode when it ends. Every wait is an `until` with a deadline; every count is a before/after delta.
//
// COMPILE ONLY from an implementer's session -- the coordinator session runs it. Needs a Ready `deployment/capability-echo`, the fake LLM and a
// coordinator image with request forwarding (a `cluster-refresh.sh` after building the images).
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` and `--test-threads=1`, like every suite in this directory.
mod support;

use std::time::Duration;

use anyhow::{bail, Context, Result};
use kubeclaw_broker::{DelegationClaims, DelegationMode};
use serde_json::json;
use support::replicas::{
    ensure_active_replicas, instance_of_pod, port_forward_to_pod, turn_owner_pod,
};
use support::*;

const USER: &str = "replica-forwarding-user";
/// The channel-native identity the fixture links to `USER` (fixed by `seed-e2e-fixture`).
const NATIVE_USER: &str = "e2e-user";
const CAPABILITY_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const CHANNEL: &str = "replica-forwarding-http";
/// A single `sleep` call of echo's maximum (10 s): the turn is held in the TOOL while the forwarded call is made.
const HOLD: &str = r#"CALL_TOOL:echo__sleep:{"ms":10000}"#;
/// The coordinator's default model (`KUBECLAW_MODEL` is unset in the e2e manifest), also the gateway's default allow-list.
const MODEL: &str = "claude-3-5-sonnet-fake";
/// The info line the forwarding layer writes once per call it hands to the owner (no token, no body).
const FORWARDED_LINE: &str = "gateway call forwarded";

fn clean() {
    for sql in [
        format!("DELETE FROM turn WHERE channel_instance_id = '{CHANNEL}'"),
        format!("DELETE FROM conversation WHERE channel_instance_id = '{CHANNEL}'"),
        format!("DELETE FROM channel_outbound WHERE channel_instance_id = '{CHANNEL}'"),
    ] {
        if let Err(e) = psql_scalar(&sql) {
            eprintln!("replica_forwarding cleanup failed ({sql}): {e:#}");
        }
    }
}

struct CleanOnExit;
impl Drop for CleanOnExit {
    fn drop(&mut self) {
        clean();
    }
}

fn echo_ready() -> Result<()> {
    if wait_for_deployment("capability-echo", Duration::from_secs(120)) != RolloutOutcome::Ready {
        bail!("HARNESS_BROKEN: deployment/capability-echo never became Ready");
    }
    Ok(())
}

fn turn_field(conv: &str, expr: &str, state: Option<&str>) -> Result<String> {
    let state = state
        .map(|s| format!(" AND state = '{s}'"))
        .unwrap_or_default();
    Ok(psql_scalar(&format!(
        "SELECT {expr} FROM turn WHERE channel_instance_id = '{CHANNEL}' AND conversation_ref = '{conv}'{state} ORDER BY created_at LIMIT 1"
    ))?
    .trim()
    .to_string())
}

/// `(assistant rows carrying a tool_use, tool rows)` of the conversation.
fn tool_progress(conv: &str) -> Result<(String, String)> {
    let uses = psql_scalar(&format!(
        "SELECT count(*) FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.conversation_ref = '{conv}' AND m.role = 'assistant' AND m.content::text LIKE '%tool_use%'"
    ))?;
    let results = psql_scalar(&format!(
        "SELECT count(*) FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.conversation_ref = '{conv}' AND m.role = 'tool'"
    ))?;
    Ok((uses.trim().to_string(), results.trim().to_string()))
}

/// The ANSI-stripped lines of a pod's `coordinator` container log that hold the forwarding line.
fn forwarded_lines(pod: &str) -> Result<Vec<String>> {
    let logs = kubectl(&[
        "-n",
        NAMESPACE,
        "logs",
        &format!("pod/{pod}"),
        "-c",
        "coordinator",
    ])?;
    Ok(strip_ansi_codes(&logs)
        .lines()
        .filter(|l| l.contains(FORWARDED_LINE))
        .map(str::to_string)
        .collect())
}

/// The `max_tokens` only the test's forwarded call carries (fake-llm's `/debug/calls` records no message text), so a call of the
/// held turn itself is never counted.
const FORWARDED_MAX_TOKENS: u64 = 13;

/// How many `/v1/messages` calls with [`FORWARDED_MAX_TOKENS`] fake-llm has recorded.
fn forwarded_llm_calls() -> Result<usize> {
    let pf = PortForward::start("fake-llm", 8080)?;
    Ok(fake_llm_call_list(pf.local_port)?
        .iter()
        .filter(|c| c["path"] == "/v1/messages" && c["max_tokens"] == FORWARDED_MAX_TOKENS)
        .count())
}

fn audit_rows(principal: &str, after_id: i64) -> Result<i64> {
    Ok(psql_scalar(&format!(
        "SELECT count(*) FROM authz_audit WHERE id > {after_id} AND principal = '{principal}' AND resource = 'llm:messages' AND via = 'capability:echo' AND verdict = 'allow'"
    ))?
    .trim()
    .parse()?)
}

#[test]
fn a_gateway_call_sent_to_the_non_owner_pod_is_forwarded_to_the_owner() -> Result<()> {
    ensure_control_plane()?;
    let ring = shared_ring();
    echo_ready()?;
    // Declared first, so it is dropped last: single mode is restored after everything else is torn down.
    let replicas = ensure_active_replicas(2)?;
    let conv = unique("conv-forwarding");
    let credential = seed_e2e_fixture_with_capability_and(
        CHANNEL,
        USER,
        // The forwarded call is the capability's own model call: the owner authorizes `llm:messages` for the user.
        &["capability:echo", "llm:messages"],
        &[("echo", CAPABILITY_ENDPOINT, &[])],
        &["--capability-uses", r#"echo:{"llm":true}"#],
    )?;
    let credential_file = write_temp_credential("replica-forwarding", &credential);
    clean();
    let _clean = CleanOnExit;
    let owner_pod = replicas.pods[0].clone();
    let other_pod = replicas.pods[1].clone();
    let owner_instance = instance_of_pod(&owner_pod)?
        .with_context(|| format!("no live coordinator_instance row for {owner_pod}"))?;

    let binary = channel_http_binary()?;
    let pf = port_forward_to_pod(&owner_pod, 9000)?;
    let adapter = ChannelHttpProcess::start(
        &binary,
        &format!("http://127.0.0.1:{}", pf.local_port),
        CHANNEL,
        &credential_file,
    )?;
    // Everything slow happens before the turn starts: the turn is only held for 10 s, and the window between seeing its tool call and the
    // POST must hold nothing but the token mint and the POST.
    let principal = psql_scalar(&format!(
        "SELECT id FROM \"user\" WHERE username = '{USER}'"
    ))?
    .trim()
    .to_string();
    if principal.is_empty() {
        bail!("no user row for {USER:?} -- a seed problem, not a test result");
    }
    let llm_before = forwarded_llm_calls()?;
    let other_lines_before = forwarded_lines(&other_pod)?.len();
    let owner_lines_before = forwarded_lines(&owner_pod)?.len();
    let audit_after: i64 = psql_scalar("SELECT coalesce(max(id), 0) FROM authz_audit")?
        .trim()
        .parse()?;
    // The gateway listener (container port `gateway`, 9003; 9002 is the admin listener) of the pod that does NOT own the turn.
    let gw = port_forward_to_pod(&other_pod, 9003)?;
    let client = reqwest::blocking::Client::new();

    let a = adapter.say_in_background(NATIVE_USER, &conv, HOLD, &unique("k-a"));
    let describe = || {
        format!(
            "rows {:?}",
            psql_scalar(&format!(
                "SELECT id || ' ' || state || ' owner=' || owner_instance FROM turn WHERE channel_instance_id = '{CHANNEL}' ORDER BY created_at"
            ))
        )
    };
    let turn_id = wait_until(
        "the turn's durable row being `running`",
        Duration::from_secs(90),
        Duration::from_millis(500),
        || {
            let id = turn_field(&conv, "id", Some("running"))?;
            Ok((!id.is_empty()).then_some(id))
        },
        describe,
    )?;
    let turn_owner = wait_until(
        "the turn's owner mapping to a pod",
        Duration::from_secs(30),
        Duration::from_millis(500),
        || turn_owner_pod(&turn_id),
        describe,
    )?;
    if turn_owner != owner_pod {
        bail!("the turn on pod {owner_pod} is owned by {turn_owner}; the adapter's entry pod must own it");
    }
    wait_until(
        "the turn being inside its tool call (tool_use stored, no tool row)",
        Duration::from_secs(30),
        Duration::from_millis(200),
        || {
            let (uses, results) = tool_progress(&conv)?;
            if results != "0" {
                bail!("HARNESS_SLOW: the 10 s tool call finished first ({uses} tool_use rows, {results} tool rows)");
            }
            Ok((uses == "1").then_some(()))
        },
        || format!("{:?}", tool_progress(&conv)),
    )?;

    // A turn-mode delegation for this very turn, minted with the shared keyring (no epoch: the owner's admission accepts it).
    let token = ring.mint_delegation(
        &DelegationClaims {
            tree: None,
            cid: Some(DelegationClaims::test_turn_cid()),
            sub: principal.clone(),
            via: "capability:echo".into(),
            mode: DelegationMode::Turn,
            turn_id: Some(turn_id.clone()),
            channel_instance: Some(CHANNEL.into()),
            conversation_ref: Some(conv.clone()),
            depth: 1,
            epoch: None,
            task_id: None,
            agent_run: None,
            guard_hops: None,
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
        },
        Duration::from_secs(120),
    )?;

    // Nothing but the POST sits between the tool call and the owner's turn ending (the 10 s hold), so everything else was done above.
    let resp = client
        .post(format!("http://127.0.0.1:{}/v1/messages", gw.local_port))
        .header("x-kubeclaw-delegation", &token)
        .json(&json!({
            "model": MODEL,
            "max_tokens": FORWARDED_MAX_TOKENS,
            "messages": [{"role": "user", "content": "forwarded call"}]
        }))
        .timeout(Duration::from_secs(60))
        .send()
        .context("POST /v1/messages to the non-owner pod's gateway")?;
    let status = resp.status().as_u16();
    let body = resp.text().unwrap_or_default();
    if status == 401 {
        let state = turn_field(&conv, "state", None)?;
        if state != "running" {
            bail!("HARNESS_SLOW: the forwarded call answered 401 after the turn left `running` (turn state {state:?}): {body}");
        }
    }
    assert_eq!(status, 200, "the forwarded call is answered: {body}");

    // Exactly one upstream call carried the forwarded call's marker (a turn's own calls never do, so no timing dependence).
    assert_eq!(
        forwarded_llm_calls()? - llm_before,
        1,
        "the fake LLM saw exactly one more forwarded call"
    );
    let lines = wait_until(
        "the non-owner pod's forwarding log line",
        Duration::from_secs(30),
        Duration::from_millis(500),
        || {
            let l = forwarded_lines(&other_pod)?;
            Ok((l.len() > other_lines_before).then_some(l))
        },
        || format!("{:?}", forwarded_lines(&other_pod)),
    )?;
    assert_eq!(
        lines.len() - other_lines_before,
        1,
        "one forwarding line on the pod that received the call: {lines:?}"
    );
    let line = lines.last().unwrap();
    assert!(
        line.contains(&format!("owner={owner_instance}")),
        "the line names the owner's instance {owner_instance}: {line}"
    );
    assert!(
        !line.contains(&token),
        "the forwarding line never carries the token"
    );
    assert_eq!(
        forwarded_lines(&owner_pod)?.len(),
        owner_lines_before,
        "the owner pod forwarded nothing"
    );
    assert_eq!(
        audit_rows(&principal, audit_after)?,
        1,
        "`invoke llm:messages` is audited once (by the owner)"
    );

    // The held turn then completes normally.
    wait_until(
        "the held turn ending",
        Duration::from_secs(120),
        Duration::from_secs(1),
        || Ok((turn_field(&conv, "state", None)? == "ended").then_some(())),
        describe,
    )?;
    assert_eq!(
        turn_field(&conv, "end_reason", None)?,
        "completed",
        "the turn the call was made for completes"
    );
    drop(gw);
    drop(adapter);
    drop(pf);
    let _ = a.join();
    Ok(())
}
