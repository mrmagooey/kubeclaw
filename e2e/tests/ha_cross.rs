// e2e/tests/ha_cross.rs
//
// Coordinator HA R11 (docs/specs/2026-12-11-v2-coordinator-ha.md, section 9 "Full HA e2e suite"): cross-replica behaviour with THREE
// active replicas on the HA profile (`e2e/manifests-ha`, `KUBECLAW_E2E_COORDINATOR_REPLICAS=3`, fixture-less `kubeclaw-e2e-2`). Each
// replica has its own pod IP, so the forwards (`x-kubeclaw-forward-to`), the row-based approvals and cancels and the outbox drain run
// over real addresses, which the process tests (every replica on 127.0.0.1) cannot show.
//
//   * `a_cancel_sent_to_another_replica_stops_the_turn`: a turn held in a tool on pod 0 is cancelled by the channel's CANCEL arriving
//     through a second adapter of the same instance attached to pod 1; the turn ends `cancelled` on its owner and its Job is reaped.
//   * `an_approval_raised_on_one_replica_is_decided_by_api_on_another`: the gate runs on pod 0, the approval is listed and decided
//     through pod 1's `/v1/approvals`, and pod 2's approval stream sees `approval.created` and then `approval.resolved`, in id order.
//   * `an_approval_is_decided_by_chat_code_through_an_adapter_on_another_replica`: the text prompt reaches the origin adapter on pod 0;
//     `/approve CODE` sent through an adapter on pod 2 decides the row.
//   * `approval_prompts_of_one_conversation_reach_the_adapter_in_creation_order_across_replicas`: two turns of ONE conversation, owned
//     by pod 0 and pod 2, raise one prompt each; both origin adapters are gone, so the prompts and Ends reach the only session, on pod 1,
//     which owns neither turn. The turns are serialized (turn 2 waits queued until turn 1, its approval and its tool are done), so the
//     outbox rows are created in the causal order prompt-1, end-1, prompt-2, end-2 and each is drained before the next exists. The test
//     proves that causal chain is delivered once each, in that order (the outbox row order), from turns owned by two replicas to an
//     adapter on a third. It does NOT prove reordering safety under a concurrent backlog (none can form here); that is the R9 outbox
//     ordering tests' job.
//   * `an_approval_stream_resumes_on_another_replica_after_a_kill_with_no_reset`: an approval stream on pod 0 sees `approval.created`;
//     pod 0's container is SIGKILLed; the approval is decided on pod 2; a stream opened on pod 2 with the last id seen replays
//     `approval.resolved` with no `reset` and no `snapshot`.
//   * `activity_detail_and_delegated_list_work_from_every_replica`: a running turn (pod 0) and an ended turn (pod 1) are read through
//     each replica's `/v1/activity/turns/:id` and lists, and a delegate's `/v1/delegated/activity/turns` shows the running turn from
//     every replica; `kubeclaw_admin_forwarded_total{result="ok"}` rises on each replica that does not own a turn it was asked for.
//
// Gated calls use a `tool-slow:e2e` tool flagged `requires_approval` (the fake LLM's `CALL_TOOL:` / `CALL_TOOLS:` directives call it).
// Races are forced by order (a held tool, a killed adapter, a killed container), never by sleeps; every wait has a deadline. Logs of
// every coordinator container are followed (`PodLogs`) and printed on failure. Every test ends with the three replicas Ready again;
// the file is retried whole (gate/whole-file-retry.txt).
//
// COMPILE ONLY from an implementer's session -- the coordinator session runs it on the HA profile with `--test-threads=1`.
mod support;

use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use serde_json::{json, Value};
use support::ha::*;
use support::replicas::{
    ensure_ha_profile, instance_of_pod, kill_container, metric_sum, pod_container_id,
    port_forward_to_pod, scrape_metrics, turn_owner_pod, wait_ha_ready, PodLogs,
};
use support::*;

const USER: &str = "ha-cross-user";
const USER_PW: &str = "ha-cross-user-password-1";
const DELEGATE: &str = "ha-cross-delegate";
const DELEGATE_PW: &str = "ha-cross-delegate-password-1";
/// Not gated: holds a turn inside a tool call.
const HOLD_TOOL: &str = "haxhold";
/// Flagged `requires_approval`: every call raises an approval.
const GATE_TOOL: &str = "haxgate";
const BUDGET: Duration = Duration::from_secs(120);

/// Cleans the channels (and the delegate's grants) at start and on drop, then waits for the three replicas.
struct CleanOnExit {
    channels: Vec<String>,
}

impl CleanOnExit {
    fn new(channels: &[&str]) -> CleanOnExit {
        let g = CleanOnExit {
            channels: channels.iter().map(|c| c.to_string()).collect(),
        };
        g.sweep();
        g
    }

    fn sweep(&self) {
        let refs: Vec<&str> = self.channels.iter().map(String::as_str).collect();
        clean_channels(&refs, &[USER]);
        let sql = format!(
            "DELETE FROM access_grant WHERE delegate_id IN (SELECT id FROM \"user\" WHERE username = '{DELEGATE}')"
        );
        if let Err(e) = psql_scalar(&sql) {
            eprintln!("ha_cross cleanup failed ({sql}): {e:#}");
        }
    }
}

