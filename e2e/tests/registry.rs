// e2e/tests/registry.rs
//
// Registry cycle 1 (docs/specs/2026-09-24-v2-registry-manifests.md, R11):
// proves the turn path consumes an API-registered manifest row, and that
// the admin API's own image validation is never relaxed the way the
// throwaway e2e database's raw CHECK constraint is.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh`, and must run with
// `--test-threads=1` (see egress.rs's own header reasoning).
mod support;

use std::sync::OnceLock;
use std::time::{Duration, Instant};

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

const REAL_DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

// Controller ruling: "http_get" is already the row turn.rs/egress.rs seed
// via `--register-tool`; a PUT here would overwrite that row out from
// under any suite sharing this database and break whichever runs later.
// This suite uses a name unique to it instead, so registering and later
// deleting it here can never clobber another suite's fixture.
const TOOL_NAME: &str = "registry_probe";

fn write_manifest_file(name: &str, body: &serde_json::Value) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-registry-{name}-{}.json",
        std::process::id()
    ));
    std::fs::write(&path, serde_json::to_vec(body).expect("serialise manifest"))
        .expect("write manifest file");
    path
}

fn write_credential_file(name: &str, credential: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-registry-credential-{name}-{}",
        std::process::id()
    ));
    std::fs::write(&path, credential.as_bytes()).expect("write credential file");
    path
}

