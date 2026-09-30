// e2e/tests/group_admin.rs
//
// S3-T2 (docs/PROJECT-STATE.md A22 "local group membership management",
// gap closure): local group administration driven end to end through the
// real CLI against a real deployed coordinator -- create a local group,
// bind a role granting a tool to it (and, separately, to the channel
// instance's own ceiling), add a test user to the group, prove the user's
// turn can now use the tool, remove the member, and prove the next turn
// cannot.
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
        bring_up_broker_and_coordinator()
            .expect("bring up the shared signing key, broker and coordinator")
    })
}

fn write_credential_file(name: &str, credential: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-group-admin-credential-{name}-{}",
        std::process::id()
    ));
    let mut f = std::fs::File::create(&path).expect("failed to create credential temp file");
    f.write_all(credential.as_bytes())
        .expect("failed to write channel credential to temp file");
    path
}

fn write_json_file(name: &str, body: &serde_json::Value) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-group-admin-{name}-{}.json",
        std::process::id()
    ));
    std::fs::write(&path, serde_json::to_vec(body).expect("serialise")).expect("write json file");
    path
}

/// Best-effort teardown for every row this test creates, on `Drop` so it
/// fires even if an assertion panics partway through (mirrors
/// `registry_authz_dod.rs`'s `Cleanup` guard). Every field name is suffixed
/// with `std::process::id()` at the call site, so two runs (including a
/// re-run after a prior abort) never collide -- this guard is a courtesy,
/// not the only thing standing between a failed run and a poisoned fixture.
struct Cleanup {
    admin_binary: std::path::PathBuf,
    admin_addr: String,
    token: String,
    role: String,
    group: String,
    username: String,
    channel_instance_id: String,
    files: Vec<std::path::PathBuf>,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = run_admin_cli(
            &self.admin_binary,
            &self.admin_addr,
            &[
                "group",
                "remove-member",
                "--group",
                &self.group,
                "--username",
                &self.username,
                "--token",
                &self.token,
            ],
            None,
        );
        let _ = run_admin_cli(
            &self.admin_binary,
            &self.admin_addr,
            &[
                "binding",
                "delete",
                "--role",
                &self.role,
                "--subject-kind",
                "group",
                "--subject",
                &self.group,
                "--token",
                &self.token,
            ],
            None,
        );
        let _ = run_admin_cli(
            &self.admin_binary,
            &self.admin_addr,
            &[
                "binding",
                "delete",
                "--role",
                &self.role,
                "--subject-kind",
                "channel_instance",
                "--subject",
                &self.channel_instance_id,
                "--token",
                &self.token,
            ],
            None,
        );
        let _ = run_admin_cli(
            &self.admin_binary,
            &self.admin_addr,
            &["group", "delete", &self.group, "--token", &self.token],
            None,
        );
        let _ = run_admin_cli(
            &self.admin_binary,
            &self.admin_addr,
            &["role", "delete", &self.role, "--token", &self.token],
            None,
        );
        for f in &self.files {
            let _ = std::fs::remove_file(f);
        }
    }
}