impl Drop for CleanOnExit {
    fn drop(&mut self) {
        self.sweep();
        if let Err(e) = wait_ha_ready() {
            eprintln!("ha_cross cleanup: the three replicas did not come back: {e:#}");
        }
    }
}

fn start() -> Result<Vec<String>> {
    ensure_control_plane()?;
    let pods = ensure_ha_profile()?;
    ensure!(pods.len() == 3, "three coordinator pods expected: {pods:?}");
    let _ring = shared_ring();
    Ok(pods)
}

/// Seeds `channel` for [`USER`] with the hold tool and the gated tool (both `tool-slow:e2e`, foreground, timeout 300 s).
fn seed_gated(channel: &str) -> Result<HaChannel> {
    let credential = seed_e2e_fixture(
        channel,
        USER,
        &[HOLD_TOOL, GATE_TOOL],
        &[(HOLD_TOOL, SLOW_IMAGE, ""), (GATE_TOOL, SLOW_IMAGE, "")],
    )?;
    psql_scalar(&format!(
        "UPDATE tool_manifest SET timeout_seconds = {TOOL_TIMEOUT_SECONDS} WHERE name IN ('{HOLD_TOOL}', '{GATE_TOOL}')"
    ))?;
    psql_scalar(&format!(
        "UPDATE tool_manifest SET requires_approval = false WHERE name = '{HOLD_TOOL}'"
    ))?;
    let tag = psql_scalar(&format!(
        "UPDATE tool_manifest SET requires_approval = true WHERE name = '{GATE_TOOL}'"
    ))?;
    ensure!(
        tag.trim() == "UPDATE 1",
        "flagging {GATE_TOOL}: unexpected psql tag {tag:?}"
    );
    Ok(HaChannel {
        id: channel.to_string(),
        user: USER.to_string(),
        credential_file: write_temp_credential(channel, &credential),
    })
}

/// One call of the gated tool whose result echoes `marker`.
fn gate_call(marker: &str) -> String {
    format!(r#"CALL_TOOL:{GATE_TOOL}:{{"seconds":1,"echo":"{marker}"}}"#)
}

fn live_instance(pod: &str) -> Result<String> {
    instance_of_pod(pod)?.with_context(|| format!("no live coordinator_instance row for {pod}"))
}

fn base(pf: &PortForward) -> String {
    format!("http://127.0.0.1:{}", pf.local_port)
}

/// The one turn row of a conversation once it exists.
fn the_turn(channel: &str, conv: &str) -> Result<Option<TurnRow>> {
    Ok(turns_in(channel, conv)?.into_iter().next())
}

/// Waits until the conversation's first turn runs inside a call of `tool` (its Job exists).
fn wait_inside(channel: &str, conv: &str, tool: &str) -> Result<TurnRow> {
    wait_until(
        &format!("{channel}/{conv} running inside {tool}"),
        BUDGET,
        Duration::from_millis(500),
        || {
            let Some(t) = the_turn(channel, conv)? else {
                return Ok(None);
            };
            Ok((t.state == "running" && !live_tool_jobs(tool, &t.id)?.is_empty()).then_some(t))
        },
        || describe_turns(&[channel]),
    )
}

/// Waits until the turn row `id` has ended.
fn wait_turn_ended(channel: &str, conv: &str, id: &str) -> Result<TurnRow> {
    wait_until(
        &format!("turn {id} ended"),
        Duration::from_secs(180),
        Duration::from_secs(1),
        || {
            Ok(turns_in(channel, conv)?
                .into_iter()
                .find(|t| t.id == id && t.state == "ended"))
        },
        || describe_turns(&[channel]),
    )
}

/// The approval rows of a conversation in creation order: `(id, turn_id, state, resolution, arguments_sha256)`.
fn approvals_of(conv: &str) -> Result<Vec<[String; 5]>> {
    let out = psql_scalar(&format!(
        "SELECT id || '|' || turn_id || '|' || state || '|' || coalesce(resolution, '-') || '|' || arguments_sha256 \
         FROM approval_request WHERE conversation_ref = '{conv}' ORDER BY created_at, id"
    ))?;
    out.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let f: Vec<&str> = l.trim().split('|').collect();
            match f.as_slice() {
                [a, b, c, d, e] => Ok([a, b, c, d, e].map(|s| s.to_string())),
                _ => Err(anyhow!("unexpected approval row {l:?}")),
            }
        })
        .collect()
}

/// `POST /v1/approvals/:id/decision` (approve) through `base` as `token`; the recorded object.
fn approve_by_api(base: &str, token: &str, id: &str, sha: &str) -> Result<Value> {
    let resp = reqwest::blocking::Client::new()
        .post(format!("{base}/v1/approvals/{id}/decision"))
        .bearer_auth(token)
        .json(&json!({"decision": "approve", "arguments_sha256": sha}))
        .timeout(Duration::from_secs(40))
        .send()
        .context("POST /v1/approvals/:id/decision")?;
    let status = resp.status().as_u16();
    let body: Value = resp.json().unwrap_or(Value::Null);
    ensure!(
        status == 200,
        "decision through {base}: HTTP {status} {body}"
    );
    ensure!(
        body["id"] == id && body["status"] == "approved" && body["resolution"] == "api",
        "decision body: {body}"
    );
    Ok(body)
}

