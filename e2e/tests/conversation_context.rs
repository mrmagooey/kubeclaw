// e2e/tests/conversation_context.rs
//
// Conversation context end to end (docs/specs/2026-10-30-v2-conversation-context.md): the device vehicle sends a message with a native
// id and then retracts it; the `conversation_kind` claim reaches capability-echo as "direct" in a DM and "group" from an adapter that
// leaves the kind UNSPECIFIED; a retraction names (instance, ref, id), so another instance's identical ref and id are untouched; a
// malformed retraction is ignored and audited. Vehicles only: reference/channel-device (POST /inbound with native_message_id, POST
// /retract), reference/channel-http, capability-echo (`echo__whoami` reflects the claims) and fake-llm (echoes the user text).
// Not covered here, by design (integration level, crates/coordinator/tests/message_retraction.rs): the placeholder in the model's
// prompt (the e2e fake-llm exposes no prompt), `History` (the device vehicle has no History route), attachments (the device vehicle
// sends none) and the lock-order claims. The assistant's echo of the retracted text stays stored: best effort, spec 17.
// Requires a cluster from `cd e2e && ./cluster-up.sh` with channel-device and capability-echo applied; run with `--test-threads=1`.
mod support;

use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use serde_json::json;
use support::device::*;
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const HTTP_CHANNEL: &str = "cc-http";
const HTTP_USER: &str = "cc-user";
const NATIVE_USER: &str = "e2e-user";
const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";

fn q(s: &str) -> String {
    s.replace('\'', "''")
}

/// One value out of Postgres, trimmed.
fn scalar(sql: &str) -> Result<String> {
    Ok(psql_scalar(sql)?.trim().to_string())
}

fn stored_user_row(instance: &str, conv: &str, nid: &str) -> Result<String> {
    scalar(&format!(
        "SELECT m.content::text || '|' || (m.retracted_at IS NOT NULL)::text FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.channel_instance_id = '{}' AND c.conversation_ref = '{}' AND m.role = 'user' AND m.native_message_id = '{}'",
        q(instance), q(conv), q(nid)
    ))
}

fn audit_count(reason: &str) -> Result<i64> {
    Ok(scalar(&format!("SELECT count(*) FROM authz_audit WHERE reason = '{}'", q(reason)))?.parse()?)
}

/// echo's registration as it is now, to put back (the same snapshot `small_interface_items.rs` takes).
fn echo_restore_sql() -> Result<String> {
    let row = psql_scalar("SELECT hooks::text || '|' || coalesce(identity_claims::text, '') || '|' || uses::text || '|' || hook_config::text FROM capability_manifest WHERE name = 'echo'")?;
    let row = row.trim().to_string();
    if row.is_empty() {
        return Ok("DELETE FROM capability_manifest WHERE name = 'echo'".to_string());
    }
    let parts: Vec<&str> = row.splitn(4, '|').collect();
    ensure!(parts.len() == 4, "unexpected snapshot {row}");
    let claims = if parts[1].is_empty() { "NULL".to_string() } else { format!("'{}'::jsonb", q(parts[1])) };
    Ok(format!(
        "UPDATE capability_manifest SET hooks = '{}', identity_claims = {claims}, uses = '{}'::jsonb, hook_config = '{}'::jsonb WHERE name = 'echo'",
        q(parts[0]), q(parts[2]), q(parts[3])
    ))
}

static HTTP: OnceLock<std::result::Result<(String, String), String>> = OnceLock::new();

/// Seeds the unverified `cc-http` instance (and links `e2e-user` to `cc-user` on it) ONCE per binary. Returns its credential and the SQL
/// that puts echo's registration back as it was BEFORE the seed (the seed re-registers echo).
fn http_instance() -> Result<&'static (String, String)> {
    HTTP.get_or_init(|| {
        (|| -> Result<(String, String)> {
            let restore = echo_restore_sql()?;
            let credential =
                seed_e2e_fixture_with_capability_and(HTTP_CHANNEL, HTTP_USER, &["capability:echo"], &[("echo", ECHO_ENDPOINT, &[])], &[])?;
            Ok((credential, restore))
        })()
        .map_err(|e| format!("{e:#}"))
    })
    .as_ref()
    .map_err(|e| anyhow::anyhow!("{e}"))
}

