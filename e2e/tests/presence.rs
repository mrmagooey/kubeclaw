// e2e/tests/presence.rs
//
// S4 (#59): the coordinator sends Presence typing frames to adapters that declare `Features.presence`.
// channel-http (a test vehicle) surfaces them as SSE `typing` events.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` and `--test-threads=1`.
mod support;

use anyhow::{Context, Result};
use support::*;

const USER: &str = "presence-user";
const NATIVE_USER: &str = "e2e-user";

struct Env {
    adapter: ChannelHttpProcess,
    _coord_pf: PortForward,
}

fn env(instance: &str, declare_presence: bool) -> Result<Env> {
    let credential = seed_e2e_fixture(
        instance,
        USER,
        &["http_get"],
        &[("http_get", "tool-http-get:e2e", "echo-passthrough")],
    )?;
    let credential_file = write_temp_credential(instance, &credential);
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let extra: &[(&str, &str)] = if declare_presence {
        &[("KUBECLAW_CHANNEL_DECLARE_PRESENCE", "true")]
    } else {
        &[("KUBECLAW_CHANNEL_DECLARE_PRESENCE", "false")]
    };
    let adapter = ChannelHttpProcess::start_with_env(
        &binary,
        &format!("http://127.0.0.1:{}", coord_pf.local_port),
        instance,
        &credential_file,
        extra,
    )?;
    Ok(Env {
        adapter,
        _coord_pf: coord_pf,
    })
}

/// Like `parse_sse_events`, but keeps each event's `event:` name (None for the default message event).
fn parse_sse_named_events(body: &str) -> Vec<(Option<String>, serde_json::Value)> {
    let mut out = Vec::new();
    for block in body.split("\n\n") {
        let mut name = None;
        let mut data = String::new();
        for line in block.lines() {
            if let Some(n) = line.strip_prefix("event:") {
                name = Some(n.trim().to_string());
            } else if let Some(d) = line.strip_prefix("data:") {
                data.push_str(d.trim_start());
            }
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&data) {
            out.push((name, v));
        }
    }
    out
}

fn post(env: &Env, conversation: &str, key: &str) -> Result<String> {
    reqwest::blocking::Client::new()
        .post(format!("http://{}/message", env.adapter.http_addr))
        .json(&serde_json::json!({
            "user": NATIVE_USER,
            "conversation": conversation,
            "text": "say something",
            "idempotency_key": key,
        }))
        .timeout(std::time::Duration::from_secs(60))
        .send()
        .context("POST /message failed")?
        .text()
        .context("reading the SSE body failed")
}

#[test]
fn a_declaring_channel_http_stream_shows_typing_true_before_the_reply_and_false_before_the_end(
) -> Result<()> {
    support::ensure_control_plane()?;
    let env = env("presence-http", true)?;
    let conv = unique("conv-typing");
    let body = post(&env, &conv, &unique("k-typing"))?;
    let events = parse_sse_named_events(&body);
    for (n, v) in &events {
        if n.as_deref() == Some("typing") {
            assert_eq!(v["conversation"], serde_json::json!(conv), "{v}");
        }
    }
    let typing: Vec<(usize, bool)> = events
        .iter()
        .enumerate()
        .filter(|(_, (n, _))| n.as_deref() == Some("typing"))
        .map(|(i, (_, v))| (i, v["typing"].as_bool().expect("typing is a bool")))
        .collect();
    let first_true = typing
        .iter()
        .find(|(_, t)| *t)
        .map(|(i, _)| *i)
        .expect("a typing=true event");
    let last_false = typing
        .iter()
        .rev()
        .find(|(_, t)| !*t)
        .map(|(i, _)| *i)
        .expect("a typing=false event");
    let done = events
        .iter()
        .position(|(_, v)| v.get("done") == Some(&serde_json::json!(true)))
        .expect("the final event");
    assert!(
        first_true < last_false && last_false < done,
        "true ... false ... done: {typing:?} done@{done}"
    );
    Ok(())
}

#[test]
fn a_channel_http_that_did_not_declare_presence_gets_no_typing_events() -> Result<()> {
    support::ensure_control_plane()?;
    let env = env("presence-http-off", false)?;
    let body = post(&env, &unique("conv-notyping"), &unique("k-notyping"))?;
    let events = parse_sse_named_events(&body);
    assert!(!events.is_empty(), "control: the turn produced events");
    assert!(
        events.iter().all(|(n, _)| n.as_deref() != Some("typing")),
        "{events:?}"
    );
    Ok(())
}
