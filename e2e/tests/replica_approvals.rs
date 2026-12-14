// e2e/tests/replica_approvals.rs
//
// Coordinator HA R8 (docs/specs/2026-12-11-v2-coordinator-ha.md, approvals through rows): an approval raised by a REAL gated tool call on
// one pod is decided through the OTHER pod's `/v1/approvals` API, and the owner's gate wakes from the database notification, not from its
// poll. This is the one test of the production wiring of the cross-replica wake (the keyed waiters on `kc_approval` that `server/wiring.rs`
// builds and `server/loops.rs` starts); the in-process tests cover the waiters themselves.
//
//   * `http_get` is flagged `requires_approval` by a direct UPDATE (as structured_approvals.rs) and restored by a Drop guard.
//   * The turn is started through pod 0's adapter, so pod 0 owns it and its gate. The fixture user logs in on BOTH pods (after the
//     port-forwards exist, before anything is timed), lists the pending approval on pod 1 and decides it there with the listed digest.
//   * The coordinators run with `KUBECLAW_COORDINATOR_SIGNAL_POLL_MS=10000` (`support::replicas::set_signal_poll`, restored on exit): the
//     gate's own poll of the row would only wake it 10 s after it began waiting. The decision is made within 4 s of the approval's
//     creation (checked from the database clock) and the tool's Job must appear within 5 s of the decision, which the poll cannot do.
//   * The tool ran exactly once (one new Job), the turn is `completed`, and there is exactly one `approved`/`allow` audit row, via `api`.
//
// COMPILE ONLY from an implementer's session -- the coordinator session runs it. Needs a Ready `tool-http-get:e2e` image and a coordinator
// image with migration 0116 (a `cluster-refresh.sh` after building the images). The test switches the Deployment to two active replicas
// itself and restores everything when it ends.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` and `--test-threads=1`, like every suite in this directory.
mod support;

use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, ensure, Context, Result};
use serde_json::{json, Value};
use support::replicas::{
    ensure_active_replicas, instance_of_pod, port_forward_to_pod, set_signal_poll,
};
use support::*;

const CHANNEL: &str = "replica-approvals-http";
const USER: &str = "replica-approvals-user";
const USER_PW: &str = "replica-approvals-user-pw-1";
const ADMIN: &str = "replica-approvals-admin";
const ADMIN_PW: &str = "replica-approvals-admin-pw-1";
const NATIVE_USER: &str = "e2e-user";
const GET_CALL: &str = "CALL_TOOL:http_get:{\"path\":\"/get\"}";
/// The gate's poll of its own row; a wake that comes sooner than this was a notification.
const SIGNAL_POLL_MS: u64 = 10_000;
/// The decision must follow the creation by less than this, or the poll could not be told from the notification.
const DECIDE_WITHIN_SECS: f64 = 4.0;
/// The tool's Job must exist this soon after the decision (the poll would need at least `SIGNAL_POLL_MS - DECIDE_WITHIN_SECS`).
const WAKE_WITHIN: Duration = Duration::from_secs(5);
const THROTTLE_BUDGET: Duration = Duration::from_secs(90);

fn sweep() {
    for sql in [
        "UPDATE tool_manifest SET requires_approval = false WHERE name = 'http_get'".to_string(),
        format!("DELETE FROM conversation WHERE channel_instance_id = '{CHANNEL}'"),
        format!("DELETE FROM turn WHERE channel_instance_id = '{CHANNEL}'"),
        format!("DELETE FROM channel_outbound WHERE channel_instance_id = '{CHANNEL}'"),
    ] {
        if let Err(e) = psql_scalar(&sql) {
            eprintln!("replica_approvals cleanup failed ({sql}): {e:#}");
        }
    }
}

struct CleanOnExit;
impl Drop for CleanOnExit {
    fn drop(&mut self) {
        sweep();
    }
}

fn base(pf: &PortForward) -> String {
    format!("http://127.0.0.1:{}", pf.local_port)
}

