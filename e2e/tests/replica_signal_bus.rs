// e2e/tests/replica_signal_bus.rs
//
// Coordinator HA R6 (docs/specs/2026-12-11-v2-coordinator-ha.md): an admin cancel sent to one coordinator replica reaches a turn
// running on the OTHER one. The request is recorded on the turn row and the owner applies it (a notification wakes it at once, its
// cancel poll covers a lost one). A turn held in capability-echo's `sleep` tool is started through pod 0's adapter, its owner is read
// from the turn row, and the cancel goes through the admin listener (9002) of the OTHER pod.
//
// The test switches the Deployment to two active replicas itself (`support::replicas::ensure_active_replicas`) and restores single
// mode when it ends, or runs as is on a profile made with `KUBECLAW_E2E_COORDINATOR_REPLICAS=2 ./cluster-up.sh`.
//
// COMPILE ONLY from an implementer's session -- the coordinator session runs it. Needs a Ready `deployment/capability-echo` and a
// coordinator image with the signal bus (a `cluster-refresh.sh` after building the images).
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` and `--test-threads=1`, like every suite in this directory.
mod support;

use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use support::replicas::{ensure_active_replicas, port_forward_to_pod, turn_owner_pod};
use support::*;

const USER: &str = "replica-signal-user";
/// The channel-native identity the fixture links to `USER` (fixed by `seed-e2e-fixture`).
const NATIVE_USER: &str = "e2e-user";
const ADMIN: &str = "replica-signal-bus";
const ADMIN_PW: &str = "replica-signal-bus-password-1";
const CAPABILITY_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const CHANNEL: &str = "replica-signal-http";
/// echo's longest sleep is 10 s; the cancel must end the turn well before the tool would return.
const HOLD: &str = r#"CALL_TOOL:echo__sleep:{"ms":10000}"#;
/// The login limiter's per-address backoff is shared by every test file on a cluster; a throttled login is retried this long.
const THROTTLE_BUDGET: Duration = Duration::from_secs(90);

fn clean() {
    for sql in [
        format!("DELETE FROM turn WHERE channel_instance_id = '{CHANNEL}'"),
        format!("DELETE FROM channel_outbound WHERE channel_instance_id = '{CHANNEL}'"),
    ] {
        if let Err(e) = psql_scalar(&sql) {
            eprintln!("replica_signal_bus cleanup failed ({sql}): {e:#}");
        }
    }
}

struct CleanOnExit;
impl Drop for CleanOnExit {
    fn drop(&mut self) {
        clean();
    }
}

fn base(pf: &PortForward) -> String {
    format!("http://127.0.0.1:{}", pf.local_port)
}

/// `POST /v1/session` through `base` (201 with a token), waiting out the login throttle (429).
fn login(http: &reqwest::blocking::Client, base: &str) -> Result<String> {
    let deadline = Instant::now() + THROTTLE_BUDGET;
    loop {
        let resp = http
            .post(format!("{base}/v1/session"))
            .json(&serde_json::json!({"type": "local", "username": ADMIN, "password": ADMIN_PW}))
            .send()
            .context("POST /v1/session")?;
        let status = resp.status().as_u16();
        let body = resp.text().unwrap_or_default();
        if status == 201 {
            let v: serde_json::Value = serde_json::from_str(&body)
                .with_context(|| format!("login body was not JSON: {body}"))?;
            return match v["token"].as_str() {
                Some(t) => Ok(t.to_string()),
                None => bail!("login answered 201 without a token: {body}"),
            };
        }
        if status != 429 || Instant::now() >= deadline {
            bail!("login through {base} answered {status}: {body}");
        }
        std::thread::sleep(Duration::from_secs(3));
    }
}

/// The coordinator's metrics (9004) of one pod, through a port-forward.
fn scrape(pod: &str) -> Result<String> {
    let pf = port_forward_to_pod(pod, 9004)?;
    let resp = reqwest::blocking::Client::new()
        .get(format!("{}/metrics", base(&pf)))
        .timeout(Duration::from_secs(15))
        .send()
        .context("GET /metrics")?;
    Ok(resp.text().unwrap_or_default())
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

#[test]
fn a_turn_cancelled_through_replica_b_stops_on_replica_a() -> Result<()> {
    ensure_control_plane()?;
    if wait_for_deployment("capability-echo", Duration::from_secs(120)) != RolloutOutcome::Ready {
        bail!("HARNESS_BROKEN: deployment/capability-echo never became Ready");
    }
    // Declared first, so it is dropped last: single mode is restored after everything else is torn down.
    let replicas = ensure_active_replicas(2)?;
    assert_eq!(replicas.pods.len(), 2, "two coordinator pods expected");
    let _ring = shared_ring();
    let conv = unique("conv-signal");
    let credential = seed_e2e_fixture_with_capability(
        CHANNEL,
        USER,
        &["capability:echo"],
        &[("echo", CAPABILITY_ENDPOINT, &[])],
    )?;
    let credential_file = write_temp_credential("replica-signal-bus", &credential);
    let pg_pf = PortForward::start("postgres", 5432)?;
    seed_local_admin_if_missing(&pg_url_host(pg_pf.local_port), ADMIN, ADMIN_PW)?;
    clean();
    let _clean = CleanOnExit;

    // Everything the cancel needs is ready before the turn starts: the tool's hold is only 10 s, and a login or a port-forward
    // after the turn is running would eat it.
    let http = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .context("building the HTTP client")?;
    let mut admin_access = Vec::new();
    for pod in &replicas.pods {
        let pf = port_forward_to_pod(pod, 9002)?;
        let token = login(&http, &base(&pf))?;
        admin_access.push((pod.clone(), pf, token));
    }

    let binary = channel_http_binary()?;
    let entry_pf = port_forward_to_pod(&replicas.pods[0], 9000)?;
    let adapter = ChannelHttpProcess::start(
        &binary,
        &format!("http://127.0.0.1:{}", entry_pf.local_port),
        CHANNEL,
        &credential_file,
    )?;
    let _say = adapter.say_in_background(NATIVE_USER, &conv, HOLD, &unique("k-sig"));
    let describe = || {
        format!(
            "rows {:?}",
            psql_scalar(&format!(
                "SELECT id || ' ' || state || ' ' || coalesce(end_reason, '-') || ' owner=' || owner_instance || ' flag=' || coalesce(cancel_requested_at::text, '-') FROM turn WHERE channel_instance_id = '{CHANNEL}' ORDER BY created_at"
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
    let owner_pod = wait_until(
        "the turn's owner mapping to a pod",
        Duration::from_secs(30),
        Duration::from_millis(500),
        || turn_owner_pod(&turn_id),
        describe,
    )?;
    let other_pod = replicas
        .pods
        .iter()
        .find(|p| **p != owner_pod)
        .with_context(|| format!("no pod other than the owner {owner_pod}"))?
        .clone();
    eprintln!("turn {turn_id} runs on {owner_pod}; cancelling through {other_pod}");

    let (_, other_pf, token) = admin_access
        .iter()
        .find(|(pod, _, _)| *pod == other_pod)
        .with_context(|| format!("no admin access prepared for {other_pod}"))?;
    let resp = http
        .post(format!("{}/admin/turns/{turn_id}/cancel", base(other_pf)))
        .bearer_auth(token)
        .send()
        .context("POST /admin/turns/:id/cancel")?;
    let status = resp.status().as_u16();
    let body = resp.text().unwrap_or_default();
    assert_eq!(status, 202, "cancel through the non-owner pod: {body}");

    wait_until(
        "the turn ending `cancelled` on its owner",
        Duration::from_secs(15),
        Duration::from_millis(500),
        || {
            let reason = turn_field(&conv, "end_reason", Some("ended"))?;
            Ok((reason == "cancelled").then_some(()))
        },
        describe,
    )?;
    let by_admin = psql_scalar(&format!(
        "SELECT t.cancel_requested_by = u.id FROM turn t, \"user\" u WHERE t.id = '{turn_id}' AND u.username = '{ADMIN}'"
    ))?;
    assert_eq!(
        by_admin.trim(),
        "t",
        "cancel_requested_by must be the admin that cancelled; {}",
        describe()
    );
    let metrics = scrape(&owner_pod)?;
    assert!(
        metrics
            .lines()
            .any(|l| l.trim() == "kubeclaw_signal_bus_connected 1"),
        "the owner pod's LISTEN connection should be up:\n{metrics}"
    );
    Ok(())
}
