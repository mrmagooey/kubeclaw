// e2e/tests/unverified_ceiling.rs
//
// D4 (docs/specs/2026-09-29-v2-unverified-ceiling.md, U8c): the dedicated
// proof that the restricted ceiling actually gates a real turn. Spec §3
// E2E, bullet 1 is explicit: "registers its own unverified channel-http
// instance through the admin API (not the fixture widening)" -- so, unlike
// every other e2e suite in this directory, this test does NOT call
// `seed_e2e_fixture` (fix round 1: the first version of this file did, and
// spec review correctly flagged that as bypassing the very authz surface
// U8 is supposed to exercise -- `seed_e2e_fixture`'s own doc comment says
// outright that it "bypasses the coordinator's own authz path"). Every
// write below -- channel type, channel instance, tools, role, user,
// bindings, identity link -- goes through the real `kubeclaw-admin`
// CLI/HTTP surface, mirroring `registry_authz_dod.rs`'s own
// no-fixture-at-all registration pattern.
//
// Two pid-unique tools are registered and granted through the SAME role,
// bound both to the test's own user and to the channel instance's own
// ceiling (mirroring how `seed-e2e-fixture`'s `grant_resource` binds one
// role to both subject kinds at once) -- so both tools are equally visible
// to the user's own permissions and the channel's own ceiling. Only
// `tool_a` is then explicitly widened into the GLOBAL `unverified-ceiling`
// role (an explicit, commented operator step, the same shape as
// `registry_authz_dod.rs`'s own U8(b) widening) before the positive
// dispatch check; `tool_b` is left un-widened as the negative control,
// then widened via `kubeclaw-admin` as the positive control proving an
// operator can turn it on. Both widenings are removed again by the
// `Cleanup` Drop guard (best-effort, panic-safe), so this test's own
// pid-unique names never accumulate in the shared, long-lived
// `unverified-ceiling` role across runs (U8c's accepted-risk framing:
// accumulation is harmless for names nothing else ever grants, but there is
// no reason to leave clutter behind when cleanup is cheap).
//
// What still can't go through the admin API, and why: `kubeclaw-admin` has
// no `user delete` subcommand (grep confirms -- only `create`/
// `set-password`/`disable`/`enable`), so the user row this test creates is
// never deleted, exactly like `registry_authz_dod.rs`'s own `dod-alice` is
// never deleted by ITS Cleanup either (only role/binding/identity, which
// cascade). Unlike `dod-alice`, this test's username is pid-unique, so the
// leftover row can never collide with a later run -- harmless clutter, not
// worked around with a raw SQL DELETE that would dodge the "through the
// admin API" instruction for no real gain.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh`; shares the live
// cluster with every other suite, same reasoning as turn.rs's own header.
mod support;

use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result};
use kubeclaw_broker::KeyRing;

use support::*;

/// Synthetic-but-well-formed digest, same literal `registry_authz_dod.rs`
/// uses for its own channel type image: never pulled by Kubernetes for a
/// verification=none adapter run out-of-cluster (`channel_http_binary()`
/// below builds and runs it locally).
const CHANNEL_IMAGE_DIGEST: &str =
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn broker_and_coordinator() -> &'static KeyRing {
    static KEYRING: OnceLock<KeyRing> = OnceLock::new();
    KEYRING.get_or_init(|| {
        bring_up_broker_and_coordinator()
            .expect("failed to seed the shared signing key and bring up broker + coordinator")
    })
}

fn write_json_file(name: &str, body: &serde_json::Value) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-unverified-ceiling-{name}-{}.json",
        std::process::id()
    ));
    std::fs::write(&path, serde_json::to_vec(body).expect("serialise")).expect("write json file");
    path
}

fn write_credential_file(name: &str, credential: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-unverified-ceiling-credential-{name}-{}",
        std::process::id()
    ));
    std::fs::write(&path, credential).expect("write channel credential to temp file");
    path
}