/// `POST /v1/session` through `base` as the fixture user, waiting out the login throttle (429); any other failure is returned at once.
fn login(http: &reqwest::blocking::Client, base: &str) -> Result<String> {
    let deadline = Instant::now() + THROTTLE_BUDGET;
    loop {
        let resp = http
            .post(format!("{base}/v1/session"))
            .json(&json!({"type": "local", "username": USER, "password": USER_PW}))
            .send()
            .context("POST /v1/session")?;
        let status = resp.status().as_u16();
        let body = resp.text().unwrap_or_default();
        if status == 201 {
            let v: Value = serde_json::from_str(&body)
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

fn epoch(sql_expr: &str, id: &str) -> Result<f64> {
    let out = psql_scalar(&format!(
        "SELECT extract(epoch from {sql_expr}) FROM approval_request WHERE id = '{id}'"
    ))?;
    out.trim()
        .parse()
        .with_context(|| format!("{sql_expr} of {id} was `{out}`"))
}

#[test]
fn a_decision_on_the_other_pod_wakes_the_owners_gate_before_its_poll() -> Result<()> {
    ensure_control_plane()?;
    // Declared first, so each guard drops after everything below it: the poll is unset first, single mode restored last.
    let replicas = ensure_active_replicas(2)?;
    assert_eq!(replicas.pods.len(), 2, "two coordinator pods expected");
    let poll = set_signal_poll(2, SIGNAL_POLL_MS)?;
    let pods = poll.pods.clone();
    assert_eq!(
        pods.len(),
        2,
        "two coordinator pods expected after the restart"
    );
    let _ring = shared_ring();
    let _clean = CleanOnExit;
    sweep();
    let credential = seed_e2e_fixture_with_capability_and(
        CHANNEL,
        USER,
        &[],
        &[],
        &[
            "--grant-tool",
            "http_get",
            "--register-tool",
            "http_get:tool-http-get:e2e:echo-passthrough",
        ],
    )?;
    let tag =
        psql_scalar("UPDATE tool_manifest SET requires_approval = true WHERE name = 'http_get'")?;
    ensure!(
        tag == "UPDATE 1",
        "flagging http_get: unexpected psql tag {tag:?}"
    );
    let credential_file = write_temp_credential("replica-approvals", &credential);

    // The fixture user gets a local password; everything slow (forwards, logins, the adapter) happens before the timed part.
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    let (ok, _, err) = run_admin_cli(
        &admin.binary,
        &admin.addr,
        &[
            "user",
            "set-password",
            "--username",
            USER,
            "--token",
            &admin.token,
        ],
        Some(&format!("{USER_PW}\n")),
    )?;
    ensure!(ok, "user set-password for {USER}: {err}");
    let binary = channel_http_binary()?;
    let chan0 = port_forward_to_pod(&pods[0], 9000)?;
    let admin0 = port_forward_to_pod(&pods[0], 9002)?;
    let admin1 = port_forward_to_pod(&pods[1], 9002)?;
    let adapter0 = ChannelHttpProcess::start(&binary, &base(&chan0), CHANNEL, &credential_file)?;
    let http = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?;
    let token0 = login(&http, &base(&admin0))?;
    let token1 = login(&http, &base(&admin1))?;
    let (pod0_instance, pod1_instance) = (
        instance_of_pod(&pods[0])?
            .with_context(|| format!("no live instance for pod {}", pods[0]))?,
        instance_of_pod(&pods[1])?
            .with_context(|| format!("no live instance for pod {}", pods[1]))?,
    );
    ensure!(
        pod0_instance != pod1_instance,
        "the two pods share one instance row"
    );
    // Sanity: the session issued on pod 0 is valid on pod 1 (rows, not memory), so the decision below is the user's own.
    ensure!(
        http.get(format!("{}/v1/approvals", base(&admin1)))
            .bearer_auth(&token0)
            .send()?
            .status()
            .is_success(),
        "the session of pod 0 must work on pod 1"
    );

    let conv = unique("conv-approvals");
    let hw: i64 = psql_scalar("SELECT coalesce(max(id), 0) FROM authz_audit")?
        .parse()
        .context("max(authz_audit.id)")?;
    let jobs_before = job_names()?;
    let turn = adapter0.say_in_background(NATIVE_USER, &conv, GET_CALL, &unique("k-approval"));

    // The pending approval is listed by pod 1 (a row, not pod 0's memory) with the digest to decide against.
    let (id, sha) = wait_until(
        "the pending http_get approval listed through pod 1",
        Duration::from_secs(90),
        Duration::from_millis(200),
        || {
            let page: Value = http
                .get(format!("{}/v1/approvals?status=pending", base(&admin1)))
                .bearer_auth(&token1)
                .send()
                .context("GET /v1/approvals on pod 1")?
                .json()
                .context("approvals page")?;
            let item = page["items"]
                .as_array()
                .and_then(|a| a.iter().find(|i| i["tool"] == "http_get"))
                .cloned();
            Ok(item.and_then(|i| {
                let sha = i["arguments_sha256"].as_str()?.to_string();
                Some((i["id"].as_str()?.to_string(), sha))
            }))
        },
        || "(no pending approval on pod 1)".to_string(),
    )?;
    let owner = psql_scalar(&format!(
        "SELECT t.owner_instance FROM approval_request a JOIN turn t ON t.id = a.turn_id::uuid WHERE a.id = '{id}'"
    ))?;
    ensure!(
        owner.trim() == pod0_instance,
        "the approval must be owned by pod 0 ({pod0_instance}), got {owner:?}"
    );

    let decided_at = Instant::now();
    let resp = http
        .post(format!("{}/v1/approvals/{id}/decision", base(&admin1)))
        .bearer_auth(&token1)
        .json(&json!({"decision": "approve", "arguments_sha256": sha}))
        .send()
        .context("POST /v1/approvals/:id/decision on pod 1")?;
    let status = resp.status().as_u16();
    let body: Value = resp.json().unwrap_or(Value::Null);
    ensure!(
        status == 200,
        "the decision through pod 1: HTTP {status} {body}"
    );
    ensure!(
        body["id"] == id.as_str() && body["status"] == "approved" && body["resolution"] == "api",
        "decision body: {body}"
    );

    // A finished tool Job is deleted, so every new Job seen is remembered for the exactly-once check below.
    let mut seen_jobs: Vec<String> = Vec::new();
    let first_job = wait_until(
        "the tool's Job after the decision",
        WAKE_WITHIN,
        Duration::from_millis(100),
        || Ok(job_names()?.into_iter().find(|j| !jobs_before.contains(j))),
        || "(no new Job: the owner's gate did not wake before its poll)".to_string(),
    )?;
    seen_jobs.push(first_job);
    let woke_after = decided_at.elapsed();

    // The poll cannot explain the wake: the gate began waiting at creation, the decision came within seconds, and its next poll
    // would be `SIGNAL_POLL_MS` after the wait began.
    let gap = epoch("decided_at", &id)? - epoch("created_at", &id)?;
    ensure!(
        gap < DECIDE_WITHIN_SECS,
        "decided {gap:.1} s after creation (limit {DECIDE_WITHIN_SECS} s): too slow to tell the notification from the poll"
    );

    let out = turn
        .join()
        .map_err(|_| anyhow!("the turn thread panicked"))??;
    ensure!(
        out.contains("url"),
        "the approved tool's output (httpbin /get echoes `url`) is missing: {out:?}"
    );
    for job in job_names()? {
        if !jobs_before.contains(&job) && !seen_jobs.contains(&job) {
            seen_jobs.push(job);
        }
    }
    ensure!(
        seen_jobs.len() == 1,
        "the tool must have run exactly once, new Jobs: {seen_jobs:?}"
    );
    let end = psql_scalar(&format!(
        "SELECT state || ' ' || coalesce(end_reason, '-') FROM turn WHERE channel_instance_id = '{CHANNEL}' AND conversation_ref = '{conv}' AND kind <> 'maintenance'"
    ))?;
    ensure!(
        end.trim() == "ended completed",
        "the turn must be completed: {end:?}"
    );
    let audit = psql_scalar(&format!(
        "SELECT count(*) || ' ' || coalesce(min(via), '-') FROM authz_audit WHERE id > {hw} AND resource = 'approval:http_get' AND reason = 'approved' AND verdict = 'allow' AND verb = 'invoke'"
    ))?;
    ensure!(
        audit.trim() == "1 api",
        "expected exactly one approved/allow audit row via api, got {audit:?}"
    );
    eprintln!("replica_approvals: the Job appeared {woke_after:?} after the decision (poll {SIGNAL_POLL_MS} ms, decided {gap:.2} s after creation)");
    Ok(())
}