/// The property under test: a user gains the ability to invoke a tool by
/// being added to a group bound to a role that grants it, and loses that
/// ability again when removed -- proved through a real turn on each side,
/// not just an `effective_grants` check (that's the coordinator-level unit/
/// integration test's job; this is the DoD-shaped end-to-end proof).
#[test]
fn group_membership_via_the_cli_gates_a_tool_invocation_end_to_end() -> Result<()> {
    let _ring = broker_and_coordinator();
    let pid = std::process::id();

    let channel_instance_id = format!("group-e2e-http-{pid}");
    let principal_username = format!("group-e2e-user-{pid}");
    let role_name = format!("group-e2e-role-{pid}");
    let group_name = format!("group-e2e-group-{pid}");

    // Register the tool, the channel instance and the principal, but grant
    // NOTHING (`grant_tools: &[]`) -- unlike `turn.rs`'s identical fixture
    // call with a non-empty `grant_tools`, which would grant the tool to
    // BOTH the principal and the channel's ceiling directly and leave
    // nothing for group membership to gate. The channel's ceiling is
    // granted separately below, through `binding create`, so only the
    // PRINCIPAL's own half of the grant is left to come from the group.
    let credential = seed_e2e_fixture(
        &channel_instance_id,
        &principal_username,
        &[],
        &[("http_get", "tool-http-get:e2e", "echo-passthrough")],
    )?;
    let credential_file = write_credential_file("main", &credential);

    // -- admin session --
    let admin_username = format!("group-e2e-admin-{pid}");
    let admin_password = "correct-horse-battery-group-e2e";
    let pg_pf = PortForward::start("postgres", 5432)?;
    let database_url = format!(
        "postgres://kubeclaw:kubeclaw-e2e-password@127.0.0.1:{}/kubeclaw",
        pg_pf.local_port
    );
    seed_local_admin(&database_url, &admin_username, admin_password)
        .context("seeding the local admin used to drive kubeclaw-admin group")?;

    let admin_pf = PortForward::start("coordinator", 9002)?;
    let admin_addr = format!("http://127.0.0.1:{}", admin_pf.local_port);
    let admin_binary = admin_cli_binary()?;

    let (ok, admin_token, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &[
            "login",
            "--username",
            &admin_username,
            "--password-stdin",
        ],
        Some(&format!("{admin_password}\n")),
    )?;
    if !ok {
        bail!("kubeclaw-admin login failed: {stderr}");
    }

    let mut cleanup = Cleanup {
        admin_binary: admin_binary.clone(),
        admin_addr: admin_addr.clone(),
        token: admin_token.clone(),
        role: role_name.clone(),
        group: group_name.clone(),
        username: principal_username.clone(),
        channel_instance_id: channel_instance_id.clone(),
        files: vec![credential_file.clone()],
    };

    // Step 1: create the local group.
    let (ok, _out, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &["group", "create", &group_name, "--token", &admin_token],
        None,
    )?;
    if !ok {
        bail!("kubeclaw-admin group create failed: {stderr}");
    }

    // Step 2: a role granting invoke on the fixture tool.
    let role_file = write_json_file(
        "role",
        &serde_json::json!({"permissions": [
            {"verb": "invoke", "resource": "tool:http_get"}
        ]}),
    );
    cleanup.files.push(role_file.clone());
    let (ok, _out, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &[
            "role",
            "put",
            &role_name,
            "--file",
            role_file.to_str().unwrap(),
            "--token",
            &admin_token,
        ],
        None,
    )?;
    if !ok {
        bail!("kubeclaw-admin role put failed: {stderr}");
    }

    // Step 3: bind the role to the group (the principal's grant path) AND
    // to the channel instance (the ceiling -- without this, the group
    // membership alone still can't get through the ceiling intersection).
    let (ok, _out, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &[
            "binding",
            "create",
            "--role",
            &role_name,
            "--subject-kind",
            "group",
            "--subject",
            &group_name,
            "--token",
            &admin_token,
        ],
        None,
    )?;
    if !ok {
        bail!("kubeclaw-admin binding create (group) failed: {stderr}");
    }
    let (ok, _out, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &[
            "binding",
            "create",
            "--role",
            &role_name,
            "--subject-kind",
            "channel_instance",
            "--subject",
            &channel_instance_id,
            "--token",
            &admin_token,
        ],
        None,
    )?;
    if !ok {
        bail!("kubeclaw-admin binding create (channel_instance) failed: {stderr}");
    }

    // Step 4: add the test user to the group.
    let (ok, _out, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &[
            "group",
            "add-member",
            "--group",
            &group_name,
            "--username",
            &principal_username,
            "--token",
            &admin_token,
        ],
        None,
    )?;
    if !ok {
        bail!("kubeclaw-admin group add-member failed: {stderr}");
    }
    let (ok, members_out, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &["group", "members", &group_name, "--token", &admin_token],
        None,
    )?;
    if !ok {
        bail!("kubeclaw-admin group members failed: {stderr}");
    }
    assert!(
        members_out.contains(&principal_username) && members_out.contains("local"),
        "group members must show the user just added, with source 'local': {members_out}"
    );

    // Step 5: start channel-http and send a turn that calls the tool --
    // now allowed (the group grants the principal's half, the direct
    // channel_instance binding grants the ceiling half).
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

    let allowed = client
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&serde_json::json!({
            "user": "e2e-user",
            "conversation": "conv-group-e2e",
            "text": "CALL_TOOL:http_get:{\"path\":\"/get\"}",
            "idempotency_key": "group-e2e-turn-1"
        }))
        .timeout(Duration::from_secs(60))
        .send()
        .context("POST /message (first turn) failed")?;
    assert!(
        allowed.status().is_success(),
        "channel-http returned {}",
        allowed.status()
    );
    let allowed_body = allowed.text().context("reading first turn's SSE body")?;
    let allowed_events = parse_sse_events(&allowed_body);
    let allowed_done = allowed_events
        .last()
        .unwrap_or_else(|| panic!("no SSE events at all for the first turn: {allowed_body}"));
    let allowed_text = allowed_done["text"].as_str().unwrap_or_default();
    assert!(
        allowed_text.contains("tool result received"),
        "with the group membership in place, the turn must be able to call http_get: \
         {allowed_text:?}"
    );

    // Step 6: remove the member.
    let (ok, _out, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &[
            "group",
            "remove-member",
            "--group",
            &group_name,
            "--username",
            &principal_username,
            "--token",
            &admin_token,
        ],
        None,
    )?;
    if !ok {
        bail!("kubeclaw-admin group remove-member failed: {stderr}");
    }
    let (ok, members_after_out, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &["group", "members", &group_name, "--token", &admin_token],
        None,
    )?;
    if !ok {
        bail!("kubeclaw-admin group members (after remove) failed: {stderr}");
    }
    assert!(
        !members_after_out.contains(&principal_username),
        "the removed member must no longer be listed: {members_after_out}"
    );

    // Step 7: the next turn, same tool, same principal, must be refused --
    // http_get is no longer visible under the principal's OWN grants (only
    // the channel's ceiling still names it), reported the same way
    // `registry_authz_dod.rs`'s ceiling negative control observes: "unknown
    // tool", naming the tool, and (implicitly, since nothing was invoked)
    // no result to render.
    let refused = client
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&serde_json::json!({
            "user": "e2e-user",
            "conversation": "conv-group-e2e",
            "text": "CALL_TOOL:http_get:{\"path\":\"/get\"}",
            "idempotency_key": "group-e2e-turn-2"
        }))
        .timeout(Duration::from_secs(60))
        .send()
        .context("POST /message (second turn) failed")?;
    assert!(
        refused.status().is_success(),
        "channel-http returned {}",
        refused.status()
    );
    let refused_body = refused.text().context("reading second turn's SSE body")?;
    let refused_events = parse_sse_events(&refused_body);
    let refused_done = refused_events
        .last()
        .unwrap_or_else(|| panic!("no SSE events at all for the second turn: {refused_body}"));
    let refused_text = refused_done["text"].as_str().unwrap_or_default();
    assert!(
        refused_text.contains("unknown tool") && refused_text.contains("http_get"),
        "after removal from the group, http_get must be invisible to the principal's own turn: \
         {refused_text:?}"
    );

    drop(cleanup);
    Ok(())
}