/// Read-modify-write against the GLOBAL `unverified-ceiling` role, through
/// the real admin API/CLI -- `role put` REPLACES a role's entire permission
/// set (desired state, not incremental), and this role is shared with every
/// other e2e/integration test's own accumulated widenings (U8c), so this
/// never overwrites, only adds (`add`) or removes (`remove`) the specific
/// `tool:<name>` resources this test owns. Used both mid-test (widening)
/// and from `Cleanup::drop` (best-effort removal, so a failure here must
/// never mask a real assertion failure or panic) -- callers that need to
/// know whether the round trip itself succeeded check the returned `bool`;
/// `Cleanup::drop` discards it.
///
/// This GET-then-PUT round trip is not atomic across callers: two processes
/// racing it against the same global role can lose one side's update. It
/// relies on the e2e suite running serially (`--test-threads=1`, binaries
/// invoked one at a time, never nextest) -- running e2e tests in parallel
/// would reintroduce that lost-update race as flakes here and in
/// `registry_authz_dod.rs`'s own widening block.
fn set_unverified_ceiling(
    admin_binary: &std::path::Path,
    admin_addr: &str,
    token: &str,
    add: &[&str],
    remove: &[&str],
) -> Result<bool> {
    let (ok, current_json, _stderr) = run_admin_cli(
        admin_binary,
        admin_addr,
        &["role", "get", "unverified-ceiling", "--token", token],
        None,
    )?;
    if !ok {
        return Ok(false);
    }
    let mut permissions: Vec<serde_json::Value> =
        serde_json::from_str::<serde_json::Value>(&current_json)
            .context("parsing unverified-ceiling's current permissions")?["permissions"]
            .as_array()
            .cloned()
            .unwrap_or_default();
    let remove_resources: Vec<String> = remove.iter().map(|r| format!("tool:{r}")).collect();
    permissions.retain(|p| {
        !(p["verb"] == "invoke" && remove_resources.iter().any(|r| p["resource"] == *r))
    });
    for name in add {
        let resource = format!("tool:{name}");
        let already = permissions
            .iter()
            .any(|p| p["verb"] == "invoke" && p["resource"] == resource);
        if !already {
            permissions.push(serde_json::json!({"verb": "invoke", "resource": resource}));
        }
    }
    let path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-unverified-ceiling-widen-{}.json",
        std::process::id()
    ));
    std::fs::write(
        &path,
        serde_json::json!({"permissions": permissions}).to_string(),
    )
    .context("writing the unverified-ceiling permission file")?;
    let (ok, _out, _stderr) = run_admin_cli(
        admin_binary,
        admin_addr,
        &[
            "role",
            "put",
            "unverified-ceiling",
            "--file",
            path.to_str().unwrap(),
            "--token",
            token,
        ],
        None,
    )?;
    let _ = std::fs::remove_file(&path);
    Ok(ok)
}