/// The text approval prompts for the gated tool an adapter received (an undeclared adapter gets them as unsolicited replies).
fn text_prompts(adapter: &ChannelHttpProcess) -> Result<Vec<Value>> {
    Ok(adapter
        .unsolicited()?
        .into_iter()
        .filter(|e| {
            e["text"]
                .as_str()
                .is_some_and(|t| t.starts_with("Approval needed:") && t.contains(GATE_TOOL))
        })
        .collect())
}

fn audit_high_water() -> Result<i64> {
    psql_scalar("SELECT coalesce(max(id), 0) FROM authz_audit")?
        .trim()
        .parse()
        .context("max(authz_audit.id)")
}

/// `count via` of the approved/allow audit rows of the gated tool after `hw`.
fn approved_audit(hw: i64) -> Result<String> {
    Ok(psql_scalar(&format!(
        "SELECT count(*) || ' ' || coalesce(min(via), '-') FROM authz_audit WHERE id > {hw} \
         AND resource = 'approval:{GATE_TOOL}' AND reason = 'approved' AND verdict = 'allow' AND verb = 'invoke'"
    ))?
    .trim()
    .to_string())
}

/// The admin session the tests use, and the fixture user's local password (the approval API is the turn's own user's).
fn admin_with_user_password() -> Result<AdminSession> {
    let admin = admin_session(HA_ADMIN, HA_ADMIN_PW)?;
    set_local_password(&admin, USER, USER_PW)?;
    Ok(admin)
}

/// Runs the body, prints the followed coordinator logs when it fails.
fn logged(tag: &str, body: impl FnOnce() -> Result<()>) -> Result<()> {
    let logs = PodLogs::start(tag);
    let r = body();
    if r.is_err() {
        logs.failed();
    }
    r
}

#[test]
fn a_cancel_sent_to_another_replica_stops_the_turn() -> Result<()> {
    const CHANNEL: &str = "ha-cross-cancel";
    let pods = start()?;
    let _clean = CleanOnExit::new(&[CHANNEL]);
    logged("ha-cross-cancel", || {
        let ch = seed_gated(CHANNEL)?;
        let (owner_pod, other_pod) = (pods[0].as_str(), pods[1].as_str());
        let entry = adapter_on(owner_pod, &ch)?;
        let canceller = adapter_on(other_pod, &ch)?;
        let (owner_instance, other_instance) =
            (live_instance(owner_pod)?, live_instance(other_pod)?);
        wait_sessions(CHANNEL, &[&owner_instance, &other_instance])?;

        let conv = unique("ha-cancel");
        let sent = entry.adapter.say_in_background(
            NATIVE_USER,
            &conv,
            &hold(HOLD_TOOL, 240),
            &unique("k"),
        );
        let turn = wait_inside(CHANNEL, &conv, HOLD_TOOL)?;
        ensure!(
            turn_owner_pod(&turn.id)?.as_deref() == Some(owner_pod),
            "the turn entering through {owner_pod} must be owned there: {}",
            describe_turns(&[CHANNEL])
        );

        // The CANCEL arrives on pod 1's session; the turn runs on pod 0.
        let reply = canceller.adapter.cancel(NATIVE_USER, &conv)?;
        ensure!(
            reply["cancelled"] == true && reply["text"] == "cancelled",
            "the CANCEL through {other_pod} must be acknowledged: {reply}"
        );
        // The hold is 240 s: a turn that ends within the budget was stopped by the cancel.
        let ended = wait_turn_ended(CHANNEL, &conv, &turn.id)?;
        ensure!(
            ended.end_reason == "cancelled" && ended.owner == turn.owner && ended.resume_count == 0,
            "ended cancelled on its owner, never resumed: {}",
            describe_turns(&[CHANNEL])
        );
        let flagged = psql_scalar(&format!(
            "SELECT cancel_requested_at IS NOT NULL FROM turn WHERE id = '{}'",
            turn.id
        ))?;
        ensure!(
            flagged.trim() == "t",
            "the cancel is recorded on the row: {flagged:?}"
        );
        let text = sent
            .join()
            .map_err(|_| anyhow!("the turn thread panicked"))??;
        ensure!(
            text.contains("turn_cancelled"),
            "the origin adapter's request ends turn_cancelled: {text:?}"
        );
        wait_until(
            "the cancelled turn's tool Job reaped",
            Duration::from_secs(90),
            Duration::from_secs(1),
            || {
                Ok(live_tool_jobs(HOLD_TOOL, &turn.id)?
                    .is_empty()
                    .then_some(()))
            },
            || format!("{:?}", live_tool_jobs(HOLD_TOOL, &turn.id)),
        )?;
        ensure!(
            ends_for(&canceller.adapter, &turn.id)?.is_empty(),
            "the turn's End goes to its origin session, not to the canceller's"
        );
        Ok(())
    })
}