/// Best-effort teardown for the `registry_probe` tool row this suite
/// registers and the temp manifest/credential files it writes. Built as a
/// Drop guard (rather than a block of cleanup calls at the end of the
/// test) so it also fires on an assertion panic partway through, not just
/// on a clean fall-through -- a failing assertion must never leave a
/// leftover `registry_probe` row for a later run (or a later suite sharing
/// this database) to trip over.
///
/// Never panics: every op inside `drop` is a `let _ =`.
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
                "registry",
                "delete",
                "tool",
                "--name",
                TOOL_NAME,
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
fn a_turn_dispatches_a_job_pinned_to_the_api_registered_image_and_the_api_refuses_an_e2e_tag(
) -> Result<()> {
    let _ring = broker_and_coordinator();

    let admin_pf = PortForward::start("coordinator", 9002)?;
    let admin_addr = format!("http://127.0.0.1:{}", admin_pf.local_port);
    let admin_binary = admin_cli_binary()?;

    let pg_pf = PortForward::start("postgres", 5432)?;
    let database_url = format!(
        "postgres://kubeclaw:kubeclaw-e2e-password@127.0.0.1:{}/kubeclaw",
        pg_pf.local_port
    );
    psql_scalar(r#"DELETE FROM "user" WHERE username = 'e2e-registry-admin'"#)?;
    seed_local_admin(
        &database_url,
        "e2e-registry-admin",
        "registry-correct-horse",
    )
    .context("seeding the local admin account via the real `kubeclaw-store seed` CLI")?;

    let (ok, token, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &[
            "login",
            "--username",
            "e2e-registry-admin",
            "--password-stdin",
        ],
        Some("registry-correct-horse\n"),
    )?;
    assert!(ok, "login must succeed, stderr: {stderr}");

    // Guard the `registry_probe` row and every temp file this test writes
    // from here on, so a panic anywhere below still cleans up.
    let mut cleanup = Cleanup {
        admin_binary: admin_binary.clone(),
        admin_addr: admin_addr.clone(),
        token: token.clone(),
        files: Vec::new(),
    };

    // The registered image: a well-formed, digest-pinned reference that
    // will never actually pull (no such repo exists) -- irrelevant here,
    // since this test only inspects the Job's image field, which is set
    // before any pull is attempted.
    let registered_image = format!("ghcr.io/kubeclaw/e2e-registry-probe@sha256:{REAL_DIGEST}");
    let tool_manifest = serde_json::json!({
        "name": TOOL_NAME,
        "image": registered_image,
        "description": "e2e registry-cycle-1 tool",
        "args_json_schema": {"type": "object"},
        "credentials": ["echo-passthrough"],
        "resources": {},
        "timeout_seconds": 5,
        "needs_workspace": false
    });
    let manifest_file = write_manifest_file("registry-probe", &tool_manifest);
    cleanup.files.push(manifest_file.clone());

    // ---------- the property under test: the API must never accept an
    // :e2e image, even against this real production-shaped surface ----------
    let mut e2e_tagged = tool_manifest.clone();
    e2e_tagged["image"] = serde_json::json!("tool-registry-probe:e2e");
    let e2e_file = write_manifest_file("registry-probe-e2e-tag", &e2e_tagged);
    cleanup.files.push(e2e_file.clone());
    let (ok, _stdout, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &[
            "registry",
            "put",
            "tool",
            "--file",
            e2e_file.to_str().unwrap(),
            "--token",
            &token,
        ],
        None,
    )?;
    assert!(
        !ok,
        "the admin API must refuse an :e2e-tagged image even though the e2e database's own CHECK \
         constraint is relaxed to admit it -- the relaxation must never reach the API"
    );
    assert!(
        stderr.contains("manifest rejected"),
        "expected a validation-rejection message: {stderr}"
    );

    // Positive control, same command, the real registered manifest: succeeds.
    let (ok, _stdout, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &[
            "registry",
            "put",
            "tool",
            "--file",
            manifest_file.to_str().unwrap(),
            "--token",
            &token,
        ],
        None,
    )?;
    assert!(
        ok,
        "registering the real digest-pinned tool must succeed, stderr: {stderr}"
    );

    // ---------- the main claim: grant (never register -- the tool is
    // already registered via the API above) and drive a turn ----------
    // D0 (credential:<id> enforcement, spec 2026-10-02-v2-capability-composition
    // §5): dispatch requires `invoke` on `credential:<id>` for EVERY credential
    // the tool's manifest declares. This tool was registered via the admin API
    // with `credentials: ["echo-passthrough"]`, and `--grant-tool` only grants
    // `tool:<name>` (and credential grants only for `--register-tool`), so the
    // credential grant must be given explicitly via raw `--grant`.
    let tool_grant = format!("tool:{TOOL_NAME}");
    let credential = seed_e2e_fixture_with_capability(
        "http-e2e-registry",
        "registry-user",
        &[&tool_grant, "credential:echo-passthrough"],
        &[],
    )?;
    let credential_file = write_credential_file("registry", &credential);
    cleanup.files.push(credential_file.clone());

    let channel_binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter = ChannelHttpProcess::start(
        &channel_binary,
        &coordinator_addr,
        "http-e2e-registry",
        &credential_file,
    )?;

    let jobs_before = job_names()?;

    // Sent on a background thread: the tool's 5s timeout_seconds plus
    // K8sJobRunner's TIMEOUT_SLACK means the server side keeps this
    // request open for ~20s, but this test only needs to see the Job
    // *created* (a `job_names()` diff, below), not the turn complete.
    let http_addr = adapter.http_addr.clone();
    let sender = std::thread::spawn(move || {
        let client = reqwest::blocking::Client::new();
        let _ = client
            .post(format!("http://{http_addr}/message"))
            .json(&serde_json::json!({
                "user": "e2e-user",
                "conversation": "conv-registry",
                "text": format!("CALL_TOOL:{TOOL_NAME}:{{\"path\":\"/get\"}}"),
                "idempotency_key": "turn-registry-1"
            }))
            .timeout(Duration::from_secs(45))
            .send();
    });

    let deadline = Instant::now() + Duration::from_secs(45);
    let mut new_job: Option<String> = None;
    while Instant::now() < deadline {
        let now_jobs = job_names()?;
        if let Some(name) = now_jobs.iter().find(|j| !jobs_before.contains(j)) {
            new_job = Some(name.clone());
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    let new_job = new_job.unwrap_or_else(|| {
        panic!("no new Job appeared within 45s of the API-registered tool being called")
    });

    let dispatched_image = job_image(&new_job)?;
    assert_eq!(
        dispatched_image, registered_image,
        "the dispatched Job's image must equal the image registered through the admin API"
    );

    // The HTTP send's own result is ignorable (see the spawn above -- this
    // test only needs the Job created, not the turn to finish), but a
    // panic inside the thread itself must not be silently swallowed:
    // surface it here by resuming it on this thread.
    if let Err(panic) = sender.join() {
        std::panic::resume_unwind(panic);
    }

    Ok(())
}