/// Best-effort teardown, built as a Drop guard (rather than cleanup calls
/// only at the end of the happy path) so it fires on a panic partway
/// through too -- same reasoning as `registry_authz_dod.rs`'s own
/// `Cleanup`. Every op inside `drop` is a `let _ =`. All names here are
/// pid-unique (this run's process id embedded in every one), so this can
/// never collide with another suite's or another run's fixture rows.
struct Cleanup {
    admin_binary: std::path::PathBuf,
    admin_addr: String,
    token: String,
    channel_type: String,
    channel_instance_id: String,
    ceiling_role: String,
    /// Forgejo #5: the per-instance `ceiling_role` override role.
    override_role: String,
    username: String,
    tool_a: String,
    tool_b: String,
    files: Vec<std::path::PathBuf>,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        // U8(c): remove exactly this run's own widenings from the GLOBAL
        // unverified-ceiling role again, so neither tool name is left
        // behind for a later test/run to inherit. Best-effort: a failure
        // here must never mask the real test failure.
        let _ = set_unverified_ceiling(
            &self.admin_binary,
            &self.admin_addr,
            &self.token,
            &[],
            &[&self.tool_a, &self.tool_b],
        );
        let _ = run_admin_cli(
            &self.admin_binary,
            &self.admin_addr,
            &[
                "binding",
                "delete",
                "--role",
                &self.ceiling_role,
                "--subject-kind",
                "user",
                "--subject",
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
                &self.ceiling_role,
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
            &[
                "unlink-identity",
                "--provider",
                &format!("channel:{}", self.channel_instance_id),
                "--subject",
                "e2e-user",
                "--token",
                &self.token,
            ],
            None,
        );
        let _ = run_admin_cli(
            &self.admin_binary,
            &self.admin_addr,
            &["role", "delete", &self.ceiling_role, "--token", &self.token],
            None,
        );
        for tool_name in [&self.tool_a, &self.tool_b] {
            let _ = run_admin_cli(
                &self.admin_binary,
                &self.admin_addr,
                &[
                    "registry",
                    "delete",
                    "tool",
                    "--name",
                    tool_name,
                    "--token",
                    &self.token,
                ],
                None,
            );
        }
        let _ = run_admin_cli(
            &self.admin_binary,
            &self.admin_addr,
            &[
                "channel-instance",
                "delete",
                &self.channel_instance_id,
                "--token",
                &self.token,
            ],
            None,
        );
        let _ = run_admin_cli(
            &self.admin_binary,
            &self.admin_addr,
            &[
                "registry",
                "delete",
                "channel",
                "--name",
                &self.channel_type,
                "--token",
                &self.token,
            ],
            None,
        );
        // The override role is deletable only once no instance names it
        // (FK RESTRICT) -- i.e. after the instance delete above.
        let _ = run_admin_cli(
            &self.admin_binary,
            &self.admin_addr,
            &[
                "role",
                "delete",
                &self.override_role,
                "--token",
                &self.token,
            ],
            None,
        );
        // No `user delete` CLI subcommand exists (see this file's own
        // header) -- the user row is intentionally left behind, harmless
        // because `self.username` is pid-unique.
        for file in &self.files {
            let _ = std::fs::remove_file(file);
        }
    }
}

