// e2e/tests/task_progress_output.rs
//
// Task progress notes and output spill (docs/specs/2026-10-30-v2-task-progress-and-output.md section 7): tool-slow (a stand-in for a
// third-party tool) registered as a BACKGROUND tool with `background_reporting = true` and an EMPTY `uses`, driven through real turns
// (fake-llm `CALL_TOOL`). The Job posts a progress note, uploads 9+ MiB through the real broker passthrough in 4 MiB chunks and prints a JSON
// value over the 8 MiB log cap; the coordinator delivers one follow-up whose End carries ONE `text/plain` attachment ref, read back from
// channel-http's `/unsolicited` and fetched from `/v1/blobs/<sha>`.
//
// The `slow` tool is flipped to reporting by SQL (the seed CLI has no reporting flag): `UPDATE tool_manifest SET background_reporting
// = true` AFTER the seed set the deadline (the `tool_manifest_reporting_needs_background` CHECK). The seed's upsert resets the column to
// false on conflict (Task 1, P18), so the next file's seed heals even a killed run; a drop guard created BEFORE the mutation (and
// dropped before `Cleanup`) additionally puts `false` back on every normal or panicking exit, so a file that does not seed never sees a
// reporting `slow`. `slowatt` declares `uses.attachments` and NO reporting (the not_declared case and the "later tool reads the
// handle" cases); `slowfg` is the same image without `background`.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` with the coordinator, broker and tool-slow images rebuilt from this branch
// (`bash e2e/build-images.sh --load kubeclaw-v2`), and must run with `--test-threads=1`.
mod support;

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, ensure, Context, Result};
use serde_json::{json, Value};
use sha2::Digest;
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const USER: &str = "tpo-user";
const NATIVE_USER: &str = "e2e-user";
const CHANNEL: &str = "tpo-http";
const ADMIN: &str = "tpo-admin";
const ADMIN_PW: &str = "tpo-admin-password-1";
const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const SLOW_IMAGE: &str = "tool-slow:e2e";
const BUDGET: Duration = Duration::from_secs(240);
const MIB: usize = 1024 * 1024;

/// Puts `slow.background_reporting` back to false on drop. Created BEFORE the mutation so a failing test cannot leave the shared
/// registration reporting for the next file.
struct RestoreReporting;
impl Drop for RestoreReporting {
    fn drop(&mut self) {
        if let Err(e) = psql_scalar("UPDATE tool_manifest SET background_reporting = false WHERE name = 'slow'") {
            eprintln!("could not restore the slow tool's reporting flag: {e:#}");
        }
    }
}

struct Cleanup;