#[test]
fn an_approval_raised_on_one_replica_is_decided_by_api_on_another() -> Result<()> {
    const CHANNEL: &str = "ha-cross-api";
    let pods = start()?;
    let _clean = CleanOnExit::new(&[CHANNEL]);
    logged("ha-cross-api", || {
        let ch = seed_gated(CHANNEL)?;
        let _admin = admin_with_user_password()?;
        let entry = adapter_on(&pods[0], &ch)?;
        let (api1, api2) = (
            port_forward_to_pod(&pods[1], 9002)?,
            port_forward_to_pod(&pods[2], 9002)?,
        );
        let (b1, b2) = (base(&api1), base(&api2));
        let tok1 = login_local(&b1, USER, USER_PW)?;
        let tok2 = login_local(&b2, USER, USER_PW)?;
        // The third replica (neither the gate's nor the decider's) streams the user's approval events.
        let events = IdSse::start(
            reqwest::blocking::Client::new()
                .get(format!("{b2}/v1/approval-events"))
                .bearer_auth(&tok2)
                .timeout(Duration::from_secs(600)),
        );
        events.wait_frame("snapshot", BUDGET, |_| true)?;

        let conv = unique("ha-api");
        let hw = audit_high_water()?;
        let sent = entry.adapter.say_in_background(
            NATIVE_USER,
            &conv,
            &gate_call("decided-by-api"),
            &unique("k"),
        );
        let (id, sha) = wait_until(
            "the pending approval listed through pod 1",
            BUDGET,
            Duration::from_millis(250),
            || {
                let (status, page) = api_get(&b1, &tok1, "/v1/approvals?status=pending")?;
                ensure!(status == 200, "GET /v1/approvals on pod 1: {status} {page}");
                Ok(page["items"]
                    .as_array()
                    .and_then(|a| a.iter().find(|i| i["tool"] == GATE_TOOL))
                    .and_then(|i| {
                        Some((
                            i["id"].as_str()?.to_string(),
                            i["arguments_sha256"].as_str()?.to_string(),
                        ))
                    }))
            },
            || describe_turns(&[CHANNEL]),
        )?;
        let owner = psql_scalar(&format!(
            "SELECT ci.pod_name FROM approval_request a JOIN turn t ON t.id = a.turn_id::uuid \
             JOIN coordinator_instance ci ON ci.id = t.owner_instance WHERE a.id = '{id}'"
        ))?;
        ensure!(
            owner.trim() == pods[0],
            "the gate runs on {} (the entry pod), got {owner:?}",
            pods[0]
        );
        approve_by_api(&b1, &tok1, &id, &sha)?;

        let out = sent
            .join()
            .map_err(|_| anyhow!("the turn thread panicked"))??;
        ensure!(
            out.contains("decided-by-api"),
            "the approved tool's result reaches the reply: {out:?}"
        );
        let created = events.wait_frame("approval.created", BUDGET, |d| d["id"] == id.as_str())?;
        let resolved =
            events.wait_frame("approval.resolved", BUDGET, |d| d["id"] == id.as_str())?;
        ensure!(
            resolved.data["status"] == "approved",
            "approval.resolved: {:?}",
            resolved.data
        );
        let seq = |f: &IdFrame| -> Result<u64> {
            f.id.as_deref()
                .with_context(|| format!("{} carries no id", f.name))?
                .parse()
                .with_context(|| format!("{} id {:?}", f.name, f.id))
        };
        ensure!(
            seq(&created)? < seq(&resolved)?,
            "created ({:?}) before resolved ({:?})",
            created.id,
            resolved.id
        );
        let mine: Vec<String> = events
            .frames()
            .into_iter()
            .filter(|f| f.data["id"] == id.as_str())
            .map(|f| f.name)
            .collect();
        ensure!(
            mine == ["approval.created", "approval.resolved"],
            "pod 2's stream: each event of the approval once, in order: {mine:?}"
        );

        let turn = the_turn(CHANNEL, &conv)?.context("no turn row")?;
        let ended = wait_turn_ended(CHANNEL, &conv, &turn.id)?;
        ensure!(
            ended.end_reason == "completed" && ended.resume_count == 0,
            "{}",
            describe_turns(&[CHANNEL])
        );
        let jobs = tool_jobs_of_turn(GATE_TOOL, &turn.id)?;
        ensure!(jobs.len() == 1, "the approved tool ran once: {jobs:?}");
        ensure!(
            approved_audit(hw)? == "1 api",
            "one approved/allow audit row via api: {:?}",
            approved_audit(hw)
        );
        Ok(())
    })
}