#[test]
fn a_second_tool_stays_invisible_under_unverified_ceiling_until_explicitly_widened() -> Result<()> {
    let _ring = broker_and_coordinator();
    let pid = std::process::id();

    let channel_type = format!("d4-ceiling-type-{pid}");
    let channel_instance_id = format!("d4-ceiling-http-{pid}");
    let tool_a = format!("d4_tool_a_{pid}");
    let tool_b = format!("d4_tool_b_{pid}");
    let ceiling_role = format!("d4-ceiling-role-{pid}");
    let username = format!("d4-ceiling-user-{pid}");
    let override_role = format!("d4-override-cap-{pid}");

    let admin_pf = PortForward::start("coordinator", 9002)?;
    let admin_addr = format!("http://127.0.0.1:{}", admin_pf.local_port);
    let admin_binary = admin_cli_binary()?;

    let pg_pf = PortForward::start("postgres", 5432)?;
    let database_url = format!(
        "postgres://kubeclaw:kubeclaw-e2e-password@127.0.0.1:{}/kubeclaw",
        pg_pf.local_port
    );

    // Idempotent re-run: the admin ACCOUNT this suite seeds for itself is a
    // fixed name (unlike everything else in this test, which is
    // pid-unique) -- `kubeclaw-store seed` fails outright if it already
    // exists (its own doc comment: "re-seeding never silently resets an
    // existing admin's password"), same reasoning as
    // `registry_authz_dod.rs`'s own pre-delete of `e2e-dod-admin`.
    psql_scalar(r#"DELETE FROM "user" WHERE username = 'e2e-d4-admin'"#)?;
    seed_local_admin(&database_url, "e2e-d4-admin", "d4-correct-horse-battery")
        .context("seeding the local admin via kubeclaw-store seed")?;

    let (ok, token, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &["login", "--username", "e2e-d4-admin", "--password-stdin"],
        Some("d4-correct-horse-battery\n"),
    )?;
    assert!(ok, "login must succeed, stderr: {stderr}");

    let mut cleanup = Cleanup {
        admin_binary: admin_binary.clone(),
        admin_addr: admin_addr.clone(),
        token: token.clone(),
        channel_type: channel_type.clone(),
        channel_instance_id: channel_instance_id.clone(),
        ceiling_role: ceiling_role.clone(),
        override_role: override_role.clone(),
        username: username.clone(),
        tool_a: tool_a.clone(),
        tool_b: tool_b.clone(),
        files: Vec::new(),
    };

    // Step 1: register the channel type (verification: none, the whole
    // point of this test) and a channel instance of it -- through the real
    // admin API, no fixture.
    let channel_type_file = write_json_file(
        "channel-type",
        &serde_json::json!({
            "type": channel_type,
            "image": format!("registry.example/kubeclaw-channel-http-d4@sha256:{CHANNEL_IMAGE_DIGEST}"),
            "credential_mode": "brokered",
            "verification": "none",
            "allowed_entries": [],
            "features": {"streaming": false, "attachments": false, "threads": false, "reactions": false, "max_message_bytes": 65536}
        }),
    );
    cleanup.files.push(channel_type_file.clone());
    let (ok, _out, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &[
            "registry",
            "put",
            "channel",
            "--file",
            channel_type_file.to_str().unwrap(),
            "--token",
            &token,
        ],
        None,
    )?;
    assert!(
        ok,
        "registering the channel type must succeed, stderr: {stderr}"
    );

    let instance_file = write_json_file(
        "instance",
        &serde_json::json!({"id": channel_instance_id, "type": channel_type, "config": {}}),
    );
    cleanup.files.push(instance_file.clone());
    let (ok, out, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &[
            "channel-instance",
            "put",
            "--file",
            instance_file.to_str().unwrap(),
            "--token",
            &token,
        ],
        None,
    )?;
    assert!(ok, "PUT channel-instance must succeed, stderr: {stderr}");
    let credential = out.trim().to_string();
    assert_eq!(
        credential.len(),
        64,
        "minted credential must be 64 hex chars: {out:?}"
    );

    // Step 2: register both tools -- real, digest-pinned, runnable (the
    // same registry-addon image every other real-admin-API e2e test uses),
    // through the admin API.
    let tool_image =
        resolve_registry_digest_ref("e2e").context("resolving the registry-addon digest ref")?;
    for tool_name in [&tool_a, &tool_b] {
        let tool_file = write_json_file(
            tool_name,
            &serde_json::json!({
                "name": tool_name, "image": tool_image, "description": "d4 ceiling probe",
                "args_json_schema": {"type": "object"}, "credentials": ["echo-passthrough"],
                "resources": {}, "timeout_seconds": 30, "needs_workspace": false
            }),
        );
        cleanup.files.push(tool_file.clone());
        let (ok, _out, stderr) = run_admin_cli(
            &admin_binary,
            &admin_addr,
            &[
                "registry",
                "put",
                "tool",
                "--file",
                tool_file.to_str().unwrap(),
                "--token",
                &token,
            ],
            None,
        )?;
        assert!(ok, "registering {tool_name} must succeed, stderr: {stderr}");
    }

    // Step 3: ONE role granting invoke on both tools, bound to both the
    // test's own user (its grant) and the channel instance (its ceiling) --
    // mirrors how `seed-e2e-fixture`'s own `grant_resource` binds a single
    // role to both subject kinds. Both tools start EQUALLY visible to the
    // user's own permissions and the channel's own ceiling; only
    // `unverified-ceiling` (widened below, per tool, one at a time) decides
    // which one a turn can actually reach.
    let ceiling_role_file = write_json_file(
        "ceiling-role",
        &serde_json::json!({"permissions": [
            {"verb": "invoke", "resource": format!("tool:{tool_a}")},
            {"verb": "invoke", "resource": format!("tool:{tool_b}")},
            {"verb": "invoke", "resource": "credential:echo-passthrough"}
        ]}),
    );
    cleanup.files.push(ceiling_role_file.clone());
    let (ok, _out, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &[
            "role",
            "put",
            &ceiling_role,
            "--file",
            ceiling_role_file.to_str().unwrap(),
            "--token",
            &token,
        ],
        None,
    )?;
    assert!(ok, "put {ceiling_role} must succeed, stderr: {stderr}");

    let (ok, _out, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &["user", "create", "--username", &username, "--token", &token],
        None,
    )?;
    assert!(ok, "create user {username} must succeed, stderr: {stderr}");

    let (ok, _out, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &[
            "binding",
            "create",
            "--role",
            &ceiling_role,
            "--subject-kind",
            "user",
            "--subject",
            &username,
            "--token",
            &token,
        ],
        None,
    )?;
    assert!(
        ok,
        "bind {ceiling_role} -> {username} must succeed, stderr: {stderr}"
    );

    // Bind the SAME role as the channel's own ceiling. At this point
    // NEITHER tool is in unverified-ceiling yet, so U5's write-time warning
    // (POST /admin/bindings, printed by the CLI) must name both -- the
    // bonus, end-to-end proof that U5 and U2 agree about what's capped.
    let (ok, bind_out, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &[
            "binding",
            "create",
            "--role",
            &ceiling_role,
            "--subject-kind",
            "channel_instance",
            "--subject",
            &channel_instance_id,
            "--token",
            &token,
        ],
        None,
    )?;
    assert!(
        ok,
        "bind {ceiling_role} -> {channel_instance_id} must succeed, stderr: {stderr}"
    );
    assert!(
        bind_out.contains(&format!("invoke tool:{tool_b}")),
        "U5: binding an unverified channel's ceiling role must warn about every capped \
         permission -- expected a warning naming tool:{tool_b}, got: {bind_out:?}"
    );

    let (ok, _out, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &[
            "link-identity",
            "--provider",
            &format!("channel:{channel_instance_id}"),
            "--subject",
            "e2e-user",
            "--username",
            &username,
            "--token",
            &token,
        ],
        None,
    )?;
    assert!(
        ok,
        "link identity e2e-user -> {username} must succeed, stderr: {stderr}"
    );

    // U8(b)-style explicit, commented operator widening for tool_a: an
    // unverified channel's ceiling ships capped to EMPTY (migration 0023),
    // so even a tool this test wants to prove dispatches at all must be
    // deliberately let in first -- same operator action
    // `registry_authz_dod.rs` takes for `dod_probe`.
    let widened = set_unverified_ceiling(&admin_binary, &admin_addr, &token, &[&tool_a], &[])?;
    assert!(
        widened,
        "widening unverified-ceiling for {tool_a} must succeed"
    );

    let credential_file = write_credential_file("d4", &credential);
    cleanup.files.push(credential_file.clone());
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter = ChannelHttpProcess::start_with_env(
        &binary,
        &coordinator_addr,
        &channel_instance_id,
        &credential_file,
        &[("KUBECLAW_CHANNEL_TYPE", &channel_type)],
    )?;

    let client = reqwest::blocking::Client::new();

    // tool_a: explicitly widened into unverified-ceiling above -- must
    // dispatch.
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
        "tool_a is explicitly widened into unverified-ceiling and must dispatch: {text_a:?}"
    );

    // tool_b: bound to the channel's ceiling and the user's own role
    // identically to tool_a, but NEVER added to unverified-ceiling yet --
    // must be invisible. Non-vacuous: tool_b is a real, registered,
    // bound tool, so its invisibility is attributable only to the
    // unverified-ceiling cap.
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
    let widened = set_unverified_ceiling(&admin_binary, &admin_addr, &token, &[&tool_b], &[])?;
    assert!(
        widened,
        "widening unverified-ceiling for {tool_b} must succeed"
    );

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

    // Forgejo #5: a per-instance `ceiling_role` override replaces the
    // install-wide cap for THIS instance. At this point BOTH tools are
    // widened into the global unverified-ceiling, so both dispatch. Point
    // the instance at a role that allows only tool_a: tool_b must become
    // invisible again (attributable only to the override, since the global
    // cap still lists it), and tool_a must still dispatch.
    let override_role_file = write_json_file(
        "override-role",
        &serde_json::json!({"permissions": [
            {"verb": "invoke", "resource": format!("tool:{tool_a}")},
            {"verb": "invoke", "resource": "credential:echo-passthrough"}
        ]}),
    );
    cleanup.files.push(override_role_file.clone());
    let (ok, _out, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &[
            "role",
            "put",
            &override_role,
            "--file",
            override_role_file.to_str().unwrap(),
            "--token",
            &token,
        ],
        None,
    )?;
    assert!(ok, "put {override_role} must succeed, stderr: {stderr}");

    let set_override = |role: Option<&str>| -> Result<()> {
        let mut body =
            serde_json::json!({"id": channel_instance_id, "type": channel_type, "config": {}});
        if let Some(role) = role {
            body["ceiling_role"] = serde_json::json!(role);
        }
        let file = write_json_file("instance-override", &body);
        let (ok, _out, stderr) = run_admin_cli(
            &admin_binary,
            &admin_addr,
            &[
                "channel-instance",
                "put",
                "--file",
                file.to_str().unwrap(),
                "--token",
                &token,
            ],
            None,
        )?;
        let _ = std::fs::remove_file(&file);
        assert!(
            ok,
            "PUT channel-instance ceiling_role must succeed, stderr: {stderr}"
        );
        Ok(())
    };
    let say = |conv: &str, key: &str, tool: &str| -> Result<String> {
        let resp = client
            .post(format!("http://{}/message", adapter.http_addr))
            .json(&serde_json::json!({
                "user": "e2e-user", "conversation": conv,
                "text": format!("CALL_TOOL:{tool}:{{\"path\":\"/get\"}}"),
                "idempotency_key": key
            }))
            .timeout(Duration::from_secs(60))
            .send()
            .context("POST /message (override) failed")?;
        assert!(resp.status().is_success());
        let body = resp.text().context("reading SSE body (override)")?;
        Ok(parse_sse_events(&body)
            .last()
            .expect("no SSE events at all (override)")["text"]
            .as_str()
            .unwrap_or_default()
            .to_string())
    };

    set_override(Some(&override_role))?;
    let text_o_b = say("conv-d4-o-b", "d4-turn-o-b", &tool_b)?;
    assert!(
        text_o_b.contains("unknown tool") && text_o_b.contains(&tool_b),
        "tool_b must be invisible under the per-instance ceiling_role override: {text_o_b:?}"
    );
    let text_o_a = say("conv-d4-o-a", "d4-turn-o-a", &tool_a)?;
    assert!(
        text_o_a.contains("tool result received:"),
        "tool_a is allowed by the override role and must dispatch: {text_o_a:?}"
    );
    // Clearing the override falls back to the install-wide cap, where
    // tool_b is widened again.
    set_override(None)?;
    let text_o_b2 = say("conv-d4-o-b2", "d4-turn-o-b2", &tool_b)?;
    assert!(
        text_o_b2.contains("tool result received:"),
        "with the override cleared tool_b must dispatch under the install-wide cap: {text_o_b2:?}"
    );

    // U8(c): idempotent cleanup of BOTH this run's widenings (tool_a and
    // tool_b), plus every admin-created row and temp file, happens in
    // `Cleanup::drop` when `cleanup` goes out of scope at the end of this
    // function -- panic-safe, unlike an explicit call reachable only at the
    // tail of the happy path.
    Ok(())
}
