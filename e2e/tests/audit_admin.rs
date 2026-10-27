// e2e/tests/audit_admin.rs
//
// S3-T3 (gap-closure audit finding N3): the authorization-audit admin
// surface, `GET /admin/audit/authz` and `kubeclaw-admin audit authz`,
// driven end to end -- a real denied tool call through a channel (the
// fixture's linked native identity, NOT the backing user account's own
// username -- see `write_message_body` below) leaves a real `authz_audit`
// deny row, and `kubeclaw-admin audit authz --user <principal> --verdict
// deny` shows it.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` and must run with
// `--test-threads=1`, same as every other suite in this directory that
// shares the live cluster. NOT run by the implementer of this task --
// compiled only (`cargo test --no-run`); a controller e2e gate runs the
// live suite serially against the shared cluster.
mod support;

use std::io::Write;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use kubeclaw_broker::KeyRing;

use support::*;

fn broker_and_coordinator() -> &'static KeyRing {
    static KEYRING: std::sync::OnceLock<KeyRing> = std::sync::OnceLock::new();
    KEYRING.get_or_init(|| {
        adopt_or_bring_up().map(|(ring, _)| ring)
            .expect("bring up the shared signing key, broker and coordinator")
    })
}

/// Copied from `turn.rs`'s own identical helper -- each file under `tests/`
/// compiles as its own crate, so there is no shared place to import this
/// tiny wrapper from.
fn write_credential_file(name: &str, credential: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-audit-admin-credential-{name}-{}",
        std::process::id()
    ));
    let mut f = std::fs::File::create(&path).expect("failed to create credential temp file");
    f.write_all(credential.as_bytes())
        .expect("failed to write channel credential to temp file");
    path
}

/// Best-effort teardown of the pid-unique rows this test creates, on
/// `Drop` so it fires even if an assertion panics partway through (mirrors
/// `group_admin.rs`'s `Cleanup` guard). Every name is suffixed with
/// `std::process::id()` at the call site, so two runs never collide --
/// this guard is a courtesy, not the only thing standing between a failed
/// run and a poisoned fixture. Deliberately does NOT delete `authz_audit`
/// rows -- those are the append-only record this whole task exists to make
/// readable, and this test's own assertions read them back through the
/// CLI, not through a row count that a later cleanup could quietly change.
struct Cleanup {
    channel_instance_id: String,
    username: String,
    file: std::path::PathBuf,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = psql_scalar(&format!(
            "DELETE FROM channel_instance WHERE id = '{}'",
            self.channel_instance_id
        ));
        // Teardown of the test-created user, not a seed.
        let _ = psql_scalar(&format!(
            r#"DELETE FROM "user" WHERE username = '{}'"#,
            self.username
        ));
        let _ = std::fs::remove_file(&self.file);
    }
}

