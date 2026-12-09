// e2e/tests/egress_events.rs
//
// E1 (egress visibility): an outbound attempt the egress broker REFUSES is reported to the coordinator and listed, with the
// turn and the tool that made it, at `GET /admin/egress-events`. A REAL coordinator-dispatched tool Job (`tool-http-get`,
// registered with the `echo-passthrough` credential, so its token admits that one catalog entry) asks the broker for a path
// that normalises (`..`) to ANOTHER entry, `echo-credentialed`: the broker answers 403 and logs `reason=not_admitted`. The
// control is the same tool, admitted: it succeeds and its turn has no event.
//
// Reaches no host fixture, so it runs on the fixture-less profile too. Run with `-- --test-threads=1`.
mod support;

use std::time::Duration;

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

const CHANNEL: &str = "egress-events-http";
const USER: &str = "egress-events-user";
const NATIVE_USER: &str = "e2e-user";
const ADMIN: &str = "egress-events-admin";
const ADMIN_PW: &str = "egress-events-admin-password-1";
const IMAGE: &str = "tool-http-get:e2e";
const TOOL: &str = "egress_events_get";
/// The entry the tool's token does NOT admit.
const OTHER_ENTRY: &str = "echo-credentialed";
/// The fixed note E2 appends to a failed tool result the broker refused (reason not_admitted).
const NOTE: &str =
    "[network: outbound connections were refused (destination not permitted for this tool)]";

struct Restore;