#[test]
fn an_approval_is_decided_by_chat_code_through_an_adapter_on_another_replica() -> Result<()> {
    const CHANNEL: &str = "ha-cross-code";
    let pods = start()?;
    let _clean = CleanOnExit::new(&[CHANNEL]);
    logged("ha-cross-code", || {
        let ch = seed_gated(CHANNEL)?;
        let (owner_pod, other_pod) = (pods[0].as_str(), pods[2].as_str());
        let entry = adapter_on(owner_pod, &ch)?;
        let decider = adapter_on(other_pod, &ch)?;
        let (owner_instance, other_instance) =
            (live_instance(owner_pod)?, live_instance(other_pod)?);
        wait_sessions(CHANNEL, &[&owner_instance, &other_instance])?;

        let conv = unique("ha-code");
        let hw = audit_high_water()?;
        let sent = entry.adapter.say_in_background(
            NATIVE_USER,
            &conv,
            &gate_call("decided-by-code"),
            &unique("k"),
        );
        let prompt = wait_until(
            "the text prompt at the origin adapter (pod 0)",
            BUDGET,
            Duration::from_millis(500),
            || Ok(text_prompts(&entry.adapter)?.into_iter().next()),
            || describe_turns(&[CHANNEL]),
        )?;
        let text = prompt["text"].as_str().unwrap_or_default();
        let code = approval_prompt_code(text);
        ensure!(code.len() == 6, "no /approve code in the prompt: {text:?}");
        ensure!(
            text_prompts(&decider.adapter)?.is_empty(),
            "the prompt goes to the origin session only"
        );
        let turn = the_turn(CHANNEL, &conv)?.context("no turn row")?;
        ensure!(
            turn_owner_pod(&turn.id)?.as_deref() == Some(owner_pod),
            "the gate runs on {owner_pod}: {}",
            describe_turns(&[CHANNEL])
        );

        // The command arrives on pod 2's session and decides the row the owner's gate waits on.
        let (status, body) = decider.adapter.say_raw(
            NATIVE_USER,
            &conv,
            &format!("/approve {code}"),
            &unique("k-code"),
        )?;
        let last = parse_sse_events(&body).pop().unwrap_or(Value::Null);
        ensure!(
            status < 500
                && last["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("Approved.")),
            "/approve through {other_pod}: HTTP {status} {last}"
        );
        let out = sent
            .join()
            .map_err(|_| anyhow!("the turn thread panicked"))??;
        ensure!(
            out.contains("decided-by-code"),
            "the approved tool's result reaches the origin adapter: {out:?}"
        );
        let rows = approvals_of(&conv)?;
        ensure!(
            rows.len() == 1 && rows[0][2] == "approved" && rows[0][3] == "channel",
            "one approval, approved through the channel: {rows:?}"
        );
        let ended = wait_turn_ended(CHANNEL, &conv, &turn.id)?;
        ensure!(
            ended.end_reason == "completed" && ended.owner == turn.owner,
            "{}",
            describe_turns(&[CHANNEL])
        );
        let jobs = tool_jobs_of_turn(GATE_TOOL, &turn.id)?;
        ensure!(jobs.len() == 1, "the approved tool ran once: {jobs:?}");
        ensure!(
            approved_audit(hw)? == format!("1 channel:{CHANNEL}"),
            "one approved/allow audit row via the channel: {:?}",
            approved_audit(hw)
        );
        Ok(())
    })
}

#[test]
fn approval_prompts_of_one_conversation_reach_the_adapter_in_creation_order_across_replicas(
) -> Result<()> {
    const CHANNEL: &str = "ha-cross-order";
    let pods = start()?;
    let _clean = CleanOnExit::new(&[CHANNEL]);
    logged("ha-cross-order", || {
        let ch = seed_gated(CHANNEL)?;
        let _admin = admin_with_user_password()?;
        let api1 = port_forward_to_pod(&pods[1], 9002)?;
        let b1 = base(&api1);
        let tok1 = login_local(&b1, USER, USER_PW)?;
        let (i0, i1, i2) = (
            live_instance(&pods[0])?,
            live_instance(&pods[1])?,
            live_instance(&pods[2])?,
        );
        // Two origin adapters (pods 0 and 2), then the receiver on pod 1, attached last.
        let first = adapter_on(&pods[0], &ch)?;
        let second = adapter_on(&pods[2], &ch)?;
        wait_sessions(CHANNEL, &[&i0, &i2])?;
        let receiver = adapter_on(&pods[1], &ch)?;
        wait_sessions(CHANNEL, &[&i0, &i2, &i1])?;

        let conv = unique("ha-order");
        // Turn 1 (pod 0): a 45 s hold, then the gated call. Turn 2 (pod 2): the gated call, queued behind turn 1.
        let m1 = format!(
            r#"CALL_TOOLS:[{{"name":"{HOLD_TOOL}","input":{{"seconds":45,"echo":"order-hold"}}}},{{"name":"{GATE_TOOL}","input":{{"seconds":1,"echo":"order-1"}}}}]"#
        );
        let s1 = first
            .adapter
            .say_in_background(NATIVE_USER, &conv, &m1, &unique("k1"));
        let t1 = wait_inside(CHANNEL, &conv, HOLD_TOOL)?;
        ensure!(
            t1.owner == i0,
            "turn 1 entering through pod 0 is owned there: {}",
            describe_turns(&[CHANNEL])
        );
        let s2 = second.adapter.say_in_background(
            NATIVE_USER,
            &conv,
            &gate_call("order-2"),
            &unique("k2"),
        );
        let t2 = wait_until(
            "turn 2 queued, admitted by pod 2",
            BUDGET,
            Duration::from_millis(250),
            || {
                Ok(turns_in(CHANNEL, &conv)?
                    .into_iter()
                    .find(|t| t.id != t1.id && t.state == "queued" && t.admitted_by == i2))
            },
            || describe_turns(&[CHANNEL]),
        )?;
        // Both origin sessions go: every frame of both turns can only go to the receiver, on the replica that owns neither turn.
        drop(first);
        drop(second);
        let _ = s1.join();
        let _ = s2.join();
        wait_sessions(CHANNEL, &[&i1])?;
        if !approvals_of(&conv)?.is_empty() || live_tool_jobs(HOLD_TOOL, &t1.id)?.is_empty() {
            bail!(
                "HARNESS_SLOW: turn 1 left its hold before both origin adapters were gone: {}",
                describe_turns(&[CHANNEL])
            );
        }

        // Each approval is decided through pod 1's API (a replica that owns neither turn) as soon as its row is pending. Prompt 2 cannot
        // exist before turn 1 has ended, so this creates no backlog: the rows follow the causal chain.
        let mut decided: Vec<String> = Vec::new();
        while decided.len() < 2 {
            let row = wait_until(
                &format!("approval {} pending", decided.len() + 1),
                Duration::from_secs(180),
                Duration::from_millis(200),
                || {
                    Ok(approvals_of(&conv)?
                        .into_iter()
                        .find(|r| r[2] == "pending" && !decided.contains(&r[0])))
                },
                || format!("{:?}; {}", approvals_of(&conv), describe_turns(&[CHANNEL])),
            )?;
            approve_by_api(&b1, &tok1, &row[0], &row[4])?;
            decided.push(row[0].clone());
        }
        let t2_id = t2.id.clone();
        for id in [&t1.id, &t2_id] {
            let ended = wait_turn_ended(CHANNEL, &conv, id)?;
            ensure!(
                ended.end_reason == "completed" && ended.resume_count == 0,
                "{}",
                describe_turns(&[CHANNEL])
            );
        }
        let rows = approvals_of(&conv)?;
        ensure!(
            rows.len() == 2
                && rows[0][1] == t1.id
                && rows[1][1] == t2_id
                && rows.iter().all(|r| r[2] == "approved"),
            "one approval per turn, turn 1's first: {rows:?}"
        );
        let owners = (
            turn_owner_pod(&t1.id)?.unwrap_or_default(),
            turn_owner_pod(&t2_id)?.unwrap_or_default(),
        );
        ensure!(
            owners.0 != owners.1 && owners.0 != pods[1] && owners.1 != pods[1],
            "the two turns run on two replicas other than the receiver's ({}): {owners:?}",
            pods[1]
        );

        wait_until(
            "both prompts and both Ends at the receiver, the outbox settled",
            BUDGET,
            Duration::from_secs(1),
            || {
                let prompts = text_prompts(&receiver.adapter)?.len();
                let ends = ends_for(&receiver.adapter, &t1.id)?.len()
                    + ends_for(&receiver.adapter, &t2_id)?.len();
                Ok((prompts >= 2 && ends >= 2 && unsettled_outbox(&[CHANNEL])? == 0).then_some(()))
            },
            || {
                format!(
                    "{:?}; {}",
                    receiver.adapter.unsolicited(),
                    describe_turns(&[CHANNEL])
                )
            },
        )?;

        // What the receiver saw, labelled, in arrival order.
        let seen = receiver.adapter.unsolicited()?;
        let label = |e: &Value| -> Option<&'static str> {
            let text = e["text"].as_str().unwrap_or_default();
            if e["turn_id"] == t1.id.as_str() {
                Some("end-1")
            } else if e["turn_id"] == t2_id.as_str() {
                Some("end-2")
            } else if text.starts_with("Approval needed:") && text.contains("order-1") {
                Some("prompt-1")
            } else if text.starts_with("Approval needed:") && text.contains("order-2") {
                Some("prompt-2")
            } else {
                None
            }
        };
        let order: Vec<&str> = seen.iter().filter_map(label).collect();
        for l in ["prompt-1", "end-1", "prompt-2", "end-2"] {
            ensure!(
                order.iter().filter(|x| **x == l).count() == 1,
                "{l} reached the receiver exactly once: {order:?}"
            );
        }
        let at = |l: &str| order.iter().position(|x| *x == l).unwrap_or(usize::MAX);
        ensure!(
            at("prompt-1") < at("end-1")
                && at("end-1") < at("prompt-2")
                && at("prompt-2") < at("end-2"),
            "the causal chain prompt-1, end-1, prompt-2, end-2 arrives in that order: {order:?}"
        );
        // The arrival order is the order of the outbox rows (each prompt is a Start/End pair under its own reply id).
        let arrived: Vec<String> = seen
            .iter()
            .filter(|e| label(e).is_some())
            .filter_map(|e| e["turn_id"].as_str().map(str::to_string))
            .collect();
        let stored: Vec<String> = psql_scalar(&format!(
            "SELECT turn_id FROM channel_outbound WHERE channel_instance_id = '{CHANNEL}' AND kind = 'end' ORDER BY id"
        ))?
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|t| arrived.contains(t))
        .collect();
        ensure!(
            arrived == stored,
            "the receiver saw the frames in outbox row order: arrived {arrived:?}, rows {stored:?}"
        );
        Ok(())
    })
}

