// e2e/tests/unverified_ceiling.rs
//
// D4 (docs/specs/2026-09-29-v2-unverified-ceiling.md, U8c): the dedicated
// proof that the restricted ceiling actually gates a real turn. Uses
// seed_e2e_fixture (the fixture's own channel is always verification =
// 'none', hardcoded in kubeclaw-coordinator.rs's run_seed_e2e_fixture),
// and U8(a) means every FIXTURE-GRANTED tool is already widened into
// unverified-ceiling by seed-e2e-fixture itself -- so this test grants
// TWO tools through the channel's own ceiling role, but only ONE of them
// (the fixture-widened one) ends up in unverified-ceiling; the SECOND
// uses a pid-unique name this test alone widens and cleans up (U8c),
// insulating its own negative control from the fact that
// unverified-ceiling is a single, long-lived, accumulating GLOBAL role
// shared with every other e2e/integration test (U8c's accepted risk).
//
// Requires a cluster from `cd e2e && ./cluster-up.sh`; shares the live
// cluster with every other suite, same reasoning as turn.rs's own header.
mod support;

use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result};
use kubeclaw_broker::KeyRing;

use support::*;

fn broker_and_coordinator() -> &'static KeyRing {
    static KEYRING: OnceLock<KeyRing> = OnceLock::new();
    KEYRING.get_or_init(|| {
        bring_up_broker_and_coordinator()
            .expect("failed to seed the shared signing key and bring up broker + coordinator")
    })
}

fn write_credential_file(name: &str, credential: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-unverified-ceiling-credential-{name}-{}",
        std::process::id()
    ));
    std::fs::write(&path, credential).expect("write channel credential to temp file");
    path
}

/// U8(c): a pid-unique tool name, so this test's own negative control
/// can never be defeated by another test's (or a prior run's)
/// accumulated widening of the GLOBAL unverified-ceiling role.
fn pid_unique_tool_name() -> String {
    format!("d4_probe_{}", std::process::id())
}