impl Restore {
    fn sweep() {
        for sql in [
            format!("DELETE FROM tool_manifest WHERE name = '{TOOL}'"),
            format!("DELETE FROM conversation WHERE channel_instance_id = '{CHANNEL}'"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("egress_events cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Drop for Restore {
    fn drop(&mut self) {
        Restore::sweep();
    }
}

struct TempFile(std::path::PathBuf);
impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The turn the conversation `conv` ran (one turn per conversation here).
fn turn_of(conv: &str) -> Result<String> {
    let id = psql_scalar(&format!(
        "SELECT id FROM turn WHERE channel_instance_id = '{CHANNEL}' AND conversation_ref = '{conv}' ORDER BY created_at DESC LIMIT 1"
    ))?;
    let id = id.trim().to_string();
    ensure!(!id.is_empty(), "no turn row for conversation {conv}");
    Ok(id)
}

fn events_of(admin: &AdminSession, turn: &str) -> Result<Vec<Value>> {
    let body: Value = reqwest::blocking::Client::new()
        .get(format!("{}/admin/egress-events?turn={turn}", admin.addr))
        .bearer_auth(&admin.token)
        .timeout(Duration::from_secs(20))
        .send()
        .context("GET /admin/egress-events")?
        .error_for_status()?
        .json()?;
    Ok(body["items"].as_array().cloned().unwrap_or_default())
}

/// The turn view `GET /v1/activity/turns/{turn}` (the admin may read any turn); its `tool.finished` events.
fn finished_events(admin: &AdminSession, turn: &str) -> Result<Vec<Value>> {
    let resp = reqwest::blocking::Client::new()
        .get(format!("{}/v1/activity/turns/{turn}", admin.addr))
        .bearer_auth(&admin.token)
        .timeout(Duration::from_secs(30))
        .send()
        .context("GET /v1/activity/turns/{turn}")?;
    ensure!(
        resp.status().is_success(),
        "turn view: HTTP {}",
        resp.status()
    );
    let body: Value = resp.json()?;
    Ok(body["events"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|e| e["kind"] == "tool.finished")
                .cloned()
                .collect()
        })
        .unwrap_or_default())
}

/// The text of every `tool_result` block persisted for the conversation `conv`.
fn persisted_tool_results(conv: &str) -> Result<Vec<String>> {
    let out = psql_scalar(&format!(
        "SELECT coalesce(string_agg(m.content::text, E'\\n' ORDER BY m.id), '') FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.channel_instance_id = '{CHANNEL}' AND c.conversation_ref = '{conv}' AND m.role = 'tool'"
    ))?;
    let mut texts = Vec::new();
    for line in out.lines().filter(|l| !l.trim().is_empty()) {
        let blocks: Value =
            serde_json::from_str(line).context("tool message content is not JSON")?;
        for b in blocks.as_array().cloned().unwrap_or_default() {
            if b["type"] != "tool_result" {
                continue;
            }
            let t = match &b["content"] {
                Value::String(t) => t.clone(),
                Value::Array(parts) => parts
                    .iter()
                    .filter_map(|p| p["text"].as_str())
                    .collect::<Vec<_>>()
                    .join(""),
                other => other.to_string(),
            };
            texts.push(t);
        }
    }
    Ok(texts)
}

#[test]
fn a_broker_refusal_is_listed_with_its_turn_and_tool() -> Result<()> {
    ensure_control_plane()?;
    let _ring = shared_ring();
    let _restore = Restore;
    Restore::sweep();
    let credential =
        seed_e2e_fixture(CHANNEL, USER, &[TOOL], &[(TOOL, IMAGE, "echo-passthrough")])?;
    psql_scalar(&format!(
        "UPDATE tool_manifest SET image = '{IMAGE}' WHERE name = '{TOOL}'"
    ))?;
    let credential_file = write_temp_credential("egress-events", &credential);
    let _credential_guard = TempFile(credential_file.clone());
    let binary = channel_http_binary()?;
    let pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &binary,
        &format!("http://127.0.0.1:{}", pf.local_port),
        CHANNEL,
        &credential_file,
    )?;
    let admin = admin_session(ADMIN, ADMIN_PW)?;

    let call = |args: Value| -> Result<(String, String, String)> {
        let conv = unique("ee-conv");
        let reply = adapter.say(
            NATIVE_USER,
            &conv,
            &format!("CALL_TOOL:{TOOL}:{args}"),
            &unique("ee-key"),
        )?;
        Ok((turn_of(&conv)?, reply, conv))
    };

    // Positive control: an admitted request succeeds.
    let (control_turn, control_reply, control_conv) = call(json!({ "path": "/get" }))?;
    ensure!(
        control_reply.contains("\"headers\"") && !control_reply.contains("request failed"),
        "the admitted control did not succeed: {control_reply}"
    );

    // The refusal: `..` collapses the URL to `/echo-credentialed/get`, an entry the token does not admit.
    let (turn, reply, refused_conv) = call(json!({ "path": format!("/../{OTHER_ENTRY}/get") }))?;
    eprintln!("refused call reply: {reply}");
    ensure!(
        !reply.contains("\"headers\""),
        "the broker answered an entry the token does not admit: {reply}"
    );

    let row = wait_until(
        "the not_admitted event for the turn",
        Duration::from_secs(30),
        Duration::from_millis(500),
        || Ok(events_of(&admin, &turn)?.into_iter().next()),
        || format!("{:?}", events_of(&admin, &turn)),
    )?;
    eprintln!("egress event row: {row}");
    let rows = events_of(&admin, &turn)?;
    ensure!(
        rows.len() == 1,
        "expected exactly one row for the turn, got {rows:?}"
    );
    ensure!(row["tool"] == TOOL, "tool: {row}");
    ensure!(row["reason"] == "not_admitted", "reason: {row}");
    ensure!(row["entry"] == OTHER_ENTRY, "entry: {row}");
    ensure!(row["turn_id"] == turn.as_str(), "turn_id: {row}");
    ensure!(row["count"].as_i64() == Some(1), "count: {row}");
    let dest = row["dest"].as_str().unwrap_or_default();
    let (host, port) = dest
        .rsplit_once(':')
        .with_context(|| format!("dest is not host:port: {dest}"))?;
    ensure!(
        !host.is_empty() && !host.contains('/') && port.parse::<u16>().is_ok(),
        "dest: {dest}"
    );
    let job_id = row["job_id"]
        .as_str()
        .context("job_id missing")?
        .to_string();
    ensure!(
        row["scope"] == format!("job:{job_id}").as_str(),
        "scope: {row}"
    );
    ensure!(
        row["call_id"].as_str().is_some_and(|c| !c.is_empty()),
        "call_id: {row}"
    );

    // The broker's own stderr line for the same attempt.
    wait_for_a_new_matching_log_line(
        "broker",
        0,
        |l| {
            l.contains("kubeclaw-broker: audit")
                && l.contains("reason=not_admitted")
                && l.contains(&format!("workload={job_id} "))
                && l.contains(&format!("entry={OTHER_ENTRY} "))
        },
        Duration::from_secs(20),
    )?;
    let line = strip_ansi_codes(&deployment_logs("broker")?)
        .lines()
        .rev()
        .find(|l| l.contains("reason=not_admitted") && l.contains(&format!("workload={job_id} ")))
        .unwrap_or_default()
        .to_string();
    eprintln!("broker audit line: {line}");

    // The control's turn has no event (the reporter is proven live by the refusal above).
    let control_rows = events_of(&admin, &control_turn)?;
    ensure!(
        control_rows.is_empty(),
        "an admitted request produced egress events: {control_rows:?}"
    );

    // E2: the same refusal tags the failed call in the activity view and in the persisted transcript.
    let finished = wait_until(
        "the refused call's tool.finished",
        Duration::from_secs(30),
        Duration::from_millis(500),
        || Ok(finished_events(&admin, &turn)?.into_iter().next()),
        || format!("{:?}", finished_events(&admin, &turn)),
    )?;
    eprintln!("refused tool.finished: {finished}");
    ensure!(
        finished["ok"] == false,
        "the refused call is not failed: {finished}"
    );
    let denied = &finished["egress_denied"];
    ensure!(
        denied["count"].as_i64().is_some_and(|c| c >= 1),
        "egress_denied.count: {finished}"
    );
    let items = denied["items"].as_array().context("egress_denied.items")?;
    ensure!(
        items
            .iter()
            .any(|i| i["reason"] == "not_admitted" && i["source"] == "broker"),
        "no not_admitted broker item: {denied}"
    );
    // The admin reads at status level here (the instance keeps no activity detail): the destination is a detail field.
    ensure!(
        items.iter().all(|i| i.get("dest").is_none()),
        "egress_denied carries a dest at status level: {denied}"
    );
    ensure!(
        !denied.to_string().contains("principal"),
        "egress_denied leaks a principal: {denied}"
    );

    let results = persisted_tool_results(&refused_conv)?;
    eprintln!("persisted refused tool results: {results:?}");
    ensure!(
        results.iter().any(|t| t.trim_end().ends_with(NOTE)),
        "no persisted tool result ends with the note: {results:?}"
    );

    // The control is not tagged, in the view or in the transcript.
    let control_finished = finished_events(&admin, &control_turn)?;
    ensure!(
        !control_finished.is_empty(),
        "the control has no tool.finished"
    );
    for f in &control_finished {
        ensure!(f.get("egress_denied").is_none(), "control tagged: {f}");
    }
    for t in persisted_tool_results(&control_conv)? {
        ensure!(
            !t.contains("[network:"),
            "control result carries a note: {t}"
        );
    }
    Ok(())
}
