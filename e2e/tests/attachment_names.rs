// e2e/tests/attachment_names.rs
//
// S5 (#64, #67): an uploaded attachment's filename is sanitised by the coordinator and shown by History; a consumed
// `/secret` message leaves no stored copy in the adapter (channel-http is a test vehicle, see `GET /sent`).
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` and `--test-threads=1`.
mod support;

use anyhow::{Context, Result};
use std::time::Duration;
use support::*;

const USER: &str = "attnames-user";
const NATIVE_USER: &str = "e2e-user";

struct Env {
    adapter: ChannelHttpProcess,
    _coord_pf: PortForward,
}

fn make_env(instance: &str) -> Result<Env> {
    let credential = seed_e2e_fixture(
        instance,
        USER,
        &["http_get"],
        &[("http_get", "tool-http-get:e2e", "echo-passthrough")],
    )?;
    let credential_file = write_temp_credential(instance, &credential);
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start_with_env(
        &binary,
        &format!("http://127.0.0.1:{}", coord_pf.local_port),
        instance,
        &credential_file,
        &[],
    )?;
    Ok(Env {
        adapter,
        _coord_pf: coord_pf,
    })
}


const ONE_PIXEL_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
    0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
    0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E,
    0x44, 0xAE, 0x42, 0x60, 0x82,
];

fn unique_png(tag: &str) -> Vec<u8> {
    let mut png = ONE_PIXEL_PNG.to_vec();
    png.extend_from_slice(
        format!("kubeclaw-names-e2e-{tag}-{}-{}", std::process::id(), unique("n")).as_bytes(),
    );
    png
}

fn post_json(env: &Env, body: serde_json::Value) -> Result<String> {
    let resp = reqwest::blocking::Client::new()
        .post(format!("http://{}/message", env.adapter.http_addr))
        .json(&body)
        .timeout(Duration::from_secs(60))
        .send()
        .context("POST /message")?;
    assert!(resp.status().is_success(), "channel-http returned {}", resp.status());
    Ok(resp.text()?)
}

fn sent_status(env: &Env, conv: &str, key: &str) -> Result<reqwest::StatusCode> {
    Ok(reqwest::blocking::Client::new()
        .get(format!("http://{}/sent", env.adapter.http_addr))
        .query(&[("conversation", conv), ("key", key)])
        .timeout(Duration::from_secs(30))
        .send()?
        .status())
}

#[test]
fn an_uploaded_name_is_sanitised_and_shown_by_history() -> Result<()> {
    support::ensure_control_plane()?;
    let env = make_env("attname-http")?;
    let conv = unique("conv-names");
    use base64::Engine;
    let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
    post_json(
        &env,
        serde_json::json!({
            "user": NATIVE_USER, "conversation": conv, "text": "see these", "idempotency_key": unique("k-names"),
            "attachments": [
                {"mime": "image/png", "data_base64": b64(&unique_png("a")), "name": "../../etc/passwd"},
                {"mime": "image/png", "data_base64": b64(&unique_png("b")), "name": "C:\\x\\y.txt"},
                {"mime": "image/png", "data_base64": b64(&unique_png("c")), "name": "\u{202e}\u{200b}"},
            ]
        }),
    )?;
    let hist: serde_json::Value = reqwest::blocking::Client::new()
        .get(format!("http://{}/history", env.adapter.http_addr))
        .query(&[("conversation", conv.as_str())])
        .timeout(Duration::from_secs(30))
        .send()?
        .json()?;
    let names: Vec<String> = hist["messages"]
        .as_array()
        .context("messages")?
        .iter()
        .find(|m| m["role"] == "user")
        .context("a user message")?["attachments"]
        .as_array()
        .context("user message attachments")?
        .iter()
        .map(|a| a["name"].as_str().unwrap_or("<absent>").to_string())
        .collect();
    assert_eq!(
        names,
        vec!["passwd", "y.txt", ""],
        "sanitised; a name that cleans to nothing is absent (empty on the wire)"
    );
    Ok(())
}

#[test]
fn a_consumed_secret_leaves_no_stored_copy_and_an_ordinary_message_keeps_its_own() -> Result<()> {
    support::ensure_control_plane()?;
    let env = make_env("attsecret-http")?;
    let conv = unique("conv-secret");
    // Flagged whether /secret chat is configured or not (D36 widened): the stored copy holds the attempted secret either way.
    let (k_secret, k_plain) = (unique("k-secret"), unique("k-plain"));
    post_json(&env, serde_json::json!({"user": NATIVE_USER, "conversation": conv, "text": "/secret", "idempotency_key": k_secret}))?;
    post_json(&env, serde_json::json!({"user": NATIVE_USER, "conversation": conv, "text": "hello", "idempotency_key": k_plain}))?;
    assert_eq!(
        sent_status(&env, &conv, &k_secret)?,
        reqwest::StatusCode::NOT_FOUND,
        "the stored copy of the consumed /secret message is gone"
    );
    assert_eq!(
        sent_status(&env, &conv, &k_plain)?,
        reqwest::StatusCode::OK,
        "positive control: an ordinary message's copy is kept"
    );
    // A restarted adapter that re-sends the same key is answered `duplicate_delivery` (ruling: a duplicate /secret is still
    // flagged), so the restarted adapter deletes the fresh copy of the re-sent text too.
    drop(env);
    let env2 = make_env("attsecret-http")?;
    // Positive control: re-sending the ordinary message's key is answered Duplicate, unflagged, and its copy IS stored after
    // the restart, so the /secret NOT_FOUND below is meaningful.
    post_json(&env2, serde_json::json!({"user": NATIVE_USER, "conversation": conv, "text": "hello", "idempotency_key": k_plain}))?;
    assert_eq!(
        sent_status(&env2, &conv, &k_plain)?,
        reqwest::StatusCode::OK,
        "positive control: a re-sent ordinary message's copy is stored by the restarted adapter"
    );
    let again = post_json(&env2, serde_json::json!({"user": NATIVE_USER, "conversation": conv, "text": "/secret", "idempotency_key": k_secret}))?;
    assert!(!again.contains("Stored"), "{again}");
    assert_eq!(
        sent_status(&env2, &conv, &k_secret)?,
        reqwest::StatusCode::NOT_FOUND,
        "a duplicate /secret delivery is flagged too, so the restarted adapter deletes the new copy"
    );
    Ok(())
}
