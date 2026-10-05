// e2e/tests/rich_results.rs
//
// G3 + G8 (docs/specs/2026-10-05-v2-rich-results.md §11.3): a capability's rich
// results through the real coordinator, the real `channel-http` adapter and the
// mock LLM; then the routing fallback with two adapter processes on one instance.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` with
// e2e/manifests/capability-echo.yaml applied (images rebuilt for this branch)
// and `--test-threads=1`.
mod support;

use std::time::Duration;

use anyhow::{Context, Result};
use base64::Engine;
use sha2::{Digest, Sha256};
use support::*;

const USER: &str = "rich-user";
const USER_NO_ATT: &str = "rich-user-noatt";
const USER_G8: &str = "rich-g8-user";
/// The channel-native identity the fixture links to `USER` (fixed by `seed-e2e-fixture`).
const NATIVE_USER: &str = "e2e-user";
const CHANNEL: &str = "rich-http";
const CHANNEL_NO_ATT: &str = "rich-http-noatt";
/// The G8 test has its own instance and principal so the two tests are independent.
const CHANNEL_G8: &str = "rich-g8-http";
const CAPABILITY_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";

/// Keep equal to `E2E_PNG_B64` in reference/capability-echo/src/main.rs; the
/// assertions below use THIS copy's own decode, so drift fails loudly.
const PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
const PNG_SHA256: &str = "497790947d4666760ce38f3c00e852c71fdb66cae849bae8e9ede352719e1581";

fn png_bytes() -> Vec<u8> {
    base64::engine::general_purpose::STANDARD
        .decode(PNG_B64)
        .unwrap()
}

/// The `text` of a done event; a missing or non-string `text` fails with the raw event.
fn text_of(done: &serde_json::Value) -> &str {
    done["text"]
        .as_str()
        .unwrap_or_else(|| panic!("done event carried no text: {done}"))
}

fn call(kind: &str) -> String {
    format!("CALL_TOOL:echo__rich:{{\"kind\":\"{kind}\"}}")
}

/// Removes the named instances' conversations (cascading messages and links)
/// and blobs, pass or fail.
struct Cleanup(&'static [&'static str]);

