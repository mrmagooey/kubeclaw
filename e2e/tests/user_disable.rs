// e2e/tests/user_disable.rs
//
// S3-T4 (PROJECT-STATE risk 49 / docs/specs/2026-09-25-v2-registry-authz.md
// A16/A22): user disable/enable, driven end to end through the real CLI
// against a real deployed coordinator. `POST /admin/users/{username}/
// disable|enable` and `kubeclaw-admin user disable|enable` on the fixture's
// linked native identity "e2e-user": disabling it makes its next channel
// turn come back refused with the same "not permitted" wire text the
// anonymous fail-closed path renders (`registry_authz_dod.rs`'s Step 7),
// and with no reply from the model; enabling it restores a real reply.
//
// COMPILE ONLY per this task's dispatch -- do NOT run against a live
// cluster from this session; the controller runs e2e serially. Verify with
// `cd e2e && cargo test --no-run`.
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
        "kubeclaw-e2e-user-disable-credential-{name}-{}",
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

/// Best-effort cleanup of the local users this test seeds, on `Drop` so it
/// fires even if an assertion panics partway through -- same shape as
/// `quota_admin.rs`'s own `QuotaBucketCleanup`. Deleting via direct SQL
/// (not the CLI) is deliberate: this guard must still clean up even if the
/// CLI-driven steps themselves are what failed. Unique-per-run usernames
/// (this file's own `std::process::id()` suffix) mean cleanup ordering
/// across concurrent runs is a non-issue -- each run only ever touches its
/// own rows.
struct UsersCleanup {
    usernames: Vec<String>,
}

impl Drop for UsersCleanup {
    fn drop(&mut self) {
        for username in &self.usernames {
            let _ = psql_scalar(&format!(
                r#"DELETE FROM "user" WHERE username = '{username}'"#
            ));
        }
    }
}

