//! Tool scratch end to end (docs/specs/2026-10-25-v2-tool-scratch.md section 7). Vehicle: `tool-slow:e2e`, registered as two
//! FOREGROUND tools, `scratchctl` (no `scratch_mib`: control) and `scratchevict` (`scratch_mib = 8`, `timeout_seconds = 300`).
//! Needs the images from `cd e2e && ./cluster-up.sh`. The two tests share one channel and run one at a time (`SERIAL`).
mod support;

use std::io::BufReader;
use std::process::{Child, Stdio};
use std::sync::{Arc, Mutex};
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

/// `kubectl get pods --watch` on the Job's pods; records whether a Failed+Evicted pod CREATED AFTER `started_at` was EVER
/// seen, and its message. The Job (and its pod) is deleted about 0.5 s after the call returns, so a poll can miss the
/// sighting; a watch cannot. A leftover Evicted pod from an earlier crashed run arrives as an initial ADDED event; its
/// `metadata.creationTimestamp` is before `started_at`, so it is ignored (otherwise the test could pass vacuously).
struct EvictionWatch {
    child: Child,
    seen: Arc<Mutex<Option<String>>>,
    reader: Option<std::thread::JoinHandle<()>>,
}

impl EvictionWatch {
    fn start(tool: &str, started_at: chrono::DateTime<chrono::Utc>) -> Result<Self> {
        let mut cmd = kubectl_cmd();
        cmd.args([
            "-n", NAMESPACE, "get", "pods", "-l", &format!("kubeclaw.io/tool={tool}"),
            "--watch", "--output-watch-events", "-o", "json",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
        let mut child = cmd.spawn().context("spawning kubectl get pods --watch")?;
        let out = child.stdout.take().ok_or_else(|| anyhow!("no kubectl stdout"))?;
        let seen = Arc::new(Mutex::new(None));
        let s2 = seen.clone();
        let reader = std::thread::spawn(move || {
            for ev in serde_json::Deserializer::from_reader(BufReader::new(out)).into_iter::<Value>() {
                let Ok(ev) = ev else { break };
                // Ignore pods that existed before this test began (RFC3339, second resolution: compare against a start
                // time truncated to the second, so a pod created in the same second is kept).
                let created = ev["object"]["metadata"]["creationTimestamp"]
                    .as_str()
                    .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
                    .map(|t| t.with_timezone(&chrono::Utc));
                if !created.is_some_and(|c| c >= started_at) {
                    continue;
                }
                let st = &ev["object"]["status"];
                if st["phase"] == "Failed" && st["reason"] == "Evicted" {
                    *s2.lock().unwrap() = Some(st["message"].as_str().unwrap_or("").to_string());
                }
            }
        });
        Ok(EvictionWatch { child, seen, reader: Some(reader) })
    }

    fn sighting(&self) -> Option<String> {
        self.seen.lock().unwrap().clone()
    }
}

impl Drop for EvictionWatch {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(r) = self.reader.take() {
            let _ = r.join();
        }
    }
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
/// eviction monitor evict the pod roughly 10 to 70 s later (not synchronously). On a cluster that enables
/// `LocalStorageCapacityIsolationFSQuotaMonitoring` the write would instead fail with ENOSPC and this test would not see an
/// eviction. If it fails to see one, run `kubectl describe pod` on the Job's pod (watch it while the test holds, the Job is
/// deleted when the call returns) BEFORE changing any number.
#[test]
fn an_over_limit_tool_is_evicted_and_the_model_sees_killed_evicted() -> Result<()> {
    ensure_control_plane()?;
    let t = Scratch::start()?;
    // Record the start time BEFORE the watch (truncated to the second: Kubernetes timestamps have second resolution, less a
    // 5 s margin for host/cluster clock skew; safe because the sweep below deletes this tool's leftover Jobs first), and
    // sweep leftover Jobs of this tool from earlier runs so a stale Evicted pod cannot satisfy the sighting.
    let started_at = {
        use chrono::{SubsecRound, Utc};
        Utc::now().trunc_subsecs(0) - chrono::Duration::seconds(5)
    };
    let swept = kubectl_cmd()
        .args(["-n", NAMESPACE, "delete", "jobs", "-l", &format!("kubeclaw.io/tool={EVICT}"), "--wait=true"])
        .output()
        .context("deleting leftover scratchevict Jobs")?;
    ensure!(swept.status.success(), "kubectl delete jobs failed: {}", String::from_utf8_lossy(&swept.stderr));
    let watch = EvictionWatch::start(EVICT, started_at)?;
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
    // The load-bearing check: an Evicted pod was EVER observed (not only that the text says so). The watch keeps running after
    // the Job is deleted, so give its reader a moment to deliver the event.
    let message = wait_until(
        "an Evicted pod to be observed by the watch",
        Duration::from_secs(10),
        Duration::from_millis(250),
        || Ok(watch.sighting()),
        || format!("no Failed+Evicted pod seen; the call took {elapsed:?} and returned: {text}"),
    )?;
    assert!(elapsed < Duration::from_secs(150), "the eviction must land well inside the 180 s hold: {elapsed:?}");
    assert!(message.contains("exceeds"), "the kubelet's message names the overrun: {message:?}");
    assert!(text.contains("killed: evicted"), "the model sees the eviction text, not a success: {text}");
    Ok(())
}