impl Cleanup {
    fn sweep(channels: &[&str]) {
        let list = channels
            .iter()
            .map(|c| format!("'{c}'"))
            .collect::<Vec<_>>()
            .join(",");
        for sql in [
            format!("DELETE FROM conversation WHERE channel_instance_id IN ({list})"),
            format!("DELETE FROM blob WHERE channel_instance_id IN ({list})"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("rich_results cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        Self::sweep(self.0);
    }
}

fn blob_rows(channel: &str, sha: &str) -> Result<String> {
    psql_scalar(&format!(
        "SELECT count(*) FROM blob WHERE channel_instance_id = '{channel}' AND sha256 = '{sha}'"
    ))
}

#[test]
fn rich_results_reach_the_user_and_the_model() -> Result<()> {
    let _ring = shared_ring();
    wait_for_ready("capability-echo")?;
    let channels: &'static [&'static str] = &[CHANNEL, CHANNEL_NO_ATT];
    Cleanup::sweep(channels); // pre-clean: a crashed earlier run must not leak into this one
    let _cleanup = Cleanup(channels);

    let credential = seed_e2e_fixture_with_capability(
        CHANNEL,
        USER,
        &["capability:echo"],
        &[("echo", CAPABILITY_ENDPOINT, &[])],
    )?;
    let credential_file = write_temp_credential("rich", &credential);
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coord_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter = ChannelHttpProcess::start(&binary, &coord_addr, CHANNEL, &credential_file)?;

    // 1. user_png: delivered, stored, linked, fetchable; the model got only the placeholder.
    let done = adapter.say_done(NATIVE_USER, "conv-rich-1", &call("user_png"), "rich-1")?;
    let atts = done["attachments"]
        .as_array()
        .with_context(|| format!("no attachments in {done}"))?;
    assert_eq!(atts.len(), 1, "{done}");
    assert_eq!(atts[0]["mime"], "image/png", "{done}");
    assert_eq!(
        atts[0]["sha256"], PNG_SHA256,
        "the attachment is exactly the fixture: {done}"
    );
    assert_eq!(atts[0]["size"], 70, "{done}");
    assert!(
        text_of(&done).contains("[user-facing attachment: image/png, 70 bytes]"),
        "the model saw the user-only placeholder: {done}"
    );
    assert_eq!(blob_rows(CHANNEL, PNG_SHA256)?, "1");
    assert_eq!(
        psql_scalar(&format!(
            "SELECT m.role FROM message_attachment ma JOIN message m ON m.id = ma.message_id \
             WHERE ma.channel_instance_id = '{CHANNEL}' AND ma.sha256 = '{PNG_SHA256}'"
        ))?,
        "assistant"
    );
    let blob_pf = PortForward::start("coordinator", 9001)?;
    let base = format!("http://127.0.0.1:{}", blob_pf.local_port);
    let fetched = reqwest::blocking::Client::new()
        .get(format!("{base}/v1/blobs/{PNG_SHA256}"))
        .header("x-kubeclaw-instance", CHANNEL)
        .header("authorization", format!("Bearer {}", credential.trim()))
        .send()?;
    let status = fetched.status();
    assert_eq!(status, 200, "blob fetch failed: {}", fetched.text()?);
    assert_eq!(fetched.headers()["x-content-type-options"], "nosniff");
    let got = fetched.bytes()?;
    assert_eq!(format!("{:x}", Sha256::digest(&got)), PNG_SHA256);
    assert_eq!(got.as_ref(), png_bytes().as_slice());

    // 2. model_png: the model received an image part (fake-llm names it); nothing delivered.
    let done = adapter.say_done(NATIVE_USER, "conv-rich-2", &call("model_png"), "rich-2")?;
    assert!(
        text_of(&done).starts_with("tool result image image/png 70 text: see image"),
        "the model must have received an image part: {done}"
    );
    assert!(
        done.get("attachments").is_none(),
        "a model-only image is not delivered: {done}"
    );

    // 3. bad_mime: rejected with the fixed note; no attachment; no message_attachment link.
    // (A blob-count check would be vacuous: the same PNG bytes dedupe onto step 1's row.)
    let links_of = |conversation: &str| -> Result<String> {
        psql_scalar(&format!(
            "SELECT count(*) FROM message_attachment ma \
             JOIN message m ON m.id = ma.message_id \
             JOIN conversation c ON c.id = m.conversation_id \
             WHERE c.channel_instance_id = '{CHANNEL}' AND c.conversation_ref = '{conversation}'"
        ))
    };
    let done = adapter.say_done(NATIVE_USER, "conv-rich-3", &call("bad_mime"), "rich-3")?;
    assert!(
        text_of(&done).contains("[attachment withheld: type or size not allowed]"),
        "{done}"
    );
    assert!(done.get("attachments").is_none(), "{done}");
    assert_eq!(
        links_of("conv-rich-1")?,
        "1",
        "positive control: the accepted PNG is linked to conv-rich-1"
    );
    assert_eq!(
        links_of("conv-rich-3")?,
        "0",
        "a rejected block is linked to no message"
    );

    // 4. links: delivered from a successful call, never from a failed one.
    let done = adapter.say_done(NATIVE_USER, "conv-rich-4", &call("link"), "rich-4")?;
    assert_eq!(
        done["consulted_links"][0]["uri"], "https://example.com/source",
        "{done}"
    );
    assert_eq!(done["consulted_links"][0]["title"], "Example source");
    let done = adapter.say_done(NATIVE_USER, "conv-rich-5", &call("failed_link"), "rich-5")?;
    assert!(
        done.get("consulted_links").is_none(),
        "a failed call's link must not be delivered: {done}"
    );

    // 5. A channel that does not declare attachments gets the note instead.
    let credential2 = seed_e2e_fixture_with_capability(
        CHANNEL_NO_ATT,
        USER_NO_ATT,
        &["capability:echo"],
        &[("echo", CAPABILITY_ENDPOINT, &[])],
    )?;
    let credential_file2 = write_temp_credential("rich-noatt", &credential2);
    let adapter2 = ChannelHttpProcess::start_with_env(
        &binary,
        &coord_addr,
        CHANNEL_NO_ATT,
        &credential_file2,
        &[("KUBECLAW_CHANNEL_DECLARE_ATTACHMENTS", "false")],
    )?;
    let done = adapter2.say_done(NATIVE_USER, "conv-rich-6", &call("user_png"), "rich-6")?;
    assert!(done.get("attachments").is_none(), "{done}");
    assert!(
        text_of(&done)
            .contains("[1 attachment(s) not shown: this channel does not support attachments]"),
        "{done}"
    );
    Ok(())
}

#[test]
fn a_dead_newest_session_falls_back_to_the_older_one() -> Result<()> {
    let _ring = shared_ring();
    let channels: &'static [&'static str] = &[CHANNEL_G8];
    Cleanup::sweep(channels);
    let _cleanup = Cleanup(channels);

    let credential = seed_e2e_fixture(CHANNEL_G8, USER_G8, &[], &[])?;
    let credential_file = write_temp_credential("rich-g8", &credential);
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coord_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter = ChannelHttpProcess::start(&binary, &coord_addr, CHANNEL_G8, &credential_file)?;

    // G8: two adapter processes on one instance; the newest dies; the older is promoted.
    let adapter_b = ChannelHttpProcess::start(&binary, &coord_addr, CHANNEL_G8, &credential_file)?;
    // Control: with B attached (the newest) a turn through B completes.
    let via_b = adapter_b.say(NATIVE_USER, "conv-g8-1", "hello via b", "g8-1")?;
    assert!(via_b.contains("hello via b"), "{via_b}");
    let promoted = |l: &str| {
        l.contains("promoted live channel session") && l.contains("instance_id=\"rich-g8-http\"")
    };
    let before = count_matching_log_lines("coordinator", promoted)?;
    drop(adapter_b); // kills the process: the coordinator sees its stream end
    wait_for_a_new_matching_log_line("coordinator", before, promoted, Duration::from_secs(45))?;
    // Pre-G8 this reply would buffer forever (the older session was never routed to).
    let via_a = adapter.say(NATIVE_USER, "conv-g8-2", "hello via a", "g8-2")?;
    assert!(
        via_a.contains("hello via a"),
        "the promoted session must receive the reply: {via_a}"
    );
    Ok(())
}