/// Undoes what the file changed on the shared cluster, pass or fail.
struct Restore {
    echo_sql: Option<String>,
}
impl Drop for Restore {
    fn drop(&mut self) {
        for sql in [
            format!("DELETE FROM conversation WHERE channel_instance_id = '{HTTP_CHANNEL}'"),
            format!("DELETE FROM conversation WHERE channel_instance_id = '{DEVICE_INSTANCE}' AND conversation_ref LIKE 'conv-cc-%'"),
            "DELETE FROM pending_retraction WHERE native_message_id LIKE 'nm-cc-%'".to_string(),
        ]
        .into_iter()
        .chain(self.echo_sql.clone())
        {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("conversation_context cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

#[test]
fn device_adapter_message_then_retraction_tombstones_the_stored_row_and_the_next_turn_still_runs() -> Result<()> {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let env = device_env();
    let _restore = Restore { echo_sql: None };
    let conv = unique("conv-cc");
    let (secret, nid, mid) = (unique("zebra-secret"), unique("nm-cc"), unique("m"));
    let audited_before = audit_count("message_retracted")?;

    let after = env.vehicle.last_seq()?;
    let (status, body) = env.vehicle.post_inbound(&json!({
        "native_identity": NATIVE_USER, "conversation_ref": conv, "text": secret, "kind": "direct",
        "message_id": mid, "native_message_id": nid,
    }))?;
    ensure!(status == 202, "the vehicle refused the inbound ({status}): {body}");
    let reply = env.vehicle.wait_reply(&conv, after, Duration::from_secs(90))?;
    ensure!(reply.error_code.is_none(), "the first turn failed: {reply:?}");
    let before = stored_user_row(DEVICE_INSTANCE, &conv, &nid)?;
    ensure!(before.contains(&secret) && before.ends_with("|false"), "control: the user row is stored with its id and the text: {before}");

    ensure!(env.vehicle.post_retract(&conv, &nid)? == 202, "the vehicle refused /retract");
    let after_row = wait_until(
        "the user row is tombstoned",
        Duration::from_secs(30),
        Duration::from_millis(500),
        || {
            let r = stored_user_row(DEVICE_INSTANCE, &conv, &nid)?;
            Ok(r.ends_with("|true").then_some(r))
        },
        || format!("{:?}", stored_user_row(DEVICE_INSTANCE, &conv, &nid)),
    )?;
    assert_eq!(after_row, "\"\"|true", "emptied in place, the row stays");
    assert_eq!(audit_count("message_retracted")?, audited_before + 1, "one audit row, never with the content");
    let leaked_in_audit = scalar(&format!("SELECT count(*) FROM authz_audit WHERE resource LIKE '%{}%' OR reason LIKE '%{}%'", q(&secret), q(&secret)))?;
    assert_eq!(leaked_in_audit, "0");

    // the session and the conversation still work, and the next turn runs
    let next = env.say(NATIVE_USER, &conv, "still there?")?;
    assert!(next.error_code.is_none(), "the next turn after a retraction must run: {next:?}");
    Ok(())
}

#[test]
fn a_capability_declaring_conversation_kind_receives_direct_in_a_dm_and_group_in_a_group() -> Result<()> {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let env = device_env();
    // an unverified instance whose adapter leaves conversation_kind UNSPECIFIED (channel-http): the group half
    let (credential, echo_sql) = http_instance()?;
    let _restore = Restore { echo_sql: Some(echo_sql.clone()) };
    // echo declares ONLY the kind for this test (set here, every time: another test's restore may have put the original back)
    psql_scalar(r#"UPDATE capability_manifest SET identity_claims = '{"conversation_kind": true}'::jsonb WHERE name = 'echo'"#)?;
    set_ceiling_role(env, "attested-ceiling", &["capability:echo"], &[])?;
    set_ceiling_role(env, "unverified-ceiling", &["capability:echo"], &[])?;
    let credential_file = write_temp_credential(HTTP_CHANNEL, credential);
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start_with_env(
        &binary,
        &format!("http://127.0.0.1:{}", coord_pf.local_port),
        HTTP_CHANNEL,
        &credential_file,
        &[],
    )?;

    // DM on the device instance: DIRECT, nothing else disclosed about the user on an attested channel
    let dm = env.say(NATIVE_USER, &unique("conv-cc"), "CALL_TOOL:echo__whoami:{}")?;
    assert_eq!(
        first_json_object(&dm.text)?,
        json!({"channel_verified": false, "channel_trust": "attested", "conversation_kind": "direct"}),
        "the DM reads direct: {}",
        dm.text
    );
    // the same capability from an adapter that never sets the kind: group
    let text = adapter.say(NATIVE_USER, &unique("conv-cc"), "CALL_TOOL:echo__whoami:{}", &unique("k"))?;
    assert_eq!(
        first_json_object(&text)?,
        json!({"channel_verified": false, "channel_trust": "unverified", "conversation_kind": "group"}),
        "an UNSPECIFIED kind reads group: {text}"
    );
    Ok(())
}

/// Scope: a retraction names (instance, ref, id). The same ref and id under ANOTHER instance's conversation is untouched, and the
/// frame is parked as pending for the sending instance only.
#[test]
fn a_retraction_for_another_instances_conversation_changes_nothing() -> Result<()> {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let env = device_env();
    // a bystander conversation under another instance: cc-http (seeded once; the seed re-registers echo, which the restore puts back)
    let (_credential, echo_sql) = http_instance()?;
    let _restore = Restore { echo_sql: Some(echo_sql.clone()) };
    let (conv, nid) = (unique("conv-cc"), unique("nm-cc"));
    let conv_id = scalar(&format!(
        "INSERT INTO conversation (channel_instance_id, conversation_ref) VALUES ('{HTTP_CHANNEL}', '{}') RETURNING id",
        q(&conv)
    ))?;
    let conv_id = conv_id.lines().next().context("conversation id")?.trim().to_string();
    psql_scalar(&format!(
        "INSERT INTO message (conversation_id, role, content, native_message_id) VALUES ('{conv_id}', 'user', '\"bystander\"'::jsonb, '{}')",
        q(&nid)
    ))?;
    ensure!(env.vehicle.post_retract(&conv, &nid)? == 202);
    wait_until(
        "the retraction is parked for the device instance",
        Duration::from_secs(30),
        Duration::from_millis(500),
        || Ok((scalar(&format!("SELECT count(*) FROM pending_retraction WHERE channel_instance_id = '{DEVICE_INSTANCE}' AND native_message_id = '{}'", q(&nid)))? == "1").then_some(())),
        || "no pending row".to_string(),
    )?;
    assert_eq!(stored_user_row(HTTP_CHANNEL, &conv, &nid)?, "\"bystander\"|false", "the other instance's message is untouched");
    assert_eq!(
        scalar(&format!("SELECT count(*) FROM pending_retraction WHERE channel_instance_id = '{HTTP_CHANNEL}'"))?,
        "0",
        "nothing is parked for the other instance"
    );
    Ok(())
}

#[test]
fn a_malformed_retraction_is_ignored_and_audited_without_the_id() -> Result<()> {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let env = device_env();
    let _restore = Restore { echo_sql: None };
    let before = audit_count("retraction_ignored")?;
    let long = "n".repeat(257);
    ensure!(env.vehicle.post_retract("conv-cc-bad", "")? == 202);
    ensure!(env.vehicle.post_retract("conv-cc-bad", &long)? == 202);
    ensure!(env.vehicle.post_retract("", "nm-cc-bad")? == 202);
    wait_until(
        "three ignored retractions are audited",
        Duration::from_secs(30),
        Duration::from_millis(500),
        || Ok((audit_count("retraction_ignored")? == before + 3).then_some(())),
        || format!("{:?}", audit_count("retraction_ignored")),
    )?;
    assert_eq!(scalar("SELECT count(*) FROM pending_retraction WHERE native_message_id = 'nm-cc-bad'")?, "0", "an ignored retraction parks nothing");
    assert_eq!(scalar(&format!("SELECT count(*) FROM authz_audit WHERE resource LIKE '%{long}%'"))?, "0", "the audit row never carries the id");
    // control: the device session still serves a normal DM
    let ok = env.say(NATIVE_USER, &unique("conv-cc"), "hello")?;
    assert!(ok.error_code.is_none(), "{ok:?}");
    Ok(())
}