#[test]
fn an_approval_stream_resumes_on_another_replica_after_a_kill_with_no_reset() -> Result<()> {
    const CHANNEL: &str = "ha-cross-resume";
    let pods = start()?;
    let _clean = CleanOnExit::new(&[CHANNEL]);
    logged("ha-cross-resume", || {
        let ch = seed_gated(CHANNEL)?;
        let _admin = admin_with_user_password()?;
        // The gate runs on pod 1; the stream is read on pod 0 (killed) and then pod 2.
        let entry = adapter_on(&pods[1], &ch)?;
        let (api0, api2) = (
            port_forward_to_pod(&pods[0], 9002)?,
            port_forward_to_pod(&pods[2], 9002)?,
        );
        let (b0, b2) = (base(&api0), base(&api2));
        let tok0 = login_local(&b0, USER, USER_PW)?;
        let tok2 = login_local(&b2, USER, USER_PW)?;
        let first = IdSse::start(
            reqwest::blocking::Client::new()
                .get(format!("{b0}/v1/approval-events"))
                .bearer_auth(&tok0)
                .timeout(Duration::from_secs(600)),
        );
        first.wait_frame("snapshot", BUDGET, |_| true)?;

        let conv = unique("ha-resume");
        let sent = entry.adapter.say_in_background(
            NATIVE_USER,
            &conv,
            &gate_call("resumed-stream"),
            &unique("k"),
        );
        let created = first.wait_frame("approval.created", BUDGET, |d| d["tool"] == GATE_TOOL)?;
        let id = created.data["id"]
            .as_str()
            .context("approval id")?
            .to_string();
        let sha = created.data["arguments_sha256"]
            .as_str()
            .context("arguments_sha256")?
            .to_string();
        let last_id: u64 = created
            .id
            .as_deref()
            .context("approval.created carries no id")?
            .parse()
            .with_context(|| format!("approval.created id {:?}", created.id))?;
        let turn = the_turn(CHANNEL, &conv)?.context("no turn row")?;
        ensure!(
            turn_owner_pod(&turn.id)?.as_deref() == Some(pods[1].as_str()),
            "the gate runs on {}: {}",
            pods[1],
            describe_turns(&[CHANNEL])
        );

        kill_container(&pod_container_id(&pods[0])?)?;
        wait_until(
            "the stream on the killed replica closed",
            Duration::from_secs(60),
            Duration::from_millis(250),
            || Ok(first.is_closed().then_some(())),
            || format!("{:?}", first.frames()),
        )?;
        ensure!(
            !first.frames().iter().any(|f| f.name == "approval.resolved"),
            "nothing was decided before the kill"
        );

        // Decided while the client has no stream; the client then resumes on another replica with the last id it saw.
        approve_by_api(&b2, &tok2, &id, &sha)?;
        let second = IdSse::start(
            reqwest::blocking::Client::new()
                .get(format!("{b2}/v1/approval-events"))
                .bearer_auth(&tok2)
                .header("Last-Event-ID", last_id.to_string())
                .timeout(Duration::from_secs(600)),
        );
        let resolved =
            second.wait_frame("approval.resolved", BUDGET, |d| d["id"] == id.as_str())?;
        ensure!(
            second.status() == Some(200),
            "resume status {:?}",
            second.status()
        );
        let frames = second.frames();
        let upto: Vec<&IdFrame> = frames
            .iter()
            .take_while(|f| !(f.name == "approval.resolved" && f.data["id"] == id.as_str()))
            .collect();
        ensure!(
            !frames
                .iter()
                .any(|f| f.name == "reset" || f.name == "snapshot"),
            "a resume on another replica replays: no reset, no snapshot: {frames:?}"
        );
        ensure!(
            !frames
                .iter()
                .any(|f| f.name == "approval.created" && f.data["id"] == id.as_str()),
            "the event at the resume id is not repeated: {frames:?}"
        );
        for f in upto.iter().copied().chain(std::iter::once(&resolved)) {
            let n: u64 =
                f.id.as_deref()
                    .with_context(|| format!("{} carries no id", f.name))?
                    .parse()
                    .with_context(|| format!("{} id {:?}", f.name, f.id))?;
            ensure!(
                n > last_id,
                "a replayed id is after the resume id {last_id}: {f:?}"
            );
        }
        ensure!(resolved.data["status"] == "approved", "{:?}", resolved.data);

        let out = sent
            .join()
            .map_err(|_| anyhow!("the turn thread panicked"))??;
        ensure!(
            out.contains("resumed-stream"),
            "the approved tool ran: {out:?}"
        );
        let ended = wait_turn_ended(CHANNEL, &conv, &turn.id)?;
        ensure!(
            ended.end_reason == "completed" && ended.resume_count == 0,
            "the turn on pod 1 is untouched by pod 0's kill: {}",
            describe_turns(&[CHANNEL])
        );
        Ok(())
    })
}

