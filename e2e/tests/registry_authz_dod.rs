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

use anyhow::{bail, Context, Result};
use kubeclaw_broker::KeyRing;
use support::*;

/// `crates/store/src/lib.rs::ANONYMOUS_PRINCIPAL` -- duplicated as a literal
/// rather than imported, same reasoning as matrix.rs's own copy of this
/// constant (this crate depends on `kubeclaw-broker` but not
/// `kubeclaw-store`).
const ANONYMOUS_PRINCIPAL: &str = "00000000-0000-0000-0000-000000000001";

fn broker_and_coordinator() -> &'static KeyRing {
    static KEYRING: std::sync::OnceLock<KeyRing> = std::sync::OnceLock::new();
    KEYRING.get_or_init(|| {
        adopt_or_bring_up().map(|(ring, _)| ring)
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
/// the real assertion failure. Names are unique to this suite (a `dod`
/// prefix throughout: user `dod-alice`, instance `dod-http`, roles
/// `dod-user`/`dod-ceiling`, tools `dod_probe`/`dod_other`), so this can
/// never collide with another suite's fixture rows.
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
                "dod-alice",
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
                "dod-http",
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
                "channel:dod-http",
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
                "dod-http",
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

/// Sends `body` to `POST {http_addr}/message` on a background thread while
/// polling `job_names()` concurrently for as long as the request is in
/// flight, plus a short grace period afterward, returning every Job name
/// observed that was not already in `jobs_before` -- paired with its image
/// AT THE MOMENT it was first seen (best-effort: `job_image` can itself
/// lose the race to the reaper between a name appearing in `job_names()`
/// and this read, so a `None` there is not itself a failure of this
/// function -- a caller that needs the image, like dod_probe's positive
/// control below, turns a `None` into its own hard failure).
///
/// Exists because the coordinator's own `JobCleanupGuard`
/// (crates/coordinator/src/jobs/k8s.rs) reaps a finished Job -- and its
/// capability-token Secret -- via a detached background task the INSTANT
/// `JobRunner::run` returns, well before this HTTP call ever gets a
/// response (there is still a second LLM round trip afterward to
/// summarize the tool result into the rendered reply). A `job_names()`
/// diff taken only before and after the response, as this suite's first
/// two live-cluster fix rounds each initially did, can therefore miss a
/// Job that was created AND reaped entirely inside that window --
/// invisible for the positive control (which failed loudly: "no new Job
/// appeared"), but silently WRONG for a negative control expecting no
/// Job, which would read "no new job" whether or not a regression had
/// actually dispatched and reaped one. Fix round 1's quality review caught
/// exactly that: Step 6/7's own foreground-diff checks were reading too
/// late to ever catch the regression they exist to catch, and Step 7 had
/// no other assertion backing it up at all -- a failed measurement that
/// silently reports a passing value.
///
/// Any `job_names()` error during the poll is propagated via `?`
/// immediately -- never read as "no jobs", which would make a real
/// cluster/kubectl problem indistinguishable from a genuinely clean run.
type JobSighting = (String, Option<String>);

fn send_and_watch_for_jobs(
    http_addr: &str,
    body: serde_json::Value,
    jobs_before: &[String],
) -> Result<(reqwest::StatusCode, String, Vec<JobSighting>)> {
    let http_addr = http_addr.to_string();
    let sender = std::thread::spawn(move || -> Result<(reqwest::StatusCode, String)> {
        let client = reqwest::blocking::Client::new();
        let resp = client
            .post(format!("http://{http_addr}/message"))
            .json(&body)
            .timeout(Duration::from_secs(60))
            .send()
            .context("POST /message failed")?;
        let status = resp.status();
        let text = resp.text().context("reading SSE body")?;
        Ok((status, text))
    });

    let mut seen: Vec<(String, Option<String>)> = Vec::new();
    // An overall safety ceiling well past the sender's own 60s HTTP
    // timeout, so this loop can never spin forever even if `sender`
    // somehow never reports finished.
    let overall_deadline = Instant::now() + Duration::from_secs(90);
    let mut grace_deadline: Option<Instant> = None;
    loop {
        for name in job_names()? {
            if !jobs_before.contains(&name) && !seen.iter().any(|(n, _)| n == &name) {
                let image = job_image(&name).ok();
                seen.push((name, image));
            }
        }
        if sender.is_finished() {
            // A short grace period past the response, not an immediate
            // break: a Job dispatched right as the reply is being
            // rendered must still get at least one more poll tick.
            let deadline =
                *grace_deadline.get_or_insert_with(|| Instant::now() + Duration::from_secs(3));
            if Instant::now() >= deadline {
                break;
            }
        }
        if Instant::now() >= overall_deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    // A thread panic keeps its own message (e2e/tests/registry.rs's own
    // pattern for its background sender), rather than the `.expect(...)`
    // wrapper this suite used before fix round 1, which would have
    // replaced a real panic message with a generic one.
    let (status, text) = match sender.join() {
        Ok(result) => result,
        Err(panic) => std::panic::resume_unwind(panic),
    }?;
    Ok((status, text, seen))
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
    seed_local_admin_if_missing(&database_url, "e2e-dod-admin", "dod-correct-horse-battery")
        .context("seeding the local admin account via the real `kubeclaw-store seed` CLI")?;

    // Idempotent re-run: a prior run of THIS suite may have left
    // create-only state behind (user/link/binding are not upserts, unlike
    // channel/channel-instance/role/tool PUTs below). Deleting the user and
    // the two roles first cascades away their bindings and identity links
    // too (role_binding.role_id -> role(id) ON DELETE CASCADE; identity.
    // user_id -> "user"(id) ON DELETE CASCADE), so this suite can always
    // start from a clean slate under its own names without touching any
    // other suite's fixture.
    // A fresh row is needed here: dod-alice is a test-created user (not the admin) whose
    // create-only link/bindings must start clean; the delete cascades them.
    psql_scalar(r#"DELETE FROM "user" WHERE username = 'dod-alice'"#)?;
    psql_scalar("DELETE FROM role WHERE name IN ('dod-user', 'dod-ceiling')")?;
    psql_scalar("DELETE FROM channel_instance WHERE id = 'dod-http'")?;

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

    // Step 1 (item 1b): PUT the instance with a NARROW ceiling role,
    // bound in Step 4 below -- capture the minted credential.
    let instance_file = write_json_file(
        "instance",
        &serde_json::json!({"id": "dod-http", "type": "http-dod-type", "config": {}}),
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
    // No role is bound to the instance yet (Step 4 binds one): the CLI must warn on stderr, keeping stdout the credential only.
    assert!(
        stderr.contains("warning: no role is bound to this channel instance"),
        "CLI must print the unbound-instance warning, stderr: {stderr}"
    );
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
    // Both roles also grant "credential:echo-passthrough" (A21's literal
    // wording). This used to be dropped: `kubeclaw_store::rbac::
    // valid_resource_string`'s `safe_charset` rejected the hyphen in
    // "echo-passthrough" outright (`"credential:echo-passthrough" is not a
    // valid resource string`, 400 from `PUT /admin/roles/:name`). The
    // validator now accepts `-` (923bafb), so the grant is restored here.
    // It changes no runtime behaviour: `run_one_tool_call` (crates/
    // coordinator/src/turn/mod.rs) only calls `authorize_tool`
    // (`tool:<name>`) before dispatch, and `JobRunner::run` (crates/
    // coordinator/src/jobs/k8s.rs) mints the capability token from the
    // tool manifest's own declared `credentials` unconditionally -- no
    // `credential:*` RBAC check exists anywhere on this path. Restoring it
    // proves the admin API now accepts a hyphenated resource string.
    let dod_user_role = write_json_file(
        "dod-user-role",
        &serde_json::json!({"permissions": [
            {"verb": "invoke", "resource": "tool:*"},
            {"verb": "invoke", "resource": "credential:echo-passthrough"}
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
            {"verb": "invoke", "resource": "tool:dod_probe"},
            {"verb": "invoke", "resource": "credential:echo-passthrough"}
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
        &[
            "user",
            "create",
            "--username",
            "dod-alice",
            "--token",
            &token,
        ],
        None,
    )?;
    assert!(ok, "create user dod-alice must succeed, stderr: {stderr}");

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
            "dod-alice",
            "--token",
            &token,
        ],
        None,
    )?;
    assert!(
        ok,
        "bind dod-user -> dod-alice must succeed, stderr: {stderr}"
    );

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
            "dod-http",
            "--token",
            &token,
        ],
        None,
    )?;
    assert!(
        ok,
        "bind dod-ceiling -> dod-http must succeed, stderr: {stderr}"
    );

    // U8(b) (docs/specs/2026-09-29-v2-unverified-ceiling.md): this test
    // registers its OWN verification: 'none' channel outside
    // seed-e2e-fixture (this file's own module doc: the whole point is
    // the real admin API, no fixture). D4's authorize()-time cap means
    // dod-http's ceiling is now ALSO intersected with role
    // unverified-ceiling's own permissions, which ships EMPTY (migration
    // 0023). Without widening it here, Step 5 below (dod_probe dispatch)
    // would fail exactly like the ceiling negative control in Step 6 is
    // SUPPOSED to for dod_other -- D4 would turn this test's own
    // POSITIVE assertion into a false negative.
    //
    // unverified-ceiling is a single GLOBAL role shared with every other
    // e2e/integration test's own widenings (U8c), and `role put`
    // REPLACES a role's entire permission set (desired state, not
    // incremental) -- so this reads the role's CURRENT permissions first
    // and unions in only the two this test needs, through the real admin
    // API, rather than overwriting whatever else may already be there.
    //
    // This GET-then-PUT round trip is not atomic across callers: two
    // processes racing it against the same global role can lose one
    // side's update. It relies on the e2e suite running serially
    // (`--test-threads=1`, binaries invoked one at a time, never
    // nextest) -- running e2e tests in parallel would reintroduce that
    // lost-update race as flakes here and in `unverified_ceiling.rs`'s
    // own `set_unverified_ceiling`.
    let (ok, current_json, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &["role", "get", "unverified-ceiling", "--token", &token],
        None,
    )?;
    assert!(ok, "get unverified-ceiling must succeed, stderr: {stderr}");
    let mut widened_permissions: Vec<serde_json::Value> =
        serde_json::from_str::<serde_json::Value>(&current_json)
            .context("parsing unverified-ceiling's current permissions")?["permissions"]
            .as_array()
            .cloned()
            .unwrap_or_default();
    for (verb, resource) in [
        ("invoke", "tool:dod_probe"),
        ("invoke", "credential:echo-passthrough"),
    ] {
        let already = widened_permissions
            .iter()
            .any(|p| p["verb"] == verb && p["resource"] == resource);
        if !already {
            widened_permissions.push(serde_json::json!({"verb": verb, "resource": resource}));
        }
    }
    let widen_file = write_json_file(
        "widen-unverified-ceiling",
        &serde_json::json!({"permissions": widened_permissions}),
    );
    cleanup.files.push(widen_file.clone());
    let (ok, _out, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &[
            "role",
            "put",
            "unverified-ceiling",
            "--file",
            widen_file.to_str().unwrap(),
            "--token",
            &token,
        ],
        None,
    )?;
    assert!(
        ok,
        "widening unverified-ceiling for dod-http (U8b) must succeed, stderr: {stderr}"
    );

    let (ok, _out, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &[
            "link-identity",
            "--provider",
            "channel:dod-http",
            "--subject",
            "alice-native",
            "--username",
            "dod-alice",
            "--token",
            &token,
        ],
        None,
    )?;
    assert!(
        ok,
        "link identity alice-native -> dod-alice must succeed, stderr: {stderr}"
    );

    // Step 5: start channel-http with the minted credential and send the
    // message -- see the tool dispatched (definition of done, items 5-6).
    let credential_file = write_secret_file("credential", &credential);
    cleanup.files.push(credential_file.clone());
    let channel_binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter = ChannelHttpProcess::start_with_env(
        &channel_binary,
        &coordinator_addr,
        "dod-http",
        &credential_file,
        &[("KUBECLAW_CHANNEL_TYPE", "http-dod-type")],
    )?;

    // `send_and_watch_for_jobs` (defined above) is what makes this safe
    // against `JobCleanupGuard`'s reaper race -- see its own doc comment
    // for the full reasoning, confirmed empirically against the live
    // cluster in this suite's earlier fix rounds.
    let jobs_before = job_names()?;
    let (status, body, seen_jobs) = send_and_watch_for_jobs(
        &adapter.http_addr,
        serde_json::json!({
            "user": "alice-native", "conversation": "conv-dod",
            "text": "CALL_TOOL:dod_probe:{\"path\":\"/get\"}",
            "idempotency_key": "dod-turn-1"
        }),
        &jobs_before,
    )?;
    assert!(status.is_success(), "channel-http returned {status}");
    let events = parse_sse_events(&body);
    let done = events
        .last()
        .unwrap_or_else(|| panic!("no SSE events at all -- the turn produced nothing: {body}"));
    assert_eq!(
        done["done"], true,
        "final rendered event wasn't done:true: {events:#?}"
    );

    let dispatched_image = seen_jobs
        .first()
        .and_then(|(_, image)| image.clone())
        .unwrap_or_else(|| {
            panic!(
                "no new Job was observed for dod_probe before the coordinator's \
                 JobCleanupGuard could have reaped it -- either it never dispatched, or \
                 this poll lost the race"
            )
        });
    assert_eq!(
        dispatched_image, tool_image,
        "the dispatched Job's image must be the registry-addon digest ref, proving the full \
         production path with no relaxation"
    );

    // The reply carries the tool result: fake-llm's `last_message_has_tool_result`
    // rule turns a successful tool_result into "tool result received: <content>".
    // This -- not `kubectl get job`'s `status.succeeded` -- is what proves
    // the Job ran to SUCCESS, not merely got created: the rendered content
    // also carries go-httpbin's own `url` field (echo-upstream,
    // `e2e/manifests/echo-upstream.yaml`, fronted by the broker's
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
    // OWN role (tool:*) but NOT by the channel's ceiling (dod-ceiling only
    // grants dod_probe) -- it must be INVISIBLE (step 6 of the turn loop
    // never puts it in the visible list), reported as "unknown tool",
    // never dispatched, in the SAME conversation. This DOES need the same
    // concurrent poll dod_probe above uses, not a plain before/after diff:
    // a foreground `job_names()` diff taken only before the send and after
    // the response returns would read "no new Job" whether or not a
    // regression actually dispatched (and had reaped) one -- it would only
    // ever be caught by the reply-text check below, which is a coincidence
    // of THIS regression shape, not a property of the diff itself. (Fix
    // round 1's quality review caught this reasoning as backwards in an
    // earlier draft of this comment.)
    let jobs_before_ceiling = job_names()?;
    let (status, body, seen_jobs_ceiling) = send_and_watch_for_jobs(
        &adapter.http_addr,
        serde_json::json!({
            "user": "alice-native", "conversation": "conv-dod",
            "text": "CALL_TOOL:dod_other:{\"path\":\"/get\"}",
            "idempotency_key": "dod-turn-2"
        }),
        &jobs_before_ceiling,
    )?;
    assert!(status.is_success());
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
    assert!(
        seen_jobs_ceiling.is_empty(),
        "no new Job may appear for a tool outside the channel's ceiling, observed: {seen_jobs_ceiling:?}"
    );

    // Step 7 (grant negative control): an unlinked sender resolves to the
    // built-in zero-grant anonymous principal. Real wording confirmed
    // against the coordinator's own turn path rather than assumed (fix
    // round 1's instructions expected "unknown tool", the same wording
    // Step 6 gets -- the real code disagrees, so this follows the real
    // code): `run_turn_body`'s Step 5 quota gate runs BEFORE Step 6's
    // tool-visibility check, and `kubeclaw_coordinator::quota::
    // check_and_consume` has a deliberate, documented fail-closed carve-out
    // for exactly `ANONYMOUS_PRINCIPAL` with no provisioned quota bucket
    // (principal or channel) -- unlike a named principal, which defaults
    // to unrestricted when unprovisioned (ponytail comment in quota.rs).
    // So an unlinked sender's turn never reaches the tool loop at all; it
    // is denied with an `AnonymousQuotaDenied` error, wrapped as `WireError
    // { code: "turn_error", message: "not permitted: this identity has no
    // access on this channel" }` (`crates/coordinator/src/channel/sink.rs`),
    // which the reference channel-http adapter renders into the SSE `text`
    // field verbatim via `{error:?}` when an error is present
    // (`error.unwrap_or(text)` in `reference/channel-http/src/main.rs`).
    // (fu-11, review follow-up: this used to read "quota exceeded; retry
    // after 18446744073709551615s" -- `QuotaDecision::Exceeded {
    // retry_after_secs: u64::MAX }` rendered verbatim -- which is why the
    // wording below changed from `contains("quota exceeded")` to the
    // current, permanent-denial phrasing.) Before fix round 1 this step
    // had ONLY the before/after Job diff backing it, taken too late to
    // ever catch a regression that dispatches and gets reaped inside the
    // request window -- a failed measurement silently reporting a passing
    // value. Now it gets both the same concurrent poll Step 6 uses AND a
    // reply-text assertion of its own.
    // Precondition, not part of the behavior under test: this assertion
    // only means something if the anonymous principal's quota gate is
    // genuinely unprovisioned going in. A leaked `quota_bucket` row from
    // an earlier suite in the same run (matrix.rs seeds one keyed on the
    // GLOBAL `ANONYMOUS_PRINCIPAL`, `channel_instance_id IS NULL`, which
    // satisfies `check_and_consume`'s fail-closed carve-out for every
    // channel, not just matrix's own) would let this turn sail past the
    // quota gate and get denied by the tool-visibility check instead --
    // same wire error code, different reason, silently changing what this
    // step actually proves. Fails loudly here rather than downstream via a
    // confusing text-content mismatch.
    let leaked_anon_bucket = psql_scalar(&format!(
        "SELECT count(*) FROM quota_bucket WHERE kind = 'llm_turn' AND ( \
         (principal = '{ANONYMOUS_PRINCIPAL}' AND channel_instance_id IS NULL) \
         OR (channel_instance_id = 'dod-http' AND principal IS NULL) \
         )"
    ))?;
    if leaked_anon_bucket != "0" {
        bail!(
            "HARNESS_BROKEN: {leaked_anon_bucket} leaked quota_bucket row(s) for the anonymous \
             principal ('{ANONYMOUS_PRINCIPAL}', kind 'llm_turn', principal-scoped or scoped to \
             this DoD's own channel instance 'dod-http') already exist -- another test leaked \
             them (matrix.rs is the known offender) and Step 7's quota-gate denial would pass \
             vacuously for the wrong reason"
        );
    }

    let jobs_before_anon = job_names()?;
    let (status, body, seen_jobs_anon) = send_and_watch_for_jobs(
        &adapter.http_addr,
        serde_json::json!({
            "user": "totally-unlinked-sender", "conversation": "conv-dod-anon",
            "text": "CALL_TOOL:dod_probe:{\"path\":\"/get\"}",
            "idempotency_key": "dod-turn-3"
        }),
        &jobs_before_anon,
    )?;
    assert!(status.is_success());
    let events = parse_sse_events(&body);
    let done = events
        .last()
        .unwrap_or_else(|| panic!("no SSE events at all: {body}"));
    let text = done["text"].as_str().unwrap_or_default();
    assert!(
        text.contains("turn_error") && text.contains("not permitted"),
        "an unlinked (anonymous) sender must be denied at the quota gate (no provisioned \
         bucket for the built-in anonymous principal, crates/coordinator/src/quota.rs's \
         fail-closed rule) before the turn loop ever reaches dod_probe: {text:?}"
    );
    assert!(
        seen_jobs_anon.is_empty(),
        "an unlinked (anonymous) sender must never get a Job dispatched, observed: {seen_jobs_anon:?}"
    );

    Ok(())
}
