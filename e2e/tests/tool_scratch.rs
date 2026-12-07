//! Tool scratch end to end (docs/specs/2026-10-25-v2-tool-scratch.md section 7). Vehicle: `tool-slow:e2e`, registered as three
//! FOREGROUND tools, `scratchctl` (no `scratch_mib`: control), `scratchevict` (`scratch_mib = 8`, `timeout_seconds = 300`) and
//! `scratchhygiene` (`needs_workspace`, `timeout_seconds = 50`; C1 job hygiene, on its own channel `scratch-hygiene-http`).
//! Needs the images from `cd e2e && ./cluster-up.sh`. The three tests run one at a time (`SERIAL`); the first two share one channel.
mod support;

use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{anyhow, ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const USER: &str = "scratch-user";
const NATIVE_USER: &str = "e2e-user";
const CHANNEL: &str = "scratch-http";
const IMAGE: &str = "tool-slow:e2e";
const CONTROL: &str = "scratchctl";
const EVICT: &str = "scratchevict";
const MIB: u64 = 1024 * 1024;

/// Restores the two tools' manifest rows and removes the suite's conversations, whatever the test did.
struct Restore;

impl Restore {
    fn sweep() {
        for sql in [
            format!("UPDATE tool_manifest SET scratch_mib = NULL, timeout_seconds = 30 WHERE name IN ('{CONTROL}', '{EVICT}')"),
            format!("DELETE FROM conversation WHERE channel_instance_id = '{CHANNEL}'"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("tool_scratch cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Drop for Restore {
    fn drop(&mut self) {
        Restore::sweep();
    }
}

struct Scratch {
    adapter: ChannelHttpProcess,
    _coord_pf: PortForward,
    _restore: Restore,
    _serial: std::sync::MutexGuard<'static, ()>,
}

impl Scratch {
    /// Seeds the two tools, then sets THIS suite's manifest values explicitly (the seed leaves `scratch_mib` NULL and
    /// `timeout_seconds` 30; the eviction tool needs 8 MiB and a 300 s timeout so the hold can outlast the kubelet's detection).
    fn start() -> Result<Self> {
        ensure_control_plane()?;
        let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        let _ring = shared_ring();
        let restore = Restore;
        Restore::sweep();
        let credential = seed_e2e_fixture(
            CHANNEL,
            USER,
            &[CONTROL, EVICT],
            &[(CONTROL, IMAGE, ""), (EVICT, IMAGE, "")],
        )?;
        psql_scalar(&format!("UPDATE tool_manifest SET scratch_mib = NULL, timeout_seconds = 30 WHERE name = '{CONTROL}'"))?;
        psql_scalar(&format!("UPDATE tool_manifest SET scratch_mib = 8, timeout_seconds = 300 WHERE name = '{EVICT}'"))?;
        let credential_file = write_temp_credential("scratch", &credential);
        let binary = channel_http_binary()?;
        let coord_pf = PortForward::start("coordinator", 9000)?;
        let adapter = ChannelHttpProcess::start(
            &binary,
            &format!("http://127.0.0.1:{}", coord_pf.local_port),
            CHANNEL,
            &credential_file,
        )?;
        Ok(Scratch { adapter, _coord_pf: coord_pf, _restore: restore, _serial: serial })
    }
}

/// The `"scratch": {...}` object inside the model's reply text, whitespace-agnostic (brace matched).
fn scratch_object(text: &str) -> Result<Value> {
    let at = text.find("\"scratch\"").ok_or_else(|| anyhow!("no \"scratch\" in the reply: {text}"))?;
    let open = at + text[at..].find('{').ok_or_else(|| anyhow!("no object after \"scratch\": {text}"))?;
    let mut depth = 0usize;
    for (i, c) in text[open..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return serde_json::from_str(&text[open..open + i + 1]).context("the scratch object was not JSON");
                }
            }
            _ => {}
        }
    }
    Err(anyhow!("unterminated scratch object: {text}"))
}

/// The message of the first kubelet `Evicted` Event on a pod of `tool` dated at or after `started_at`, if one exists yet. The
/// Event persists after the Job and its pod are deleted. An older Event (an earlier run) is ignored, so the test cannot pass
/// vacuously.
fn eviction_event(tool: &str, started_at: chrono::DateTime<chrono::Utc>) -> Result<Option<String>> {
    let out = kubectl(&[
        "-n", NAMESPACE, "get", "events", "--field-selector", "reason=Evicted,involvedObject.kind=Pod", "-o", "json",
    ])?;
    let list: Value = serde_json::from_str(&out).context("parsing kubectl get events")?;
    let prefix = format!("kubeclaw-tool-{tool}-");
    for ev in list["items"].as_array().into_iter().flatten() {
        if !ev["involvedObject"]["name"].as_str().is_some_and(|n| n.starts_with(&prefix)) {
            continue;
        }
        let when = ["firstTimestamp", "eventTime"]
            .iter()
            .filter_map(|k| ev[k].as_str())
            .next()
            .or_else(|| ev["metadata"]["creationTimestamp"].as_str())
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.with_timezone(&chrono::Utc));
        if when.is_some_and(|w| w >= started_at) {
            return Ok(Some(ev["message"].as_str().unwrap_or("").to_string()));
        }
    }
    Ok(None)
}

#[test]
fn a_tool_with_no_scratch_mib_gets_a_writable_tmp_with_home_and_tmpdir_pointing_at_it() -> Result<()> {
    ensure_control_plane()?;
    let t = Scratch::start()?;
    let args = json!({"scratch_bytes": 32 * MIB});
    let text = t.adapter.say(
        NATIVE_USER,
        &unique("scratch-conv"),
        &format!("CALL_TOOL:{CONTROL}:{args}"),
        &unique("scratch-key"),
    )?;
    let s = scratch_object(&text)?;
    assert_eq!(s["tmpdir"], "/tmp", "{text}");
    assert_eq!(s["home"], "/tmp", "{text}");
    assert_eq!(s["written"], 33_554_432u64, "{text}");
    assert!(s.get("error").is_none(), "the write and the $HOME/.cache write both succeeded: {text}");
    assert!(!text.contains("killed: evicted"), "{text}");
    Ok(())
}

/// TIMING-SENSITIVE. The tool writes 32 MiB into an 8 MiB `emptyDir` and holds it for 180 s; the kubelet's volume stats plus its
/// eviction monitor evict the pod roughly 10 to 70 s later (not synchronously). Verified on Kubernetes v1.35: a tool that traps
/// SIGTERM and exits 0 (as `tool-slow` does) leaves the pod `Succeeded` with NO reason, message or DisruptionTarget condition;
/// the only record is the kubelet's `Evicted` Event on the pod (`Warning`, "Usage of EmptyDir volume ... exceeds the limit"),
/// which is therefore the load-bearing assertion. On a cluster that enables `LocalStorageCapacityIsolationFSQuotaMonitoring`
/// the write would instead fail with ENOSPC and no eviction would occur. If no Event appears, run `kubectl describe pod` on the
/// Job's pod (watch it while the test holds) BEFORE changing any number.
#[test]
fn an_over_limit_tool_is_evicted_and_the_model_sees_killed_evicted() -> Result<()> {
    ensure_control_plane()?;
    let t = Scratch::start()?;
    // Record the start time first (truncated to the second: Kubernetes timestamps have second resolution, less a 5 s margin for
    // host/cluster clock skew), and sweep leftover Jobs of this tool from earlier runs.
    let started_at = {
        use chrono::{SubsecRound, Utc};
        Utc::now().trunc_subsecs(0) - chrono::Duration::seconds(5)
    };
    let swept = kubectl_cmd()
        .args(["-n", NAMESPACE, "delete", "jobs", "-l", &format!("kubeclaw.io/tool={EVICT}"), "--wait=true"])
        .output()
        .context("deleting leftover scratchevict Jobs")?;
    ensure!(swept.status.success(), "kubectl delete jobs failed: {}", String::from_utf8_lossy(&swept.stderr));
    let args = json!({"scratch_bytes": 32 * MIB, "hold_seconds": 180});
    let started = Instant::now();
    // Not `adapter.say`: its 60 s HTTP timeout is shorter than eviction (10-70 s) plus the tool's own settle.
    let resp = reqwest::blocking::Client::new()
        .post(format!("http://{}/message", t.adapter.http_addr))
        .json(&json!({
            "user": NATIVE_USER,
            "conversation": unique("scratch-conv"),
            "text": format!("CALL_TOOL:{EVICT}:{args}"),
            "idempotency_key": unique("scratch-key"),
        }))
        .timeout(Duration::from_secs(240))
        .send()
        .context("POST /message (eviction case)")?;
    ensure!(resp.status().is_success(), "channel-http returned {}", resp.status());
    let text = final_text(resp)?;
    let elapsed = started.elapsed();
    // The load-bearing check: the kubelet's Evicted Event for this call's pod (not only that the text says so).
    let message = wait_until(
        "the kubelet's Evicted Event",
        Duration::from_secs(20),
        Duration::from_millis(500),
        || eviction_event(EVICT, started_at),
        || format!("no Evicted Event seen; the call took {elapsed:?} and returned: {text}"),
    )?;
    assert!(elapsed < Duration::from_secs(150), "the eviction must land well inside the 180 s hold: {elapsed:?}");
    assert!(message.contains("exceeds"), "the kubelet's message names the overrun: {message:?}");
    assert!(text.contains("killed: evicted"), "the model sees the eviction text, not a success: {text}");
    Ok(())
}

const HYGIENE: &str = "scratchhygiene";
const HYGIENE_CHANNEL: &str = "scratch-hygiene-http";

/// Cleans the hygiene tool and its conversations, whatever the test did.
struct HygieneRestore;

impl HygieneRestore {
    fn sweep() {
        let sql = format!("DELETE FROM conversation WHERE channel_instance_id = '{HYGIENE_CHANNEL}'");
        if let Err(e) = psql_scalar(&sql) {
            eprintln!("tool_scratch hygiene cleanup failed ({sql}): {e:#}");
        }
        // Waits for the deletion, so a rerun cannot pick up a Job (or a terminating one) of the previous run.
        for job in hygiene_jobs(None).unwrap_or_default() {
            if let Some(name) = job["metadata"]["name"].as_str() {
                let _ = kubectl_cmd().args(["-n", NAMESPACE, "delete", "job", name, "--wait=true"]).output();
            }
        }
    }
}

impl Drop for HygieneRestore {
    fn drop(&mut self) {
        HygieneRestore::sweep();
    }
}

/// The foreground Jobs of the hygiene tool, not being deleted and (with `since`) created at or after it. A foreground Job's own
/// labels carry only `kubeclaw.io/source`; the tool name is in its name (`kubeclaw-tool-<tool>-...`) and on the pod template.
fn hygiene_jobs(since: Option<chrono::DateTime<chrono::Utc>>) -> Result<Vec<Value>> {
    let out = kubectl(&["-n", NAMESPACE, "get", "jobs", "-l", "kubeclaw.io/source=foreground", "-o", "json"])?;
    let list: Value = serde_json::from_str(&out).context("parsing kubectl get jobs")?;
    let prefix = format!("kubeclaw-tool-{HYGIENE}-");
    Ok(list["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|j| j["metadata"]["name"].as_str().is_some_and(|n| n.starts_with(&prefix)))
        .filter(|j| since.is_none() || j["metadata"]["deletionTimestamp"].is_null())
        .filter(|j| {
            since.is_none_or(|t| {
                j["metadata"]["creationTimestamp"]
                    .as_str()
                    .and_then(|c| chrono::DateTime::parse_from_rfc3339(c).ok())
                    .is_some_and(|c| c >= t)
            })
        })
        .cloned()
        .collect())
}

/// C1 job hygiene: a running foreground tool Job carries `ttlSecondsAfterFinished` 300 and the `foreground` source label; its token
/// Secret is owned by the Job (so a Job deletion garbage-collects it); a `needs_workspace` tool's workspace emptyDir has a
/// `sizeLimit`. The Job is deleted mid-run, and the turn must report a tool failure rather than hang.
#[test]
fn foreground_job_and_secret_carry_ttl_owner_and_bounded_workspace() -> Result<()> {
    ensure_control_plane()?;
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let _ring = shared_ring();
    let _restore = HygieneRestore;
    HygieneRestore::sweep();
    // Kubernetes timestamps have second resolution: truncate, less a 5 s margin for host/cluster clock skew.
    let started_at = {
        use chrono::{SubsecRound, Utc};
        Utc::now().trunc_subsecs(0) - chrono::Duration::seconds(5)
    };
    let credential = seed_e2e_fixture_with_workspace_tool(
        HYGIENE_CHANNEL,
        USER,
        &[HYGIENE],
        &[(HYGIENE, IMAGE, "")],
        &[HYGIENE],
    )?;
    psql_scalar(&format!("UPDATE tool_manifest SET scratch_mib = NULL, timeout_seconds = 50 WHERE name = '{HYGIENE}'"))?;
    let credential_file = write_temp_credential("scratch-hygiene", &credential);
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &binary,
        &format!("http://127.0.0.1:{}", coord_pf.local_port),
        HYGIENE_CHANNEL,
        &credential_file,
    )?;
    let args = json!({"seconds": 90});
    let turn = adapter.say_in_background(
        NATIVE_USER,
        &unique("hygiene-conv"),
        &format!("CALL_TOOL:{HYGIENE}:{args}"),
        &unique("hygiene-key"),
    );

    let job = wait_until(
        "the running foreground Job",
        Duration::from_secs(40),
        Duration::from_millis(300),
        || Ok(hygiene_jobs(Some(started_at))?.into_iter().next()),
        || format!("no foreground Job of {HYGIENE} appeared"),
    )?;
    let job_name = job["metadata"]["name"].as_str().context("job name")?.to_string();
    let job_uid = job["metadata"]["uid"].as_str().context("job uid")?.to_string();
    assert_eq!(job["spec"]["ttlSecondsAfterFinished"], 300, "{job}");

    // The workspace emptyDir is bounded (no attachments: 1 MiB).
    let volumes = job["spec"]["template"]["spec"]["volumes"].as_array().context("volumes")?;
    let workspace = volumes.iter().find(|v| v["name"] == "workspace").with_context(|| format!("no workspace volume: {job}"))?;
    // No attachments: the 1 MiB headroom alone, as the decimal string the coordinator sets.
    assert_eq!(workspace["emptyDir"]["sizeLimit"], "1048576", "{workspace}");

    // The token Secret is created after the Job and owned by it.
    let secret_name = wait_until(
        "the Job's token Secret",
        Duration::from_secs(20),
        Duration::from_millis(300),
        || {
            let out = kubectl(&["-n", NAMESPACE, "get", "secrets", "-o", "json"])?;
            let list: Value = serde_json::from_str(&out).context("parsing kubectl get secrets")?;
            Ok(list["items"].as_array().into_iter().flatten().find_map(|s| {
                let name = s["metadata"]["name"].as_str()?;
                let owned = s["metadata"]["ownerReferences"].as_array()?.iter().any(|o| o["uid"] == job_uid.as_str());
                (name.starts_with("kubeclaw-tool-token-") && owned).then(|| name.to_string())
            }))
        },
        || format!("no kubeclaw-tool-token-* Secret owned by Job {job_name} ({job_uid})"),
    )?;
    let secret: Value = serde_json::from_str(&kubectl(&["-n", NAMESPACE, "get", "secret", &secret_name, "-o", "json"])?)?;
    let owner = &secret["metadata"]["ownerReferences"][0];
    assert_eq!(owner["kind"], "Job", "{secret}");
    assert_eq!(owner["name"], job_name.as_str(), "{secret}");
    assert_eq!(owner["uid"], job_uid.as_str(), "{secret}");

    // Deleting the Job (Background) garbage-collects the Secret.
    kubectl(&["-n", NAMESPACE, "delete", "job", &job_name, "--cascade=background", "--wait=false"])?;
    wait_until(
        "the owned Secret's garbage collection",
        Duration::from_secs(30),
        Duration::from_millis(500),
        || {
            let out = kubectl_cmd().args(["-n", NAMESPACE, "get", "secret", &secret_name, "--ignore-not-found", "-o", "name"]).output()?;
            Ok(String::from_utf8_lossy(&out.stdout).trim().is_empty().then_some(()))
        },
        || format!("Secret {secret_name} still exists 30 s after its Job was deleted"),
    )?;

    // The turn ends (does not hang) and does not report success.
    let text = turn.join().map_err(|_| anyhow!("turn thread panicked"))??;
    eprintln!("turn text after the Job was deleted: {text}");
    // Which failure the coordinator reports depends on what it observes first once the Job is gone: the killed pod (`tool exited
    // 137`), a vanished Job (`tool exited 1: the tool could not be run`) or the deadline (`tool timed out`). All are failures;
    // none is a hang or a success.
    assert!(
        text.contains("tool timed out") || text.contains("tool exited"),
        "the turn reports the tool failure: {text}"
    );
    Ok(())
}