/// The property under test: disabling the fixture's linked native identity
/// ("e2e-user") via `kubeclaw-admin user disable` refuses its next channel
/// turn with the exact "not permitted" wire text and no reply from the
/// model; `kubeclaw-admin user enable` restores a real reply on the turn
/// after that. Positive control bookends both ends: a turn BEFORE disable
/// gets a real reply, and the turn AFTER enable does too.
#[test]
fn disabling_the_fixture_user_refuses_its_next_turn_and_enabling_restores_a_real_reply(
) -> Result<()> {
    let _ring = broker_and_coordinator();
    let pid = std::process::id();

    let channel_instance_id = format!("s3t4-disable-http-{pid}");
    let fixture_username = format!("s3t4-disable-user-{pid}");
    let admin_username = format!("s3t4-disable-admin-{pid}");
    let admin_password = "correct-horse-battery-s3t4-disable";

    let credential = seed_e2e_fixture(
        &channel_instance_id,
        &fixture_username,
        &["http_get"],
        &[("http_get", "tool-http-get:e2e", "echo-passthrough")],
    )?;
    let credential_file = write_credential_file("s3t4", &credential);

    let channel_binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter = ChannelHttpProcess::start(
        &channel_binary,
        &coordinator_addr,
        &channel_instance_id,
        &credential_file,
    )?;

    // -- admin session, same bootstrap `quota_admin.rs`/
    // `mint_channel_token_via_cli` use: idempotent re-seed of a local
    // admin, then a real `kubeclaw-admin login` against the deployed
    // coordinator's admin port. --
    let pg_pf = PortForward::start("postgres", 5432)?;
    let database_url = format!(
        "postgres://kubeclaw:kubeclaw-e2e-password@127.0.0.1:{}/kubeclaw",
        pg_pf.local_port
    );
    psql_scalar(&format!(
        r#"DELETE FROM "user" WHERE username = '{admin_username}'"#
    ))?;
    seed_local_admin(&database_url, &admin_username, admin_password)
        .context("seeding the local admin used to drive kubeclaw-admin user disable/enable")?;

    let _cleanup = UsersCleanup {
        usernames: vec![admin_username.clone(), fixture_username.clone()],
    };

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

    let client = reqwest::blocking::Client::new();

    // Positive control (before): a real reply, proving the fixture user is
    // genuinely reachable before this test ever touches its status.
    let before = client
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&serde_json::json!({
            "user": "e2e-user",
            "conversation": "conv-s3t4-disable",
            "text": "hello before disable",
            "idempotency_key": format!("s3t4-disable-turn-before-{pid}")
        }))
        .timeout(Duration::from_secs(60))
        .send()
        .context("POST /message (before disable) failed")?;
    assert!(
        before.status().is_success(),
        "channel-http returned {}",
        before.status()
    );
    let before_body = before.text().context("reading before-disable SSE body")?;
    let before_events = parse_sse_events(&before_body);
    let before_done = before_events
        .last()
        .unwrap_or_else(|| panic!("no SSE events at all before disable: {before_body}"));
    let before_text = before_done["text"].as_str().unwrap_or_default();
    assert_eq!(
        before_text, "echo: hello before disable",
        "the fixture user must get a real reply before it is ever disabled: {before_events:#?}"
    );

    // Disable via the CLI.
    let (ok, _out, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &[
            "user",
            "disable",
            &fixture_username,
            "--token",
            &admin_token,
        ],
        None,
    )?;
    if !ok {
        bail!("kubeclaw-admin user disable failed: {stderr}");
    }

    // The assertion under test: the next turn is refused, not permitted,
    // and gets no reply from the model. Exact wire text (`crates/
    // coordinator/src/turn/mod.rs`'s `PrincipalDisabled`, sharing
    // `quota::ANONYMOUS_DENIED_MESSAGE`'s wording), same rendering
    // `registry_authz_dod.rs`'s Step 7 already proves for the anonymous
    // fail-closed case: `WireError { code: "turn_error", message: "not
    // permitted: this identity has no access on this channel" }`, rendered
    // into the SSE `text` field verbatim via `{error:?}`.
    let after_disable = client
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&serde_json::json!({
            "user": "e2e-user",
            "conversation": "conv-s3t4-disable",
            "text": "hello while disabled",
            "idempotency_key": format!("s3t4-disable-turn-during-{pid}")
        }))
        .timeout(Duration::from_secs(60))
        .send()
        .context("POST /message (while disabled) failed")?;
    assert!(
        after_disable.status().is_success(),
        "channel-http returned {}",
        after_disable.status()
    );
    let after_disable_body = after_disable
        .text()
        .context("reading while-disabled SSE body")?;
    let after_disable_events = parse_sse_events(&after_disable_body);
    let after_disable_done = after_disable_events
        .last()
        .unwrap_or_else(|| panic!("no SSE events at all while disabled: {after_disable_body}"));
    let after_disable_text = after_disable_done["text"].as_str().unwrap_or_default();
    assert!(
        after_disable_text.contains("turn_error")
            && after_disable_text.contains("not permitted")
            && after_disable_text.contains("no access"),
        "a disabled principal's turn must be refused with the exact not-permitted wire text: \
         {after_disable_text:?}"
    );
    assert!(
        !after_disable_text.starts_with("echo:"),
        "a disabled principal's turn must never get a real reply from the model: \
         {after_disable_text:?}"
    );

    // Enable via the CLI.
    let (ok, _out, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &["user", "enable", &fixture_username, "--token", &admin_token],
        None,
    )?;
    if !ok {
        bail!("kubeclaw-admin user enable failed: {stderr}");
    }

    // Positive control (after): re-enabled, the NEXT turn gets a real
    // reply again.
    let after_enable = client
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&serde_json::json!({
            "user": "e2e-user",
            "conversation": "conv-s3t4-disable",
            "text": "hello after enable",
            "idempotency_key": format!("s3t4-disable-turn-after-{pid}")
        }))
        .timeout(Duration::from_secs(60))
        .send()
        .context("POST /message (after enable) failed")?;
    assert!(
        after_enable.status().is_success(),
        "channel-http returned {}",
        after_enable.status()
    );
    let after_enable_body = after_enable
        .text()
        .context("reading after-enable SSE body")?;
    let after_enable_events = parse_sse_events(&after_enable_body);
    let after_enable_done = after_enable_events
        .last()
        .unwrap_or_else(|| panic!("no SSE events at all after enable: {after_enable_body}"));
    let after_enable_text = after_enable_done["text"].as_str().unwrap_or_default();
    assert_eq!(
        after_enable_text, "echo: hello after enable",
        "a re-enabled principal's next turn must get a real reply from the model: \
         {after_enable_events:#?}"
    );

    Ok(())
}
