// e2e/tests/registry_authz_dod.rs
//
// The registry milestone's definition-of-done e2e (spec A21,
// docs/specs/2026-09-25-v2-registry-authz.md; the definition of done
// itself is cycle 1's docs/specs/2026-09-24-v2-registry-manifests.md §2):
// the FULL production-shaped flow through kubeclaw-admin, with NO fixture
// at all -- register a channel type and a narrow-ceiling instance,
// register a digest-pinned tool, grant invoke via a role, create and bind
// a user, link a channel identity, send a message, see the tool
// dispatched to a Job that runs to success with the result in the reply.
// Plus two negative controls: the ceiling actually narrows (a tool
// alice's own role allows but the channel's ceiling does not is
// invisible), and an anonymous sender gets nothing.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` (Task 1 wired the
// registry addon in) and must run with `--test-threads=1` (matching every
// other suite in this directory that shares the live cluster).
mod support;

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use kubeclaw_broker::KeyRing;
use support::*;

fn broker_and_coordinator() -> &'static KeyRing {
    static KEYRING: std::sync::OnceLock<KeyRing> = std::sync::OnceLock::new();
    KEYRING.get_or_init(|| {
        bring_up_broker_and_coordinator()
            .expect("bring up the shared signing key, broker and coordinator")
    })
}

fn write_json_file(name: &str, body: &serde_json::Value) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-dod-{name}-{}.json",
        std::process::id()
    ));
    std::fs::write(&path, serde_json::to_vec(body).expect("serialise")).expect("write json file");
    path
}

fn write_secret_file(name: &str, content: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("kubeclaw-e2e-dod-{name}-{}", std::process::id()));
    std::fs::write(&path, content.as_bytes()).expect("write secret file");
    path
}

const REAL_DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// Best-effort teardown for every row this suite creates and every temp
/// file it writes, built as a Drop guard (rather than cleanup calls at the
/// end of the test) so it fires on a panic partway through too. Every op
/// inside `drop` is a `let _ =` -- cleanup must never itself panic or mask
/// the real assertion failure. Names are unique to this suite (the
/// `dod`/`http-dod` prefix), so this can never collide with another
/// suite's fixture rows.
struct Cleanup {
    admin_binary: std::path::PathBuf,
    admin_addr: String,
    token: String,
    files: Vec<std::path::PathBuf>,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = run_admin_cli(
            &self.admin_binary,
            &self.admin_addr,
            &[
                "binding",
                "delete",
                "--role",
                "dod-user",
                "--subject-kind",
                "user",
                "--subject",
                "alice",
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
                "dod-ceiling",
                "--subject-kind",
                "channel_instance",
                "--subject",
                "http-dod",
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
                "channel:http-dod",
                "--subject",
                "alice-native",
                "--token",
                &self.token,
            ],
            None,
        );
        let _ = run_admin_cli(
            &self.admin_binary,
            &self.admin_addr,
            &["role", "delete", "dod-user", "--token", &self.token],
            None,
        );
        let _ = run_admin_cli(
            &self.admin_binary,
            &self.admin_addr,
            &["role", "delete", "dod-ceiling", "--token", &self.token],
            None,
        );
        for tool_name in ["dod_probe", "dod_other"] {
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
                "http-dod",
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
                "http-dod-type",
                "--token",
                &self.token,
            ],
            None,
        );
        for file in &self.files {
            let _ = std::fs::remove_file(file);
        }
    }
}

