// e2e/tests/usage_budgets.rs
//
// Usage accounting and budgets (docs/specs/2026-12-01-v2-usage-budgets.md, tests section): a real cluster, the fake
// LLM (which reports `usage.input_tokens` in `message_start` and `output_tokens` in `message_delta`, so every model call
// spends at least 2 tokens), and a named test user with a 1-token per-day budget set through `PUT /admin/usage/budgets`.
// The first message is answered (nothing was spent before it), its spend is recorded, the second is refused with
// `usage budget reached (...)`, `GET /admin/usage` shows the spend and the budget lists `spent >= limit`.
//
// Shape mirrors `quota_admin.rs` (fixture, channel-http adapter, admin session, Drop cleanup guard).
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` and must run with `--test-threads=1`, same as every other suite
// in this directory that shares the live cluster.
mod support;

use std::io::Write;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use kubeclaw_broker::KeyRing;

use support::*;

const USER: &str = "usage-e2e-user";
const INSTANCE: &str = "usage-e2e-http";
const ADMIN: &str = "usage-e2e-admin";
const ADMIN_PW: &str = "correct-horse-battery-usage-e2e";

/// Copied from `quota_admin.rs`: each file under `tests/` compiles as its own crate.
fn write_credential_file(name: &str, credential: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-usage-budgets-credential-{name}-{}",
        std::process::id()
    ));
    let mut f = std::fs::File::create(&path).expect("failed to create credential temp file");
    f.write_all(credential.as_bytes())
        .expect("failed to write channel credential to temp file");
    path
}

fn broker_and_coordinator() -> &'static KeyRing {
    static KEYRING: std::sync::OnceLock<KeyRing> = std::sync::OnceLock::new();
    KEYRING.get_or_init(|| {
        adopt_or_bring_up()
            .map(|(ring, _)| ring)
            .expect("bring up the shared signing key, broker and coordinator")
    })
}

/// Removes this test's budget and recorded usage by direct SQL. Used before the run (a run killed mid-test would
/// otherwise leave spend that refuses the next run's first turn) and on `Drop`, so it fires even when an assertion panics.
fn reset_usage_state() {
    for table in ["usage_budget", "llm_usage", "llm_usage_daily"] {
        let column = if table == "usage_budget" {
            "user_id"
        } else {
            "principal"
        };
        let _ = psql_scalar(&format!(
            "DELETE FROM {table} WHERE {column} IN (SELECT id FROM \"user\" WHERE username = '{USER}')"
        ));
    }
}

struct UsageCleanup;

impl Drop for UsageCleanup {
    fn drop(&mut self) {
        reset_usage_state();
    }
}

fn send(
    client: &reqwest::blocking::Client,
    addr: &str,
    text: &str,
    key: &str,
) -> Result<(serde_json::Value, String)> {
    let resp = client
        .post(format!("http://{addr}/message"))
        .json(&serde_json::json!({
            "user": "e2e-user",
            "conversation": "conv-usage-e2e",
            "text": text,
            "idempotency_key": key
        }))
        .timeout(Duration::from_secs(60))
        .send()
        .with_context(|| format!("POST /message ({key}) failed"))?;
    assert!(
        resp.status().is_success(),
        "channel-http returned {}",
        resp.status()
    );
    let body = resp.text().context("reading the SSE body")?;
    let events = parse_sse_events(&body);
    let done = events
        .last()
        .cloned()
        .unwrap_or_else(|| panic!("no SSE events at all for {key}: {body}"));
    let text = done["text"].as_str().unwrap_or_default().to_string();
    Ok((done, text))
}

fn admin_get(
    client: &reqwest::blocking::Client,
    admin: &AdminSession,
    path_and_query: &str,
) -> Result<serde_json::Value> {
    let resp = client
        .get(format!("{}{path_and_query}", admin.addr))
        .bearer_auth(&admin.token)
        .timeout(Duration::from_secs(30))
        .send()
        .with_context(|| format!("GET {path_and_query} failed"))?;
    let status = resp.status();
    let body = resp.text().context("reading the admin response body")?;
    assert!(
        status.is_success(),
        "GET {path_and_query} -> {status}: {body}"
    );
    serde_json::from_str(&body)
        .with_context(|| format!("GET {path_and_query} body was not JSON: {body}"))
}

/// The row for `USER` in `GET /admin/usage?group_by=user`.
fn user_row(report: &serde_json::Value) -> Option<serde_json::Value> {
    report["rows"]
        .as_array()?
        .iter()
        .find(|r| r["key"].as_str() == Some(USER))
        .cloned()
}

#[test]
fn a_one_token_user_budget_answers_the_first_turn_then_refuses_the_second() -> Result<()> {
    let _ring = broker_and_coordinator();

    let credential = seed_e2e_fixture(
        INSTANCE,
        USER,
        &["http_get"],
        &[("http_get", "tool-http-get:e2e", "echo-passthrough")],
    )?;
    let credential_file = write_credential_file("usage-budgets", &credential);

    let channel_binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter = ChannelHttpProcess::start(
        &channel_binary,
        &coordinator_addr,
        INSTANCE,
        &credential_file,
    )?;

    let admin = admin_session(ADMIN, ADMIN_PW)?;
    let client = reqwest::blocking::Client::new();

    // Idempotent re-seed (see `reset_usage_state`), then the guard that removes the budget and the usage afterwards.
    reset_usage_state();
    let _cleanup = UsageCleanup;

    // A 1-token per-day budget for the fixture user. The fake LLM reports at least 2 tokens per call (message count as
    // input, 1 output), so the first turn (spent 0 before it) is allowed and pushes the spend past the limit.
    let put = client
        .put(format!("{}/admin/usage/budgets", admin.addr))
        .bearer_auth(&admin.token)
        .json(&serde_json::json!({
            "subject": { "user": USER },
            "metric": "tokens",
            "period": "day",
            "limit": 1
        }))
        .timeout(Duration::from_secs(30))
        .send()
        .context("PUT /admin/usage/budgets failed")?;
    let put_status = put.status();
    let put_body = put.text().unwrap_or_default();
    assert!(
        put_status.is_success(),
        "PUT /admin/usage/budgets -> {put_status}: {put_body}"
    );

    // First turn: allowed, fake-llm's normal reply.
    let (first_done, first_text) = send(&client, &adapter.http_addr, "hello", "usage-e2e-turn-1")?;
    assert!(
        first_done["error"].is_null() && first_text == "echo: hello",
        "the first turn must be allowed (nothing spent yet) and get fake-llm's real reply: {first_done:#?}"
    );

    // The spend is recorded: GET /admin/usage shows this user with tokens > 0 and at least one call.
    let deadline = Instant::now() + Duration::from_secs(30);
    let row = loop {
        let report = admin_get(&client, &admin, "/admin/usage?group_by=user")?;
        if let Some(row) = user_row(&report) {
            if row["tokens"].as_i64().unwrap_or(0) > 0 {
                break row;
            }
        }
        assert!(
            Instant::now() < deadline,
            "GET /admin/usage never showed tokens for {USER}: {report:#}"
        );
        std::thread::sleep(Duration::from_millis(500));
    };
    assert!(
        row["calls"].as_i64().unwrap_or(0) >= 1,
        "the usage row must count at least one call: {row:#}"
    );

    // Second turn: the budget is exhausted, so the turn is refused with the stable refusal prefix.
    let (_second_done, second_text) = send(
        &client,
        &adapter.http_addr,
        "hello again",
        "usage-e2e-turn-2",
    )?;
    // Verbatim shape (spec section 7): `usage budget reached (user <USER>, day); resets at <RFC 3339 UTC>`.
    let prefix = format!("usage budget reached (user {USER}, day); resets at ");
    // The channel-http adapter renders the failed turn's End error as `Error { code: "turn_error", message: "<refusal>" }`; accept that
    // shape (take the message) as well as the bare refusal text.
    let trimmed = second_text.trim();
    let refusal: &str = if trimmed.starts_with("Error { code:") {
        trimmed
            .split_once("message: \"")
            .and_then(|(_, rest)| rest.rsplit_once('"'))
            .map_or(trimmed, |(message, _)| message)
    } else {
        trimmed
    };
    assert!(
        refusal.starts_with(&prefix),
        "the second turn must be refused once the 1-token budget is spent: {second_text:?}"
    );
    chrono::DateTime::parse_from_rfc3339(&refusal[prefix.len()..]).unwrap_or_else(|e| {
        panic!("the refusal must end with an RFC 3339 instant: {second_text:?}: {e}")
    });

    // The budget list shows the budget with spent >= limit.
    let budgets = admin_get(&client, &admin, "/admin/usage/budgets")?;
    let budget = budgets["items"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|b| b["subject"]["user"].as_str() == Some(USER))
        })
        .cloned()
        .unwrap_or_else(|| panic!("the budget for {USER} is not listed: {budgets:#}"));
    assert!(
        budget["spent"].as_i64().unwrap_or(0) >= budget["limit"].as_i64().unwrap_or(1),
        "the budget must show spent >= limit: {budget:#}"
    );

    // Remove the budget through the API (the guard is the backstop if an assertion above panics first).
    let del = client
        .delete(format!(
            "{}/admin/usage/budgets/user/{USER}/tokens/day",
            admin.addr
        ))
        .bearer_auth(&admin.token)
        .timeout(Duration::from_secs(30))
        .send()
        .context("DELETE /admin/usage/budgets failed")?;
    assert_eq!(
        del.status().as_u16(),
        204,
        "DELETE budget: {:?}",
        del.text()
    );

    Ok(())
}