#[test]
fn a_second_tool_stays_invisible_under_unverified_ceiling_until_explicitly_widened() -> Result<()> {
    let _ring = broker_and_coordinator();
    let tool_a = "d4_allowed_always"; // fixed: seed-e2e-fixture's own U8(a) widening covers it.
    let tool_b = pid_unique_tool_name();

    let credential = seed_e2e_fixture(
        "http-e2e-d4",
        "d4-user",
        &[tool_a, &tool_b],
        &[
            (tool_a, "tool-http-get:e2e", "echo-passthrough"),
            (&tool_b, "tool-http-get:e2e", "echo-passthrough"),
        ],
    )?;
    let credential_file = write_credential_file("d4", &credential);

    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter =
        ChannelHttpProcess::start(&binary, &coordinator_addr, "http-e2e-d4", &credential_file)?;

    let client = reqwest::blocking::Client::new();

    // tool_a: fixture-granted, U8(a) already widened unverified-ceiling
    // for it -- must dispatch.
    let resp_a = client
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&serde_json::json!({
            "user": "e2e-user", "conversation": "conv-d4-a",
            "text": format!("CALL_TOOL:{tool_a}:{{\"path\":\"/get\"}}"),
            "idempotency_key": "d4-turn-a"
        }))
        .timeout(Duration::from_secs(60))
        .send()
        .context("POST /message (tool_a) failed")?;
    assert!(resp_a.status().is_success());
    let body_a = resp_a.text().context("reading SSE body (tool_a)")?;
    let text_a = parse_sse_events(&body_a)
        .last()
        .expect("no SSE events at all (tool_a)")["text"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        text_a.contains("tool result received:"),
        "tool_a is fixture-widened into unverified-ceiling and must dispatch: {text_a:?}"
    );

    // tool_b: bound to the channel's ceiling, but NEVER added to
    // unverified-ceiling yet -- must be invisible.
    let resp_b1 = client
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&serde_json::json!({
            "user": "e2e-user", "conversation": "conv-d4-b",
            "text": format!("CALL_TOOL:{tool_b}:{{\"path\":\"/get\"}}"),
            "idempotency_key": "d4-turn-b1"
        }))
        .timeout(Duration::from_secs(60))
        .send()
        .context("POST /message (tool_b, capped) failed")?;
    assert!(resp_b1.status().is_success());
    let body_b1 = resp_b1
        .text()
        .context("reading SSE body (tool_b, capped)")?;
    let text_b1 = parse_sse_events(&body_b1)
        .last()
        .expect("no SSE events at all (tool_b, capped)")["text"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        text_b1.contains("unknown tool") && text_b1.contains(&tool_b),
        "tool_b must be invisible under the unwidened unverified-ceiling cap: {text_b1:?}"
    );

    // Positive control: an operator explicitly widens unverified-ceiling
    // for tool_b through the real admin CLI -- afterwards it dispatches.
    let admin_binary = admin_cli_binary()?;
    let admin_pf = PortForward::start("coordinator", 9002)?;
    let admin_addr = format!("http://127.0.0.1:{}", admin_pf.local_port);
    let database_url = format!(
        "postgres://kubeclaw:kubeclaw-e2e-password@postgres.{NAMESPACE}.svc.cluster.local:5432/kubeclaw"
    );
    seed_local_admin(&database_url, "e2e-d4-admin", "d4-correct-horse-battery")?;
    let (ok, token, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &["login", "--username", "e2e-d4-admin", "--password-stdin"],
        Some("d4-correct-horse-battery\n"),
    )?;
    assert!(ok, "login must succeed, stderr: {stderr}");

    // Read-modify-write -- same reasoning as registry_authz_dod.rs's own
    // U8(b) widening: `role put` replaces the WHOLE permission set, and
    // unverified-ceiling is shared with every other test's accumulated
    // widenings (U8c) -- an unconditional PUT here would erase them.
    let widen_path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-unverified-ceiling-widen-{}.json",
        std::process::id()
    ));
    let widen_role = |extra: Option<&str>| -> Result<()> {
        let (ok, current_json, stderr) = run_admin_cli(
            &admin_binary,
            &admin_addr,
            &["role", "get", "unverified-ceiling", "--token", &token],
            None,
        )?;
        assert!(ok, "get unverified-ceiling must succeed, stderr: {stderr}");
        let mut permissions: Vec<serde_json::Value> =
            serde_json::from_str::<serde_json::Value>(&current_json)
                .context("parsing unverified-ceiling's current permissions")?["permissions"]
                .as_array()
                .cloned()
                .unwrap_or_default();
        permissions.retain(|p| p["resource"] != format!("tool:{tool_b}"));
        if let Some(extra) = extra {
            permissions.push(serde_json::json!({"verb": "invoke", "resource": extra}));
        }
        std::fs::write(
            &widen_path,
            serde_json::json!({"permissions": permissions}).to_string(),
        )
        .context("writing the unverified-ceiling permission file")?;
        let (ok, _out, stderr) = run_admin_cli(
            &admin_binary,
            &admin_addr,
            &[
                "role",
                "put",
                "unverified-ceiling",
                "--file",
                widen_path.to_str().unwrap(),
                "--token",
                &token,
            ],
            None,
        )?;
        assert!(
            ok,
            "widening unverified-ceiling must succeed, stderr: {stderr}"
        );
        Ok(())
    };

    widen_role(Some(&format!("tool:{tool_b}")))?;

    let resp_b2 = client
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&serde_json::json!({
            "user": "e2e-user", "conversation": "conv-d4-b2",
            "text": format!("CALL_TOOL:{tool_b}:{{\"path\":\"/get\"}}"),
            "idempotency_key": "d4-turn-b2"
        }))
        .timeout(Duration::from_secs(60))
        .send()
        .context("POST /message (tool_b, widened) failed")?;
    assert!(resp_b2.status().is_success());
    let body_b2 = resp_b2
        .text()
        .context("reading SSE body (tool_b, widened)")?;
    let text_b2 = parse_sse_events(&body_b2)
        .last()
        .expect("no SSE events at all (tool_b, widened)")["text"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        text_b2.contains("tool result received:"),
        "tool_b must dispatch once unverified-ceiling is explicitly widened: {text_b2:?}"
    );

    // U8(c): idempotent cleanup -- remove exactly this run's pid-unique
    // grant again, so a re-run (or any later test) never inherits it.
    widen_role(None)?;
    let _ = std::fs::remove_file(&widen_path);

    Ok(())
}