impl Cleanup {
    // Deletes ALL `source = 'job'` task rows and all `capability = 'slow'` rows of the cluster: acceptable ONLY on the dedicated e2e cluster; never reuse elsewhere.
    fn sweep() {
        let _ = psql_scalar("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:e2e-cleanup', cancel_reason = 'e2e' WHERE source = 'job' AND status = 'running'");
        let reaped = wait_until("background Jobs to be reaped", Duration::from_secs(60), Duration::from_secs(1),
            || Ok(bg_jobs()?.is_empty().then_some(())), || format!("{:?}", bg_jobs()));
        if let Err(e) = reaped {
            eprintln!("task_progress_output cleanup: the reaper left Jobs behind, deleting them by label: {e:#}");
        }
        if let Err(e) = kubectl(&["-n", NAMESPACE, "delete", "jobs", "-l", "kubeclaw.io/source=background", "--wait=false"]) {
            eprintln!("task_progress_output cleanup: deleting Jobs by label failed: {e:#}");
        }
        for sql in [
            "DELETE FROM task WHERE source = 'job'".to_string(),
            "DELETE FROM task WHERE capability = 'slow' AND source = 'capability'".to_string(),
            format!("DELETE FROM conversation WHERE channel_instance_id = '{CHANNEL}'"),
            format!("DELETE FROM quota_bucket WHERE kind = 'llm_call' AND principal IN (SELECT id FROM \"user\" WHERE username = '{USER}')"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("task_progress_output cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        Cleanup::sweep();
    }
}

/// Names of the background Jobs (`kubeclaw-bg-*`) in the namespace.
fn bg_jobs() -> Result<Vec<String>> {
    Ok(job_names()?.into_iter().filter(|n| n.starts_with("kubeclaw-bg-")).collect())
}

fn wait_for<T>(what: &str, describe: impl Fn() -> String, probe: impl FnMut() -> Result<Option<T>>) -> Result<T> {
    wait_until(what, BUDGET, Duration::from_millis(500), probe, describe)
}

struct Env {
    adapter: ChannelHttpProcess,
    admin: AdminSession,
    broker_pf: PortForward,
    coord_pf: PortForward,
    credential_file: std::path::PathBuf,
    credential: String,
    binary: std::path::PathBuf,
    // declared before `_cleanup`: dropped first, so `slow` stops reporting before the rows go
    _restore: RestoreReporting,
    _cleanup: Cleanup,
    _serial: std::sync::MutexGuard<'static, ()>,
}

fn env() -> Result<Env> {
    let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    ensure_control_plane()?;
    let _ring = shared_ring();
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    background_jobs_configured(&admin)?;
    Cleanup::sweep();
    let credential = seed_e2e_fixture_with_capability_and(
        CHANNEL,
        USER,
        &["tool:slow", "tool:slowatt", "tool:slowfg", "tool:kubeclaw/list_tasks", "tool:kubeclaw/cancel_task", "capability:slow"],
        &[("slow", ECHO_ENDPOINT, &[])], // a same-NAMED capability, for the key-space negatives
        &[
            "--register-tool", &format!("slow:{SLOW_IMAGE}:"),
            "--register-tool", &format!("slowatt:{SLOW_IMAGE}:"),
            "--register-tool", &format!("slowfg:{SLOW_IMAGE}:"),
            "--tool-background", "slow:600",
            "--tool-background", "slowatt:600",
            "--tool-uses", r#"slowatt:{"attachments":true}"#,
            "--capability-uses", r#"slow:{"tasks":true}"#,
        ],
    )?;
    // The guard exists BEFORE the mutation: a failing UPDATE or test still puts `false` back.
    let restore = RestoreReporting;
    psql_scalar("UPDATE tool_manifest SET background_reporting = true WHERE name = 'slow'")?;
    let credential_file = write_temp_credential("tpo", &credential);
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(&binary, &format!("http://127.0.0.1:{}", coord_pf.local_port), CHANNEL, &credential_file)?;
    Ok(Env {
        adapter,
        admin,
        broker_pf: PortForward::start("broker", 8443)?,
        coord_pf,
        credential_file,
        credential,
        binary,
        _restore: restore,
        _cleanup: Cleanup,
        _serial: serial,
    })
}


/// The output bytes tool-slow generates for `report.output_bytes = n` (the SAME function as `reference/tool-slow` `output_slice`).
fn expected_output(n: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(n);
    let mut pos = 0u64;
    while out.len() < n {
        let line = format!("{:015}\n", pos / 16);
        let skip = (pos % 16) as usize;
        let take = (n - out.len()).min(16 - skip);
        out.extend_from_slice(&line.as_bytes()[skip..skip + take]);
        pos += take as u64;
    }
    out
}

/// The `tasks` array of the `kubeclaw/list_tasks` result inside a reply text (the text may frame the JSON; the first JSON object
/// that has a `tasks` array is taken).
fn tasks_of(text: &str) -> Result<Vec<Value>> {
    for (i, _) in text.match_indices('{') {
        if let Some(Ok(v)) = serde_json::Deserializer::from_str(&text[i..]).into_iter::<Value>().next() {
            if let Some(a) = v["tasks"].as_array() {
                return Ok(a.clone());
            }
        }
    }
    Err(anyhow!("no tasks array in {text}"))
}

/// The unsigned integer after `"<key>":` in a whitespace-free copy of `text` (the Job's printed `report` object rides the follow-up).
fn int_after(text: &str, key: &str) -> Option<u64> {
    let compact = text.replace(' ', "");
    let rest = compact.split(&format!("\"{key}\":")).nth(1)?;
    rest.chars().take_while(char::is_ascii_digit).collect::<String>().parse().ok()
}

impl Env {
    /// One model turn calling `tool` with `args`; returns the final text (which carries the started handle).
    fn start_tool(&self, tool: &str, conv: &str, args: Value) -> Result<String> {
        self.adapter.say(NATIVE_USER, conv, &format!("CALL_TOOL:{tool}:{args}"), &unique("tpo-key"))
    }

    /// The id from `task <id> started: background tool <tool>` (`background_jobs.rs`'s `handle` for an arbitrary tool name).
    fn handle_of(tool: &str, reply: &str) -> Result<String> {
        let rest = reply.split("task ").nth(1).ok_or_else(|| anyhow!("no task handle in: {reply}"))?;
        let id = rest.split_whitespace().next().unwrap_or_default().to_string();
        ensure!(reply.contains(&format!("task {id} started: background tool {tool}")), "unexpected handle text: {reply}");
        Ok(id)
    }

    /// The id from `task <id> started: background tool <something>` (any tool).
    fn handle(reply: &str) -> Result<String> {
        let rest = reply.split("task ").nth(1).ok_or_else(|| anyhow!("no task handle in: {reply}"))?;
        let id = rest.split_whitespace().next().unwrap_or_default().to_string();
        ensure!(reply.contains(&format!("task {id} started: background tool ")), "unexpected handle text: {reply}");
        Ok(id)
    }

    fn column(&self, id: &str, col: &str) -> Result<String> {
        psql_scalar(&format!("SELECT {col} FROM task WHERE id = '{id}'"))
    }

    fn job_exists(&self, id: &str) -> Result<bool> {
        Ok(bg_jobs()?.iter().any(|n| n == &format!("kubeclaw-bg-{id}")))
    }

    fn unsolicited(&self) -> Result<Vec<Value>> {
        let resp = reqwest::blocking::Client::new().get(format!("http://{}/unsolicited", self.adapter.http_addr)).timeout(Duration::from_secs(10)).send().context("GET /unsolicited")?;
        let v: Value = resp.json().context("/unsolicited was not JSON")?;
        v["ends"].as_array().cloned().ok_or_else(|| anyhow!("no ends array: {v}"))
    }

    /// Row state plus the Job's status and its pods. Never fails: a probe error is the text.
    fn describe(&self, id: &str) -> String {
        let row = psql_scalar(&format!("SELECT status || ' / ' || delivery_status || ' / reaped=' || (job_reaped_at IS NOT NULL) FROM task WHERE id = '{id}'"))
            .unwrap_or_else(|e| format!("(unreadable: {e:#})"));
        let job = kubectl(&["-n", NAMESPACE, "get", "job", &format!("kubeclaw-bg-{id}"), "-o", "jsonpath={.status}"]).unwrap_or_else(|e| format!("(no Job: {e:#})"));
        let pods = kubectl(&["-n", NAMESPACE, "get", "pods", "-l", &format!("job-name=kubeclaw-bg-{id}"), "-o", "wide"]).unwrap_or_else(|e| format!("(pods unreadable: {e:#})"));
        format!("row: {row}; job status: {job}; pods: {pods}")
    }

    /// The follow-up End (text + attachments) of task `id`, after `skip` earlier ends.
    fn follow_up(&self, id: &str, skip: usize) -> Result<Value> {
        let header = format!("[background task {id} from tool ");
        wait_for("the follow-up End", || self.describe(id), || {
            Ok(self.unsolicited()?.into_iter().skip(skip).find(|e| e["text"].as_str().is_some_and(|t| t.contains(&header))))
        })
    }

    /// `GET /v1/blobs/<sha>` through a port-forward of the blob listener, exactly as a real adapter fetches an attachment ref.
    fn fetch_blob(&self, sha: &str) -> Result<Vec<u8>> {
        let pf = PortForward::start("coordinator", 9001)?;
        let resp = reqwest::blocking::Client::new()
            .get(format!("http://127.0.0.1:{}/v1/blobs/{sha}", pf.local_port))
            .header("x-kubeclaw-instance", CHANNEL)
            .header("authorization", format!("Bearer {}", self.credential.trim()))
            .timeout(Duration::from_secs(120))
            .send()
            .context("GET /v1/blobs")?;
        ensure!(resp.status() == 200, "blob fetch: {}", resp.status());
        Ok(resp.bytes()?.to_vec())
    }
}

#[test]
fn a_reporting_job_posts_progress_that_list_tasks_shows() -> Result<()> {
    let env = env()?;
    let conv = unique("tpo-conv");
    let id = Env::handle(&env.start_tool("slow", &conv, json!({"seconds": 120, "report": {"note": "scanned 3 of 12"}}))?)?;
    wait_for("the progress note", || env.describe(&id), || {
        let note = env.column(&id, "progress_note")?;
        Ok((note == "scanned 3 of 12").then_some(()))
    })?;
    let listed = env.adapter.say(NATIVE_USER, &conv, "CALL_TOOL:kubeclaw/list_tasks:{}", &unique("k"))?;
    // P21: assert on THIS task's entry, never on the whole listing (another listed task may legitimately have `progress: null`)
    let entry = tasks_of(&listed)?.into_iter().find(|t| t["id"] == id.as_str()).ok_or_else(|| anyhow!("task {id} not listed in {listed}"))?;
    assert_eq!(entry["progress"], "scanned 3 of 12", "{entry}");
    assert!(entry["progress_at"].as_str().is_some(), "{entry}");
    // the Job's own result reports what the route answered, once it finishes
    env.adapter.say(NATIVE_USER, &conv, &format!("CALL_TOOL:kubeclaw/cancel_task:{{\"task_id\":\"{id}\"}}"), &unique("k"))?;
    Ok(())
}

#[test]
fn a_job_output_over_the_log_cap_is_delivered_as_an_attachment() -> Result<()> {
    let env = env()?;
    let before = env.unsolicited()?.len();
    let want = expected_output(9 * MIB);
    let want_sha = format!("{:x}", sha2::Sha256::digest(&want));
    let id = Env::handle(&env.start_tool("slow", &unique("tpo-conv"), json!({"seconds": 1, "report": {"output_bytes": 9 * MIB, "print_oversize": true}}))?)?;
    let end = env.follow_up(&id, before)?;
    let text = end["text"].as_str().unwrap();
    assert!(text.contains("finished: completed;"), "exit 0 + over-cap log + output completes: {}", &text[..text.len().min(300)]);
    assert!(text.ends_with("the tool's result is in its attached output"), "{}", &text[text.len().saturating_sub(120)..]);
    assert!(text.contains(&format!("output attached as att_{} (9437184 bytes, text/plain); first 16000 characters follow:", &want_sha[..12])));
    let preview_at = text.find("first 16000 characters follow:\n").unwrap() + "first 16000 characters follow:\n".len();
    assert_eq!(&text.as_bytes()[preview_at..preview_at + 16_000], &want[..16_000], "the preview is the first 16 000 characters");
    // exactly one text/plain ref, by reference; the file fetched from the blob listener matches byte for byte
    let atts = end["attachments"].as_array().ok_or_else(|| anyhow!("no attachments in {end}"))?;
    assert_eq!(atts.len(), 1, "{end}");
    assert_eq!((atts[0]["mime"].as_str(), atts[0]["name"].as_str(), atts[0]["sha256"].as_str()), (Some("text/plain"), Some("output.txt"), Some(want_sha.as_str())));
    let got = env.fetch_blob(&want_sha)?;
    assert_eq!(format!("{:x}", sha2::Sha256::digest(&got)), want_sha);
    assert_eq!(got, want);
    // bound to the conversation, columns cleared, delivered
    assert_eq!(psql_scalar(&format!("SELECT role FROM message_attachment ma JOIN message m ON m.id = ma.message_id WHERE ma.sha256 = '{want_sha}'"))?, "assistant");
    assert_eq!(env.column(&id, "COALESCE(output_sha256, 'cleared') || '/' || output_staged")?, "cleared/0");
    assert_eq!(env.column(&id, "status")?, "completed");
    assert_eq!(env.column(&id, "delivery_status")?, "delivered");
    // the Job printed what the routes answered
    assert_eq!(psql_scalar(&format!("SELECT count(*) FROM task_output_chunk WHERE task_id = '{id}'"))?, "0");
    Ok(())
}

#[test]
fn the_output_handle_is_readable_by_a_later_tool() -> Result<()> {
    let env = env()?;
    let before = env.unsolicited()?.len();
    let conv = unique("tpo-conv");
    let size = 6 * MIB; // above the 5 MiB `read_attachment` limit: the gateway route has none
    let want_sha = format!("{:x}", sha2::Sha256::digest(&expected_output(size)));
    let id = Env::handle(&env.start_tool("slow", &conv, json!({"seconds": 1, "report": {"output_bytes": size}}))?)?;
    let end = env.follow_up(&id, before)?;
    let sha = end["attachments"][0]["sha256"].as_str().ok_or_else(|| anyhow!("no ref in {end}"))?.to_string();
    assert_eq!(sha, want_sha);
    let handle = format!("att_{}", &sha[..12]);
    // A LATER background tool (`slowatt`, uses.attachments) in the SAME conversation fetches the bound handle through the gateway with ITS
    // delegation. `slowatt` is a background tool (P2): the model turn only returns its start text, and the Job's own result, which
    // carries `attachment: {status, mime, size, sha256}`, arrives in ITS follow-up.
    let before2 = env.unsolicited()?.len();
    let id2 = Env::handle_of("slowatt", &env.start_tool("slowatt", &conv, json!({"seconds": 1, "fetch_attachment": handle}))?)?;
    let end2 = env.follow_up(&id2, before2)?;
    let compact = end2["text"].as_str().unwrap().replace(' ', "");
    assert!(compact.contains("\"status\":200"), "{compact}");
    assert!(compact.contains(&format!("\"size\":{size}")), "{compact}");
    assert!(compact.contains(&format!("\"sha256\":\"{want_sha}\"")), "{compact}");
    Ok(())
}

#[test]
fn concurrent_reporting_jobs_each_deliver_their_own_bytes_whatever_the_gateway_answered() -> Result<()> {
    // Renamed from `a_busy_gateway...` (P3): permit exhaustion cannot be forced from outside the cluster, so this test does NOT claim a
    // 503 happened. Four concurrent reporting Jobs (the cluster-wide Job cap) upload 16 MiB each; the 503 retry loop itself is proven
    // by the tool-slow unit tests (wiremock 503 then 200, and 12 consecutive 503s) and the Task 6 integration tests
    // (`with_output_permits(0)`, `headers_only`). What this proves: concurrency, and whatever 503s the Jobs did meet, never
    // corrupt or lose bytes. The summed `retries_503` is only printed.
    let env = env()?;
    let before = env.unsolicited()?.len();
    let want = expected_output(16 * MIB);
    let want_sha = format!("{:x}", sha2::Sha256::digest(&want));
    let mut ids = Vec::new();
    for _ in 0..4 {
        ids.push(Env::handle(&env.start_tool("slow", &unique("tpo-conv"), json!({"seconds": 1, "report": {"output_bytes": 16 * MIB}}))?)?);
    }
    let mut retries = 0;
    for id in &ids {
        let end = env.follow_up(id, before)?;
        let text = end["text"].as_str().unwrap();
        assert!(text.contains("finished: completed;"), "{end}");
        assert_eq!(end["attachments"][0]["sha256"].as_str(), Some(want_sha.as_str()), "{id}: {end}");
        let compact = text.replace(' ', "");
        assert!(compact.contains("\"finish_ok\":true") && !compact.contains("\"error\":"), "{id}: the Job saw a failure: {text}");
        retries += int_after(text, "retries_503").unwrap_or(0);
    }
    eprintln!("summed retries_503 across the four Jobs: {retries}");
    assert_eq!(
        psql_scalar(&format!("SELECT count(*) FROM blob WHERE channel_instance_id = '{CHANNEL}' AND sha256 = '{want_sha}'"))?,
        "1",
        "identical bytes dedupe to one blob of this channel instance"
    );
    Ok(())
}

#[test]
fn an_output_for_a_channel_that_shows_no_attachments_is_still_bound_and_the_handle_resolves() -> Result<()> {
    // P15 / spec requirement 7: the binding is made by the store in the delivery flip and never consults `Features`. The newest adapter
    // session of the instance gets the follow-up, so replace the adapter with one that does NOT declare attachments.
    let mut env = env()?;
    env.adapter = ChannelHttpProcess::start_with_env(
        &env.binary,
        &format!("http://127.0.0.1:{}", env.coord_pf.local_port),
        CHANNEL,
        &env.credential_file,
        &[("KUBECLAW_CHANNEL_DECLARE_ATTACHMENTS", "false")],
    )?;
    let before = env.unsolicited()?.len();
    let conv = unique("tpo-conv");
    let want_sha = format!("{:x}", sha2::Sha256::digest(&expected_output(MIB)));
    let handle = format!("att_{}", &want_sha[..12]);
    let id = Env::handle(&env.start_tool("slow", &conv, json!({"seconds": 1, "report": {"output_bytes": MIB}}))?)?;
    let end = env.follow_up(&id, before)?;
    let text = end["text"].as_str().unwrap();
    assert!(end["attachments"].is_null(), "the channel declared no attachments: {end}");
    assert!(text.contains("[1 attachment(s) not shown: this channel does not support attachments]"), "{text}");
    assert!(text.contains(&handle), "the model's text still carries the handle: {text}");
    assert_eq!(
        psql_scalar(&format!("SELECT count(*) FROM message_attachment WHERE sha256 = '{want_sha}'"))?,
        "1",
        "bound although nothing could be shown"
    );
    // and the handle resolves: a later background tool of the same conversation reads it through the gateway
    let before2 = env.unsolicited()?.len();
    let id2 = Env::handle_of("slowatt", &env.start_tool("slowatt", &conv, json!({"seconds": 1, "fetch_attachment": handle}))?)?;
    let compact = env.follow_up(&id2, before2)?["text"].as_str().unwrap().replace(' ', "");
    assert!(compact.contains("\"status\":200") && compact.contains(&format!("\"size\":{MIB}")), "{compact}");
    Ok(())
}

#[test]
fn a_tool_without_reporting_is_refused_on_the_self_routes_and_the_capability_route_still_refuses_a_job() -> Result<()> {
    let env = env()?;
    let before = env.unsolicited()?.len();
    // `slowatt` holds a delegation (uses.attachments) but declares NO `reporting`: not_declared on the self route
    let id = Env::handle_of("slowatt", &env.start_tool("slowatt", &unique("tpo-conv"), json!({"seconds": 1, "report": {"note": "n", "output_bytes": 1000}}))?)?;
    let end = env.follow_up(&id, before)?;
    let compact = end["text"].as_str().unwrap().replace(' ', "");
    assert!(compact.contains("\"progress_status\":403"), "{compact}");
    assert!(compact.contains("\"chunks\":0") && compact.contains("\"finish_ok\":false"), "{compact}");
    assert!(end["attachments"].is_null(), "no output was stored: {end}");
    // the existing capability-route guarantee: a same-named capability service token has no route to a Job's progress (404, empty)
    let conv = unique("tpo-conv");
    let id2 = Env::handle(&env.start_tool("slow", &conv, json!({"seconds": 300}))?)?;
    wait_for("the Job to exist", || env.describe(&id2), || Ok(env.job_exists(&id2)?.then_some(())))?;
    let token = mint_service_token(&env.admin, "slow")?;
    let (s, b) = gateway_post_via_broker(env.broker_pf.local_port, &format!("/v1/tasks/job:{id2}/progress"), &token, &json!({"note": "x"}))?;
    assert_eq!((s, b.as_str()), (404, ""));
    env.adapter.say(NATIVE_USER, &conv, &format!("CALL_TOOL:kubeclaw/cancel_task:{{\"task_id\":\"{id2}\"}}"), &unique("k"))?;
    Ok(())
}
