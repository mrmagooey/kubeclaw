// e2e/tests/session_pin.rs
//
// S6 (#54): a reply goes to the adapter session the message came from, not to the instance's most recently
// attached session. Two channel-http processes attach to ONE instance; under the old rule A's reply is delivered
// to B (the newer session) and A's POST /message never sees it.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` and `--test-threads=1`.
mod support;

use anyhow::{Context, Result};
use std::time::Duration;
use support::*;

const USER: &str = "e2e-user";

/// One turn whose reply must be exactly fake-llm's echo of THIS text (so it cannot be the other session's reply).
fn say_echoed(p: &ChannelHttpProcess, who: &str, conv: &str, text: &str) -> Result<()> {
    let reply = p
        .say(USER, conv, text, &unique(&format!("k-{who}")))
        .with_context(|| format!("{who}: no reply to {text:?} on its own session (misrouted to the other session?)"))?;
    assert_eq!(reply, format!("echo: {text}"), "{who} must get the reply to its own request");
    Ok(())
}

fn get_json(p: &ChannelHttpProcess, path: &str, query: &[(&str, &str)]) -> Result<serde_json::Value> {
    let resp = reqwest::blocking::Client::new()
        .get(format!("http://{}{path}", p.http_addr))
        .query(query)
        .timeout(Duration::from_secs(30))
        .send()
        .with_context(|| format!("GET {path}"))?;
    let status = resp.status();
    let body = resp.text().with_context(|| format!("GET {path}: reading the body"))?;
    anyhow::ensure!(status.is_success(), "GET {path} returned {status}: {body}");
    serde_json::from_str(&body).with_context(|| format!("GET {path} was not JSON: {body}"))
}

#[test]
fn two_adapter_processes_on_one_instance_each_get_their_own_replies() -> Result<()> {
    support::ensure_control_plane()?;
    let instance = "pin-http";
    let credential = seed_e2e_fixture(
        instance,
        "pin-user",
        &["http_get"],
        &[("http_get", "tool-http-get:e2e", "echo-passthrough")],
    )?;
    let credential_file = write_temp_credential("pin", &credential);
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let a = ChannelHttpProcess::start(&binary, &addr, instance, &credential_file)?; // attaches first
    let b = ChannelHttpProcess::start(&binary, &addr, instance, &credential_file)?; // attaches second: "current" under the old rule
    let (conv_a, conv_b) = (unique("conv-a"), unique("conv-b"));
    // Every text carries a per-run unique marker so the cross-checks below cannot match by accident.
    let (ma, mb) = (unique("MARKA"), unique("MARKB"));
    let texts_of = |m: &str| -> Vec<String> {
        std::iter::once(format!("{m}-hello"))
            .chain((0..3).map(|i| format!("{m}-r{i}")))
            .collect()
    };
    let (ta, tb) = (texts_of(&ma), texts_of(&mb));

    // start() waits only on /healthz, not on coordinator attach, so the first A message may go out before B
    // attaches and prove little. The discriminating cases are A's later rounds: they run after B's first reply,
    // when B is guaranteed attached and "current" under the old rule, so without the pin A's reply would be
    // delivered to B and A's request would fail at its timeout.
    for (x, y) in ta.iter().zip(&tb) {
        say_echoed(&a, "A", &conv_a, x)?;
        say_echoed(&b, "B", &conv_b, y)?;
    }

    // Each conversation's history holds exactly its own turns, in order.
    for (name, p, conv, sent) in [("A", &a, &conv_a, &ta), ("B", &b, &conv_b, &tb)] {
        let h = get_json(p, "/history", &[("conversation", conv.as_str())])?;
        let texts: Vec<String> = h["messages"]
            .as_array()
            .with_context(|| format!("{name}: history had no messages: {h}"))?
            .iter()
            .map(|m| m["text"].as_str().unwrap_or_default().to_string())
            .collect();
        let want: Vec<String> = sent.iter().flat_map(|t| [t.clone(), format!("echo: {t}")]).collect();
        assert_eq!(texts, want, "{name}: history holds exactly its own conversation");
    }

    // Neither session was handed a frame for the other's conversation as an unsolicited turn end.
    for (name, p, others) in [("A", &a, &tb), ("B", &b, &ta)] {
        let u = get_json(p, "/unsolicited", &[])?;
        let ends = u["ends"].as_array().cloned().unwrap_or_default();
        for needle in others {
            assert!(
                !ends.iter().any(|e| e.to_string().contains(needle.as_str())),
                "{name} holds an unsolicited frame containing the other session's text {needle:?}: {u}"
            );
        }
    }
    Ok(())
}