/// `kubeclaw_admin_forwarded_total{result="ok"}` of every pod, in pod order.
fn forwarded_ok(pods: &[String]) -> Result<Vec<f64>> {
    pods.iter()
        .map(|p| {
            Ok(metric_sum(
                &scrape_metrics(p)?,
                "kubeclaw_admin_forwarded_total",
                &[("result", "ok")],
            ))
        })
        .collect()
}

/// Creates the delegate (or resets its password) and grants it `activity` on [`USER`] for an hour.
fn grant_activity(admin: &AdminSession) -> Result<()> {
    let exists = psql_scalar(&format!(
        "SELECT count(*) FROM \"user\" WHERE username = '{DELEGATE}'"
    ))?;
    if exists.trim() == "0" {
        admin_op(
            admin,
            &["user", "create", "--username", DELEGATE, "--password-stdin"],
            Some(&format!("{DELEGATE_PW}\n")),
        )?;
    }
    set_local_password(admin, DELEGATE, DELEGATE_PW)?;
    let grant: Value = serde_json::from_str(&admin_op(
        admin,
        &[
            "access-grant",
            "create",
            "--delegate",
            DELEGATE,
            "--target",
            USER,
            "--scope",
            "activity",
            "--reason",
            "ha e2e",
            "--ttl-hours",
            "1",
        ],
        None,
    )?)
    .context("access-grant create output")?;
    ensure!(grant["active"] == true, "the grant is active: {grant}");
    Ok(())
}