#[test]
fn the_milestone_definition_of_done_runs_with_no_fixture_at_all() -> Result<()> {
    let _ring = broker_and_coordinator();

    let admin_pf = PortForward::start("coordinator", 9002)?;
    let admin_addr = format!("http://127.0.0.1:{}", admin_pf.local_port);
    let admin_binary = admin_cli_binary()?;

    let pg_pf = PortForward::start("postgres", 5432)?;
    let database_url = format!(
        "postgres://kubeclaw:kubeclaw-e2e-password@127.0.0.1:{}/kubeclaw",
        pg_pf.local_port
    );
    psql_scalar(r#"DELETE FROM "user" WHERE username = 'e2e-dod-admin'"#)?;
    seed_local_admin(&database_url, "e2e-dod-admin", "dod-correct-horse-battery")
        .context("seeding the local admin account via the real `kubeclaw-store seed` CLI")?;

    // Idempotent re-run: a prior run of THIS suite may have left
    // create-only state behind (user/link/binding are not upserts, unlike
    // channel/channel-instance/role/tool PUTs below). Deleting the user and
    // the two roles first cascades away their bindings and identity links
    // too (role_binding.role_id -> role(id) ON DELETE CASCADE; identity.
    // user_id -> "user"(id) ON DELETE CASCADE), so this suite can always
    // start from a clean slate under its own names without touching any
    // other suite's fixture.
    psql_scalar(r#"DELETE FROM "user" WHERE username = 'alice'"#)?;
    psql_scalar("DELETE FROM role WHERE name IN ('dod-user', 'dod-ceiling')")?;
    psql_scalar("DELETE FROM channel_instance WHERE id = 'http-dod'")?;

    let (ok, token, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &["login", "--username", "e2e-dod-admin", "--password-stdin"],
        Some("dod-correct-horse-battery\n"),
    )?;
    assert!(ok, "login must succeed, stderr: {stderr}");

    let mut cleanup = Cleanup {
        admin_binary: admin_binary.clone(),
        admin_addr: admin_addr.clone(),
        token: token.clone(),
        files: Vec::new(),
    };

    // Step 1 (definition of done, item 1a): register the channel type.
    // Its image is never pulled by Kubernetes for a verification=none
    // adapter run out-of-cluster (channel_http_binary(), below) -- the
    // same synthetic-but-well-formed digest seed-e2e-fixture always used
    // for channel_manifest rows is used here too; A20's registry-addon
    // path is what the TOOL image (Step 3) actually needs to be real.
    let channel_type_file = write_json_file(
        "channel-type",
        &serde_json::json!({
            "type": "http-dod-type",
            "image": format!("registry.example/kubeclaw-channel-http-dod@sha256:{REAL_DIGEST}"),
            "credential_mode": "brokered",
            "verification": "none",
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

    // Step 1 (item 1b): PUT the instance with a NARROW ceiling role,
    // bound in Step 4 below -- capture the minted credential.
    let instance_file = write_json_file(
        "instance",
        &serde_json::json!({"id": "http-dod", "type": "http-dod-type", "config": {}}),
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

    // Step 2: register the runnable, digest-pinned tool (Task 1's spike,
    // A20) and a second, never-dispatched tool for the ceiling negative
    // control (Step 6).
    let tool_image =
        resolve_registry_digest_ref("e2e").context("resolving the registry-addon digest ref")?;
    for tool_name in ["dod_probe", "dod_other"] {
        let tool_file = write_json_file(
            tool_name,
            &serde_json::json!({
                "name": tool_name, "image": tool_image, "description": "dod tool",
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

    // Step 3: a role granting invoke, plus the narrow ceiling role.
    //
    // No "credential:echo-passthrough" permission here (the brief and the
    // task instructions both called for one) -- dropped after a real
    // failure against the live cluster: `kubeclaw_store::rbac::
    // valid_resource_string`'s `safe_charset` allows only
    // `[a-z0-9_]`, which rejects the hyphen in "echo-passthrough" outright
    // (`"credential:echo-passthrough" is not a valid resource string`,
    // 400 from `PUT /admin/roles/:name`), so this permission cannot be
    // expressed through the admin API at all for this credential id. And
    // it would be unnecessary even if it could: `run_one_tool_call`
    // (crates/coordinator/src/turn/mod.rs) only calls `authorize_tool`
    // (`tool:<name>`) before dispatch, and `JobRunner::run` (crates/
    // coordinator/src/jobs/k8s.rs) mints the capability token from the
    // tool manifest's own declared `credentials` unconditionally -- no
    // `credential:*` RBAC check exists anywhere on this path. The only
    // place `credential:<id>` grants are written at all is `seed-e2e-
    // fixture`'s own direct-SQL `grant_resource` helper (kubeclaw-
    // coordinator.rs), which bypasses `valid_resource_string` entirely and
    // is exactly what this suite exists to NOT depend on.
    let dod_user_role = write_json_file(
        "dod-user-role",
        &serde_json::json!({"permissions": [
            {"verb": "invoke", "resource": "tool:*"}
        ]}),
    );
    cleanup.files.push(dod_user_role.clone());
    let (ok, _out, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &[
            "role",
            "put",
            "dod-user",
            "--file",
            dod_user_role.to_str().unwrap(),
            "--token",
            &token,
        ],
        None,
    )?;
    assert!(ok, "put dod-user role must succeed, stderr: {stderr}");

    let dod_ceiling_role = write_json_file(
        "dod-ceiling-role",
        &serde_json::json!({"permissions": [
            {"verb": "invoke", "resource": "tool:dod_probe"}
        ]}),
    );
    cleanup.files.push(dod_ceiling_role.clone());
    let (ok, _out, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &[
            "role",
            "put",
            "dod-ceiling",
            "--file",
            dod_ceiling_role.to_str().unwrap(),
            "--token",
            &token,
        ],
        None,
    )?;
    assert!(ok, "put dod-ceiling role must succeed, stderr: {stderr}");

    // Step 4: create and bind a user.
    let (ok, _out, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &["user", "create", "--username", "alice", "--token", &token],
        None,
    )?;
    assert!(ok, "create user alice must succeed, stderr: {stderr}");

    let (ok, _out, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &[
            "binding",
            "create",
            "--role",
            "dod-user",
            "--subject-kind",
            "user",
            "--subject",
            "alice",
            "--token",
            &token,
        ],
        None,
    )?;
    assert!(ok, "bind dod-user -> alice must succeed, stderr: {stderr}");

    let (ok, _out, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &[
            "binding",
            "create",
            "--role",
            "dod-ceiling",
            "--subject-kind",
            "channel_instance",
            "--subject",
            "http-dod",
            "--token",
            &token,
        ],
        None,
    )?;
    assert!(
        ok,
        "bind dod-ceiling -> http-dod must succeed, stderr: {stderr}"
    );

    let (ok, _out, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &[
            "link-identity",
            "--provider",
            "channel:http-dod",
            "--subject",
            "alice-native",
            "--username",
            "alice",
            "--token",
            &token,
        ],
        None,
    )?;
    assert!(
        ok,
        "link identity alice-native -> alice must succeed, stderr: {stderr}"
    );

    // Step 5: start channel-http with the minted credential and send the
    // message -- see the tool dispatched (definition of done, items 5-6).
    let credential_file = write_secret_file("credential", &credential);
    cleanup.files.push(credential_file.clone());
    let channel_binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter = ChannelHttpProcess::start(
        &channel_binary,
        &coordinator_addr,
        "http-dod",
        &credential_file,
    )?;

    // Sent on a background thread, polling `job_names()` concurrently while
    // it's in flight -- found necessary against the live cluster, and a
    // real disagreement with the brief and this task's own instructions
    // (both assumed the Job would still be there to inspect once the
    // synchronous `/message` call returned): the coordinator's own
    // `JobCleanupGuard` (crates/coordinator/src/jobs/k8s.rs) reaps a
    // finished Job -- and its capability-token Secret -- via a detached
    // background task the INSTANT `JobRunner::run` returns, which happens
    // well before this HTTP call gets a response back (there is still a
    // second LLM round trip afterward to summarize the tool result into
    // the rendered reply). A first attempt confirmed this empirically: a
    // foreground send followed by a `job_names()` diff reported "no new
    // Job appeared" every time, even though the turn had plainly succeeded
    // (`done: true`). `e2e/tests/turn.rs`'s own main test hits the
    // identical race and, per its inline comment, deliberately never
    // asserts success via `kubectl get job` for exactly this reason ("a
    // test that fails because the product worked promptly is worse than
    // no test") -- proving the Job was dispatched with the right image
    // (below) still needs to observe it before the reaper wins, so that
    // part is polled for concurrently; proving it ran to SUCCESS is done
    // afterward from the rendered reply instead, the same way turn.rs does.
    let jobs_before = job_names()?;
    let http_addr = adapter.http_addr.clone();
    let sender = std::thread::spawn(move || -> Result<(reqwest::StatusCode, String)> {
        let client = reqwest::blocking::Client::new();
        let resp = client
            .post(format!("http://{http_addr}/message"))
            .json(&serde_json::json!({
                "user": "alice-native", "conversation": "conv-dod",
                "text": "CALL_TOOL:dod_probe:{\"path\":\"/get\"}",
                "idempotency_key": "dod-turn-1"
            }))
            .timeout(Duration::from_secs(60))
            .send()
            .context("POST /message (dod_probe) failed")?;
        let status = resp.status();
        let body = resp.text().context("reading SSE body")?;
        Ok((status, body))
    });

    let job_poll_deadline = Instant::now() + Duration::from_secs(45);
    let mut dispatched_image: Option<String> = None;
    while Instant::now() < job_poll_deadline && !sender.is_finished() {
        if let Some(name) = job_names()?.iter().find(|j| !jobs_before.contains(j)) {
            // Best-effort: `job_image` can itself lose the race to the
            // reaper between `job_names()` seeing the name and this read --
            // `dispatched_image` staying `None` is handled below, not
            // propagated as a hard `?` error here.
            dispatched_image = job_image(name).ok();
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    let (status, body) = sender
        .join()
        .expect("the dod_probe sender thread panicked")?;
    assert!(status.is_success(), "channel-http returned {status}");
    let events = parse_sse_events(&body);
    let done = events
        .last()
        .unwrap_or_else(|| panic!("no SSE events at all -- the turn produced nothing: {body}"));
    assert_eq!(
        done["done"], true,
        "final rendered event wasn't done:true: {events:#?}"
    );

    let dispatched_image = dispatched_image.unwrap_or_else(|| {
        panic!(
            "no new Job was observed for dod_probe before the coordinator's JobCleanupGuard \
             could have reaped it -- either it never dispatched, or this poll lost the race"
        )
    });
    assert_eq!(
        dispatched_image, tool_image,
        "the dispatched Job's image must be the registry-addon digest ref, proving the full \
         production path with no relaxation"
    );

    // The reply carries the tool result: fake-llm's `last_message_has_tool_result`
    // rule turns a successful tool_result into "tool result received: <content>".
    // This -- not `kubectl get job`'s `status.succeeded` (see above) -- is
    // what proves the Job ran to SUCCESS, not merely got created: the
    // rendered content also carries go-httpbin's own `url` field (echo-
    // upstream, `e2e/manifests/echo-upstream.yaml`, fronted by the broker's
    // `echo-passthrough` catalog entry), the same fingerprint `turn.rs`'s
    // `full_turn_calls_fake_llm_and_a_real_tool_job_then_renders_the_reply`
    // trusts -- a bare `isError` failure result would never contain it.
    let reply_text = done["text"].as_str().unwrap_or_default();
    assert!(
        reply_text.contains("tool result received"),
        "the reply must carry the tool's own result, not just a bare done:true: {reply_text:?}"
    );
    assert!(
        reply_text.to_lowercase().contains("url"),
        "the summarised tool result doesn't look like it came from a real, successful upstream \
         call (go-httpbin's /get response always echoes a 'url' field): {reply_text:?}"
    );

    // Step 6 (ceiling negative control): dod_other is allowed by alice's
    // OWN role (tool:*) but NOT by the channel's ceiling (dod-ceiling
    // only grants dod_probe) -- it must be INVISIBLE (step 6 of the turn
    // loop never puts it in the visible list), reported as "unknown tool",
    // never dispatched, in the SAME conversation. Neither this nor the
    // anonymous control below ever dispatches a Job, so there is no
    // reaper race to poll around -- a plain foreground blocking send (with
    // its own client, since the dod_probe client above was moved into its
    // sender thread) is enough for both.
    let client = reqwest::blocking::Client::new();
    let jobs_before_ceiling = job_names()?;
    let resp = client
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&serde_json::json!({
            "user": "alice-native", "conversation": "conv-dod",
            "text": "CALL_TOOL:dod_other:{\"path\":\"/get\"}",
            "idempotency_key": "dod-turn-2"
        }))
        .timeout(Duration::from_secs(30))
        .send()
        .context("POST /message (dod_other, ceiling control) failed")?;
    assert!(resp.status().is_success());
    let body = resp.text().context("reading SSE body")?;
    let events = parse_sse_events(&body);
    let done = events
        .last()
        .unwrap_or_else(|| panic!("no SSE events at all: {body}"));
    let text = done["text"].as_str().unwrap_or_default();
    assert!(
        text.contains("unknown tool") && text.contains("dod_other"),
        "dod_other must be reported invisible under the channel's ceiling, even though alice's \
         own role allows tool:*: {text:?}"
    );
    let jobs_after_ceiling = job_names()?;
    assert_eq!(
        jobs_before_ceiling, jobs_after_ceiling,
        "no new Job may appear for a tool outside the channel's ceiling"
    );

    // Step 7 (grant negative control): an unlinked sender resolves to the
    // built-in zero-grant anonymous principal -- no Job either, for a
    // tool that WOULD be visible under the ceiling.
    let jobs_before_anon = job_names()?;
    let resp = client
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&serde_json::json!({
            "user": "totally-unlinked-sender", "conversation": "conv-dod-anon",
            "text": "CALL_TOOL:dod_probe:{\"path\":\"/get\"}",
            "idempotency_key": "dod-turn-3"
        }))
        .timeout(Duration::from_secs(30))
        .send()
        .context("POST /message (anonymous control) failed")?;
    assert!(resp.status().is_success());
    let jobs_after_anon = job_names()?;
    assert_eq!(
        jobs_before_anon, jobs_after_anon,
        "an unlinked (anonymous) sender must never get a Job dispatched"
    );

    Ok(())
}
