// e2e/tests/quota_admin.rs
//
// S3-T1 (PROJECT-STATE risk 50 / docs/specs/2026-09-25-v2-registry-authz.md
// A22): the quota admin surface, `PUT|GET|DELETE /admin/quota` and
// `kubeclaw-admin quota set|list|delete`, driven end to end through the
// real CLI against a real deployed coordinator -- a capacity-1 `llm_turn`
// bucket for a named (non-anonymous) test user: the first turn is
// allowed and gets a real reply, the second is refused with the quota
// wire error, and the bucket is removed afterward.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` and must run with
// `--test-threads=1`, same as every other suite in this directory that
// shares the live cluster.
mod support;

use std::io::Write;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use kubeclaw_broker::KeyRing;

use support::*;

/// Copied from `turn.rs`'s own identical helper -- each file under `tests/`
/// compiles as its own crate, so there is no shared place to import this
/// tiny wrapper from.
fn write_credential_file(name: &str, credential: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-quota-admin-credential-{name}-{}",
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
        bring_up_broker_and_coordinator()
            .expect("bring up the shared signing key, broker and coordinator")
    })
}

/// Best-effort cleanup of the quota bucket this test provisions, on `Drop`
/// so it fires even if an assertion panics partway through -- same shape as
/// `matrix.rs`'s own `QuotaCleanup` guard for the same table. Deleting via
/// direct SQL here (not the CLI) is deliberate: this guard must still clean
/// up even if the CLI-driven `delete` step itself is what failed.
struct QuotaBucketCleanup {
    username: String,
}

impl Drop for QuotaBucketCleanup {
    fn drop(&mut self) {
        let _ = psql_scalar(&format!(
            "DELETE FROM quota_bucket WHERE kind = 'llm_turn' AND principal = \
             (SELECT id FROM \"user\" WHERE username = '{}')",
            self.username
        ));
    }
}