#[test]
fn activity_detail_and_delegated_list_work_from_every_replica() -> Result<()> {
    const CHANNEL: &str = "ha-cross-activity";
    let pods = start()?;
    let _clean = CleanOnExit::new(&[CHANNEL]);
    logged("ha-cross-activity", || {
        let ch = seed_gated(CHANNEL)?;
        let admin = admin_with_user_password()?;
        grant_activity(&admin)?;
        let on0 = adapter_on(&pods[0], &ch)?;
        let on1 = adapter_on(&pods[1], &ch)?;

        // An ended turn owned by pod 1, then a running one owned by pod 0.
        let conv_e = unique("ha-act-ended");
        let reply = on1
            .adapter
            .say(NATIVE_USER, &conv_e, "ha activity ended", &unique("k-e"))?;
        ensure!(reply.contains("echo: ha activity ended"), "{reply:?}");
        let ended = wait_until(
            "the ended turn's row",
            BUDGET,
            Duration::from_millis(500),
            || Ok(the_turn(CHANNEL, &conv_e)?.filter(|t| t.state == "ended")),
            || describe_turns(&[CHANNEL]),
        )?;
        let conv_r = unique("ha-act-running");
        let sent = on0.adapter.say_in_background(
            NATIVE_USER,
            &conv_r,
            &hold(HOLD_TOOL, 240),
            &unique("k-r"),
        );
        let running = wait_inside(CHANNEL, &conv_r, HOLD_TOOL)?;
        let owner_of = |id: &str| -> Result<String> { Ok(turn_owner_pod(id)?.unwrap_or_default()) };
        ensure!(
            owner_of(&ended.id)? == pods[1] && owner_of(&running.id)? == pods[0],
            "ended turn on pod 1, running turn on pod 0: {}",
            describe_turns(&[CHANNEL])
        );

        let pfs = pods
            .iter()
            .map(|p| port_forward_to_pod(p, 9002))
            .collect::<Result<Vec<_>>>()?;
        let bases: Vec<String> = pfs.iter().map(base).collect();
        // Sessions are rows: a login on one replica is valid on all of them.
        let owner_tok = login_local(&bases[2], USER, USER_PW)?;
        let delegate_tok = login_local(&bases[1], DELEGATE, DELEGATE_PW)?;
        let before = forwarded_ok(&pods)?;

        for (pod, b) in pods.iter().zip(&bases) {
            let (status, body) =
                api_get(b, &owner_tok, &format!("/v1/activity/turns/{}", running.id))?;
            ensure!(
                status == 200
                    && body["turn"]["id"] == running.id.as_str()
                    && body["turn"]["status"] == "running",
                "running turn detail through {pod}: HTTP {status} {body}"
            );
            let (status, body) =
                api_get(b, &owner_tok, &format!("/v1/activity/turns/{}", ended.id))?;
            ensure!(
                status == 200
                    && body["turn"]["id"] == ended.id.as_str()
                    && body["turn"]["status"] == "ended"
                    && body["turn"]["outcome"] == "completed",
                "ended turn detail through {pod}: HTTP {status} {body}"
            );
            let (status, body) = api_get(b, &owner_tok, "/v1/activity/turns")?;
            ensure!(
                status == 200
                    && body["items"]
                        .as_array()
                        .is_some_and(|a| a.iter().any(|i| i["id"] == running.id.as_str())),
                "the owner's list through {pod} shows the running turn: HTTP {status} {body}"
            );
            let (status, body) = api_get(
                b,
                &delegate_tok,
                &format!("/v1/delegated/activity/turns?user={USER}"),
            )?;
            let item = body["items"]
                .as_array()
                .and_then(|a| a.iter().find(|i| i["id"] == running.id.as_str()))
                .cloned()
                .unwrap_or(Value::Null);
            ensure!(
                status == 200
                    && item["user"]["username"] == USER
                    && item["level"] == "status",
                "the delegate's list through {pod} shows the running turn at status level: HTTP {status} {body}"
            );
        }

        // Every replica that does not own a turn it was asked for forwarded the read to the owner's pod IP.
        let after = forwarded_ok(&pods)?;
        for (i, pod) in pods.iter().enumerate() {
            let not_owned = [&running.id, &ended.id]
                .iter()
                .filter(|id| owner_of(id).map(|o| &o != pod).unwrap_or(true))
                .count() as f64;
            ensure!(
                after[i] - before[i] >= not_owned,
                "{pod} forwarded {} detail reads, expected at least {not_owned} (before {before:?}, after {after:?})",
                after[i] - before[i]
            );
        }

        let reply = on0.adapter.cancel(NATIVE_USER, &conv_r)?;
        ensure!(reply["cancelled"] == true, "{reply}");
        wait_turn_ended(CHANNEL, &conv_r, &running.id)?;
        let _ = sent.join();
        Ok(())
    })
}