/// The property under test: a principal who is registered but granted
/// NOTHING gets a real, observable denial when a turn tries to call a
/// registered tool -- and that denial is exactly what `kubeclaw-admin
/// audit authz --user <principal> --verdict deny` surfaces afterward,
/// naming the same resource.
#[test]
fn a_denied_tool_call_through_a_channel_shows_up_in_the_audit_log_via_the_cli() -> Result<()> {
    let _ring = broker_and_coordinator();
    let pid = std::process::id();

    let channel_instance_id = format!("audit-e2e-http-{pid}");
    let principal_username = format!("audit-e2e-user-{pid}");

    // Register the channel instance and the principal, and register the
    // `http_get` tool manifest (shared/idempotent across every e2e suite
    // that registers it, same as `turn.rs`/`quota_admin.rs`/
    // `group_admin.rs`'s identical `register_tools` argument) -- but grant
    // NOTHING (`grant_tools: &[]`): the principal holds no `invoke
    // tool:http_get` grant at all, so step 6's tool-visibility check
    // (`crates/coordinator/src/turn/tools.rs::visible_tool_list`) denies
    // it and writes the `authz_audit` row this test reads back.
    let credential = seed_e2e_fixture(
        &channel_instance_id,
        &principal_username,
        &[],
        &[("http_get", "tool-http-get:e2e", "echo-passthrough")],
    )?;
    let credential_file = write_credential_file("main", &credential);
    let _cleanup = Cleanup {
        channel_instance_id: channel_instance_id.clone(),
        username: principal_username.clone(),
        file: credential_file.clone(),
    };

    let channel_binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter = ChannelHttpProcess::start(
        &channel_binary,
        &coordinator_addr,
        &channel_instance_id,
        &credential_file,
    )?;

    let client = reqwest::blocking::Client::new();

    // The channel-native identity `seed_e2e_fixture` links is ALWAYS the
    // literal string "e2e-user" (`FIXED_NATIVE_IDENTITY`,
    // `crates/coordinator/src/bin/kubeclaw-coordinator.rs`), never
    // `principal_username` -- a sibling e2e test previously failed on
    // exactly that mistake. The `/message` body's `"user"` field must be
    // the channel-native identity, not the backing account's own username.
    let refused = client
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&serde_json::json!({
            "user": "e2e-user",
            "conversation": "conv-audit-e2e",
            "text": "CALL_TOOL:http_get:{\"path\":\"/get\"}",
            "idempotency_key": "audit-e2e-turn-1"
        }))
        .timeout(Duration::from_secs(60))
        .send()
        .context("POST /message failed")?;
    assert!(
        refused.status().is_success(),
        "channel-http returned {}",
        refused.status()
    );
    let refused_body = refused.text().context("reading turn's SSE body")?;
    let refused_events = parse_sse_events(&refused_body);
    let refused_done = refused_events
        .last()
        .unwrap_or_else(|| panic!("no SSE events at all for the turn: {refused_body}"));
    let refused_text = refused_done["text"].as_str().unwrap_or_default();
    assert!(
        refused_text.contains("unknown tool") && refused_text.contains("http_get"),
        "with no grant at all, http_get must be invisible to the principal's own turn: \
         {refused_text:?}"
    );

    // -- admin session, same bootstrap other admin-surface e2e tests use --
    let admin_username = format!("audit-e2e-admin-{pid}");
    let admin_password = "correct-horse-battery-audit-e2e";
    let pg_pf = PortForward::start("postgres", 5432)?;
    let database_url = format!(
        "postgres://kubeclaw:kubeclaw-e2e-password@127.0.0.1:{}/kubeclaw",
        pg_pf.local_port
    );
    seed_local_admin(&database_url, &admin_username, admin_password)
        .context("seeding the local admin used to drive kubeclaw-admin audit")?;

    let admin_pf = PortForward::start("coordinator", 9002)?;
    let admin_addr = format!("http://127.0.0.1:{}", admin_pf.local_port);
    let admin_binary = admin_cli_binary()?;

    let (ok, admin_token, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &["login", "--username", &admin_username, "--password-stdin"],
        Some(&format!("{admin_password}\n")),
    )?;
    if !ok {
        bail!("kubeclaw-admin login failed: {stderr}");
    }

    // `admin:*` is what `seed_local_admin` grants (the bootstrap admin
    // shape every other admin-surface e2e test relies on) -- this call
    // also proves that wildcard covers the new `admin:audit` grant kind,
    // same as `crates/coordinator/tests/admin_audit.rs`'s own coverage at
    // the integration level.
    let (ok, list_out, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &[
            "audit",
            "authz",
            "--user",
            &principal_username,
            "--verdict",
            "deny",
            "--token",
            &admin_token,
        ],
        None,
    )?;
    if !ok {
        bail!("kubeclaw-admin audit authz failed: {stderr}");
    }
    assert!(
        list_out.contains(&principal_username)
            && list_out.contains("tool:http_get")
            && list_out.contains("\"deny\""),
        "the denied tool call must show up as a deny row naming the principal and the \
         resource: {list_out}"
    );

    Ok(())
}

/// The ONE call that still seeds through a pod in the coordinator image (docs/specs/2026-10-27-v2-test-speed.md D13): every other
/// `seed_e2e_fixture*` now runs on the host, so this keeps the in-image `seed-e2e-fixture` path and its env gate exercised.
#[test]
fn the_in_image_seed_path_still_seeds_the_common_fixture_shape() -> Result<()> {
    let _ = broker_and_coordinator();
    let id = unique("ci-seedcanary");
    let credential = seed_e2e_fixture_in_pod(&id, "e2e-seed-canary", &["echo"], &[("echo", "tool-http-get:e2e", "echo-passthrough")])?;
    assert!(!credential.is_empty(), "the pod seed printed no channel credential");
    // the same fixture through the host path must also work
    let id2 = unique("ci-seedhost");
    let c2 = seed_e2e_fixture(&id2, "e2e-seed-canary", &["echo"], &[("echo", "tool-http-get:e2e", "echo-passthrough")])?;
    assert!(!c2.is_empty());
    Ok(())
}