/// The property under test: a named (non-anonymous) principal with a
/// capacity-1 `llm_turn` bucket gets exactly one allowed turn, then a quota
/// refusal on the next one -- set up and torn down entirely through
/// `kubeclaw-admin quota`, never a direct SQL insert into `quota_bucket`.
#[test]
fn a_capacity_one_quota_bucket_set_via_the_cli_allows_one_turn_then_refuses_the_next() -> Result<()>
{
    let _ring = broker_and_coordinator();

    let credential = seed_e2e_fixture(
        "quota-e2e-http",
        "quota-e2e-user",
        &["http_get"],
        &[("http_get", "tool-http-get:e2e", "echo-passthrough")],
    )?;
    let credential_file = write_credential_file("quota-admin", &credential);

    let channel_binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter = ChannelHttpProcess::start(
        &channel_binary,
        &coordinator_addr,
        "quota-e2e-http",
        &credential_file,
    )?;

    // -- admin session, same bootstrap `mint_channel_token_via_cli` uses:
    // idempotent re-seed of a local admin, then a real `kubeclaw-admin
    // login` against the deployed coordinator's admin port. --
    let admin_username = "quota-e2e-admin";
    let admin_password = "correct-horse-battery-quota-e2e";
    let pg_pf = PortForward::start("postgres", 5432)?;
    let database_url = format!(
        "postgres://kubeclaw:kubeclaw-e2e-password@127.0.0.1:{}/kubeclaw",
        pg_pf.local_port
    );
    psql_scalar(&format!(
        r#"DELETE FROM "user" WHERE username = '{admin_username}'"#
    ))?;
    seed_local_admin(&database_url, admin_username, admin_password)
        .context("seeding the local admin used to drive kubeclaw-admin quota")?;

    let admin_pf = PortForward::start("coordinator", 9002)?;
    let admin_addr = format!("http://127.0.0.1:{}", admin_pf.local_port);
    let admin_binary = admin_cli_binary()?;

    let (ok, admin_token, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &["login", "--username", admin_username, "--password-stdin"],
        Some(&format!("{admin_password}\n")),
    )?;
    if !ok {
        bail!("kubeclaw-admin login failed: {stderr}");
    }

    // I2 (code-quality review): idempotent re-seed, same reasoning as the
    // admin-user `DELETE` a few lines above. `put_bucket`'s update path
    // deliberately clamps `tokens` down to the new `capacity` rather than
    // resetting it (so a capacity decrease can't leave a bucket over its
    // own new ceiling) -- which means a bucket left behind by a run that
    // was killed mid-test (after the first turn spent the single token,
    // before the final `quota delete` or this `Drop` guard could run) would
    // otherwise survive with `tokens = 0`, and the next run's `quota set`
    // would hit the UPDATE branch and clamp to `min(0, 1) = 0`, not reset
    // to `1` -- silently failing this test's very first assertion for a
    // reason that has nothing to do with the code under test.
    psql_scalar(
        "DELETE FROM quota_bucket WHERE kind = 'llm_turn' AND principal = \
         (SELECT id FROM \"user\" WHERE username = 'quota-e2e-user')",
    )?;

    // Provision a capacity-1, zero-refill `llm_turn` bucket for the fixture
    // user -- zero refill so the second turn cannot be allowed by a
    // coincidental refill tick during the test's own runtime.
    let _cleanup = QuotaBucketCleanup {
        username: "quota-e2e-user".to_string(),
    };
    let (ok, _out, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &[
            "quota",
            "set",
            "--user",
            "quota-e2e-user",
            "--kind",
            "llm_turn",
            "--capacity",
            "1",
            "--refill-per-second",
            "0",
            "--token",
            &admin_token,
        ],
        None,
    )?;
    if !ok {
        bail!("kubeclaw-admin quota set failed: {stderr}");
    }

    // `quota list` must show exactly the bucket just set.
    let (ok, list_out, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &["quota", "list", "--token", &admin_token],
        None,
    )?;
    if !ok {
        bail!("kubeclaw-admin quota list failed: {stderr}");
    }
    assert!(
        list_out.contains("quota-e2e-user") && list_out.contains("llm_turn"),
        "quota list must show the bucket just set: {list_out}"
    );

    let client = reqwest::blocking::Client::new();

    // First turn: allowed, a real reply.
    let first = client
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&serde_json::json!({
            "user": "e2e-user",
            "conversation": "conv-quota-e2e",
            "text": "hello",
            "idempotency_key": "quota-e2e-turn-1"
        }))
        .timeout(Duration::from_secs(60))
        .send()
        .context("POST /message (first turn) failed")?;
    assert!(
        first.status().is_success(),
        "channel-http returned {}",
        first.status()
    );
    let first_body = first.text().context("reading first turn's SSE body")?;
    let first_events = parse_sse_events(&first_body);
    let first_done = first_events
        .last()
        .unwrap_or_else(|| panic!("no SSE events at all for the first turn: {first_body}"));
    let first_text = first_done["text"].as_str().unwrap_or_default();
    assert!(
        first_done["error"].is_null() && first_text == "echo: hello",
        "the first turn must be allowed by the fresh capacity-1 bucket and get fake-llm's real \
         reply, not a refusal of any kind: {first_events:#?}"
    );

    // Second turn, same principal, same kind: the single token is spent,
    // so this one must be refused with the quota wire error
    // (`crates/coordinator/src/turn/mod.rs`'s `QuotaExceeded` ->
    // "quota exceeded; retry after Ns", surfaced into the SSE `text` field
    // the same way Step 7 of `registry_authz_dod.rs` proves the anonymous
    // fail-closed denial reaches the wire).
    let second = client
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&serde_json::json!({
            "user": "e2e-user",
            "conversation": "conv-quota-e2e",
            "text": "hello again",
            "idempotency_key": "quota-e2e-turn-2"
        }))
        .timeout(Duration::from_secs(60))
        .send()
        .context("POST /message (second turn) failed")?;
    assert!(
        second.status().is_success(),
        "channel-http returned {}",
        second.status()
    );
    let second_body = second.text().context("reading second turn's SSE body")?;
    let second_events = parse_sse_events(&second_body);
    let second_done = second_events
        .last()
        .unwrap_or_else(|| panic!("no SSE events at all for the second turn: {second_body}"));
    let second_text = second_done["text"].as_str().unwrap_or_default();
    assert!(
        second_text.contains("quota exceeded"),
        "the second turn must be refused once the capacity-1 bucket's single token is spent: {second_text:?}"
    );

    // Delete the bucket through the CLI (the `_cleanup` guard above is the
    // best-effort backstop if this, or an earlier assertion, panics first).
    let (ok, _out, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &[
            "quota",
            "delete",
            "--user",
            "quota-e2e-user",
            "--kind",
            "llm_turn",
            "--token",
            &admin_token,
        ],
        None,
    )?;
    if !ok {
        bail!("kubeclaw-admin quota delete failed: {stderr}");
    }

    let (ok, list_after_out, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &["quota", "list", "--token", &admin_token],
        None,
    )?;
    if !ok {
        bail!("kubeclaw-admin quota list (after delete) failed: {stderr}");
    }
    assert!(
        !list_after_out.contains("quota-e2e-user"),
        "the deleted bucket must no longer be listed: {list_after_out}"
    );

    Ok(())
}
