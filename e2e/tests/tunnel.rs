//! Live e2e for M2e piece A (docs/specs/2026-09-24-v2-m2e-tunnel.md §4):
//! the reference adapter round-trips real bytes through a real broker
//! CONNECT tunnel to tcp-echo, and a tool-shaped token naming the same
//! entry cannot open one -- proving T13(ii) independently of the
//! registration-time gate (Task 5), which this suite does not re-prove
//! (crates/coordinator/tests/admin_registry.rs already does, in-process,
//! far more cheaply than a live cluster run).
//!
//! Deviations from the task-10 brief this file was drafted from (all
//! corrections binding over that brief):
//!
//! 1. **Tunnel target.** Task 9 could not run tcp-echo as a Kubernetes
//!    Service -- the broker's mandatory deny-list (`KUBECLAW_INTERNAL_RANGES`
//!    = this cluster's own pod+service CIDRs) refuses every in-cluster
//!    address, by design (spec T5). `tcp-echo-ext` is a plain docker
//!    container on the minikube profile's own bridge, and the catalog's
//!    `tunnel-echo` entry (`e2e/manifests/broker.yaml`, wired in by Task 9)
//!    names it at `192.168.58.11:9000` exactly -- `TUNNEL_TARGET` below,
//!    which T14's exact-authority-match requires to be dialed byte-for-byte.
//! 2. **Probe contract.** `reference/channel-local/src/main.rs` (Task 8) is
//!    the probe binary: env-driven (`KUBECLAW_BROKER_CONNECT_ADDR`,
//!    `KUBECLAW_TUNNEL_TARGET`, `KUBECLAW_TOKEN_PATH` default
//!    `/var/run/kubeclaw/token`), prints exactly one of `TUNNEL_OK: ...` /
//!    `TUNNEL_DENIED status=<code>` / `TUNNEL_ERROR: ...`, exit 0 only for
//!    `TUNNEL_OK`. Its own doc comment is the authority for this contract;
//!    see it for why a `TUNNEL_ERROR` (a transport failure or a 5xx) must
//!    never be read as a denial.
//! 3. **Denial assertion.** The negative test requires the exact prefix
//!    `TUNNEL_DENIED status=403` -- 401/404 would mean a harness
//!    misconfiguration (missing token header / authority mismatch), not the
//!    policy refusal this test exists to prove, and a `TUNNEL_ERROR` is
//!    always a hard test failure, never a vacuous pass. It additionally
//!    requires a broker-side `tunnel_audit` log line
//!    (`crates/broker/src/connect.rs::audit_tunnel`) recording that refusal.
//!    See `a_tool_shaped_token_naming_the_same_entry_cannot_open_a_tunnel`'s
//!    own doc comment for why that line carries no per-attempt token marker,
//!    and how this test disambiguates its own attempt without one.
//! 4. **Test helpers.** No shared helper module has these yet
//!    (`e2e/tests/support/mod.rs` does not); `keyring`/`delete_if_exists`/
//!    `wait_for_job`/`job_logs`/`JobOutcome` below are this file's own
//!    private copies of `range_egress.rs`'s equivalents (that file's own
//!    doc comment explains why duplicated, not shared, helpers are this
//!    directory's existing convention). There is no `admin_login()` helper
//!    anywhere in this crate; `admin_session()` below authenticates the same
//!    way `registry_authz_dod.rs`'s own test body does directly (seed a
//!    local admin via `kubeclaw-store seed`, then `kubeclaw-admin login`).
//! 5. **Token minting.** The positive-path token is minted through the real
//!    admin surface (T18: `kubeclaw-admin tunnel-token mint
//!    --credential-out <file>`), against a throwaway `credential_mode:
//!    local` channel type this suite registers itself via `registry put
//!    channel` (the real production write path, not `seed-e2e-fixture`) and
//!    tears down via `ChannelTypeGuard`'s `Drop` -- never seeded directly
//!    into the coordinator's database, which a periodic health-probe flush
//!    can clobber (see `e2e-sqlite-seeding-clobber`-class hazards this
//!    avoids). The negative control's TYP_BROKER token is minted the
//!    ordinary tool way, `KeyRing::mint`, against the SAME `KeyRing` the
//!    broker/coordinator actually loaded (`keyring()` below), naming
//!    `tunnel-echo` in `creds` -- the shape a real tool Job's token has.
//! 6. **Harness bring-up.** `keyring()` calls
//!    `support::bring_up_broker_and_coordinator`, the one helper that seeds
//!    the shared `broker-signing-key` Secret and restarts both Deployments
//!    off it -- never created by hand here.
//! 7. **Negative-control shape.** The spec's e2e bullet reads "a tool Job
//!    granted the same entry id cannot [open a tunnel]". A real tool Job
//!    can never actually be granted a tunnel entry: Task 5 refuses it at
//!    registration and Task 6 refuses it again at dispatch, so there is no
//!    live path that produces a real tool Job holding a tunnel-naming
//!    token. What this suite proves live is the broker's OWN structural
//!    gate (T13(ii): the connect handler requires `TYP_TUNNEL`, never
//!    `TYP_BROKER`) by minting a token shaped exactly like a tool's --
//!    `KeyRing::mint`, which only ever produces `TYP_BROKER` -- and sending
//!    it to the identical entry. The registration-time gate (T13(i)) is
//!    proven separately, in-process, by
//!    `crates/coordinator/tests/admin_registry.rs`.
mod support;

use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use kubeclaw_broker::{CredentialId, KeyRing};
use support::*;

const CATALOG_ENTRY: &str = "tunnel-echo";
/// T14: the exact CONNECT authority the broker's `tunnel-echo` catalog
/// entry names -- `tcp-echo-ext`, a plain docker container on the minikube
/// profile's bridge (Task 9), NOT a Kubernetes Service (see this file's own
/// top-level doc comment, correction 1).
const TUNNEL_TARGET: &str = "192.168.58.11:9000";
const BROKER_CONNECT_ADDR: &str = "broker.kubeclaw-e2e.svc.cluster.local:8443";
/// A throwaway `credential_mode: local` channel type this suite registers
/// and tears down itself (correction 5) -- never a row this suite depends
/// on some other fixture having already seeded.
const CHANNEL_TYPE: &str = "tunnel-e2e-local";
const ADMIN_USERNAME: &str = "e2e-tunnel-admin";
const ADMIN_PASSWORD: &str = "tunnel-correct-horse-battery";
/// Sha256 of the empty string -- a well-formed-looking but meaningless
/// digest, the same convention `registry_authz_dod.rs`'s own `REAL_DIGEST`
/// uses for a channel manifest's `image`, which nothing in this suite ever
/// pulls or runs (the channel type row exists only so the admin tunnel-token
/// mint route's `credential_mode` check has something to read).
const FAKE_DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn kubectl(args: &[&str]) -> Result<String> {
    support::kubectl(args)
}

fn keyring() -> &'static KeyRing {
    static KEYRING: OnceLock<KeyRing> = OnceLock::new();
    KEYRING.get_or_init(|| {
        bring_up_broker_and_coordinator()
            .expect("bring up the shared signing key, broker and coordinator for tunnel.rs")
    })
}

// ---------- probe Job plumbing (private copies of range_egress.rs's own
// delete_if_exists/kubectl_apply/wait_for_job/job_logs/JobOutcome -- see
// this file's top-level doc comment, correction 4, for why duplicated
// rather than shared) ----------

#[derive(Debug, PartialEq, Eq)]
enum JobOutcome {
    Succeeded,
    Failed,
    TimedOut,
}

fn delete_if_exists(kind: &str, name: &str) {
    let _ = Command::new("kubectl")
        .args([
            "delete",
            kind,
            name,
            "-n",
            NAMESPACE,
            "--ignore-not-found",
            "--wait=true",
            "--timeout=30s",
        ])
        .output();
}

fn kubectl_apply(yaml: &str) -> Result<()> {
    let mut child = Command::new("kubectl")
        .args(["apply", "-n", NAMESPACE, "-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn kubectl apply")?;
    child
        .stdin
        .take()
        .expect("stdin was piped")
        .write_all(yaml.as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!(
            "kubectl apply failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}

fn wait_for_job(name: &str, timeout: Duration) -> Result<JobOutcome> {
    let deadline = Instant::now() + timeout;
    loop {
        let json = kubectl(&["get", "job", name, "-n", NAMESPACE, "-o", "json"])?;
        let v: serde_json::Value = serde_json::from_str(&json)?;
        if v["status"]["succeeded"].as_i64().unwrap_or(0) >= 1 {
            return Ok(JobOutcome::Succeeded);
        }
        if v["status"]["failed"].as_i64().unwrap_or(0) >= 1 {
            return Ok(JobOutcome::Failed);
        }
        if Instant::now() >= deadline {
            return Ok(JobOutcome::TimedOut);
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn job_logs(name: &str) -> Result<String> {
    kubectl(&["logs", &format!("job/{name}"), "-n", NAMESPACE])
}

/// Runs `reference/channel-local`'s image (Task 8) as a one-shot Job with
/// the given token mounted from a Secret at the probe's default token path
/// -- mirrors `egress.rs`/`range_egress.rs`'s own token-Secret-mounting
/// pattern exactly (correction 4). Returns the Job's stdout.
fn run_tunnel_probe_job(name: &str, token: &str) -> Result<String> {
    let secret_name = format!("{name}-token");
    delete_if_exists("secret", &secret_name);
    delete_if_exists("job", name);
    kubectl(&[
        "-n",
        NAMESPACE,
        "create",
        "secret",
        "generic",
        &secret_name,
        "--from-literal",
        &format!("token={token}"),
    ])?;
    let manifest = format!(
        r#"apiVersion: batch/v1
kind: Job
metadata:
  name: {name}
  namespace: {NAMESPACE}
  labels: {{ kubeclaw.io/workload: "true" }}
spec:
  backoffLimit: 0
  activeDeadlineSeconds: 60
  ttlSecondsAfterFinished: 300
  template:
    metadata:
      labels: {{ kubeclaw.io/workload: "true" }}
    spec:
      restartPolicy: Never
      automountServiceAccountToken: false
      dnsPolicy: "None"
      dnsConfig:
        nameservers: ["10.96.0.53"]
      containers:
        - name: probe
          image: kubeclaw-channel-local:e2e
          imagePullPolicy: Never
          env:
            - name: KUBECLAW_BROKER_CONNECT_ADDR
              value: "{BROKER_CONNECT_ADDR}"
            - name: KUBECLAW_TUNNEL_TARGET
              value: "{TUNNEL_TARGET}"
          volumeMounts:
            - name: token
              mountPath: /var/run/kubeclaw
              readOnly: true
      volumes:
        - name: token
          secret:
            secretName: {secret_name}
"#
    );
    kubectl_apply(&manifest)?;
    let outcome = wait_for_job(name, Duration::from_secs(45))?;
    let logs = job_logs(name)?;
    if outcome == JobOutcome::TimedOut {
        bail!("HARNESS_BROKEN: tunnel probe Job {name} timed out; logs so far: {logs}");
    }
    Ok(logs)
}

// ---------- admin-surface plumbing (no shared admin_login() helper exists
// anywhere in this crate -- correction 4; this mirrors
// registry_authz_dod.rs's own test body) ----------

struct AdminSession {
    _coordinator_pf: PortForward,
    _pg_pf: PortForward,
    admin_addr: String,
    admin_binary: std::path::PathBuf,
    token: String,
}

fn admin_session() -> Result<AdminSession> {
    let coordinator_pf = PortForward::start("coordinator", 9002)?;
    let admin_addr = format!("http://127.0.0.1:{}", coordinator_pf.local_port);
    let admin_binary = admin_cli_binary()?;

    let pg_pf = PortForward::start("postgres", 5432)?;
    let database_url = format!(
        "postgres://kubeclaw:kubeclaw-e2e-password@127.0.0.1:{}/kubeclaw",
        pg_pf.local_port
    );
    // Idempotent re-run, same convention as registry_authz_dod.rs's own
    // admin bring-up: a prior run of this suite may have left this user
    // behind (seed_admin's INSERT is not an upsert).
    let _ = psql_scalar(&format!(
        r#"DELETE FROM "user" WHERE username = '{ADMIN_USERNAME}'"#
    ));
    seed_local_admin(&database_url, ADMIN_USERNAME, ADMIN_PASSWORD)
        .context("seeding the local admin account via the real `kubeclaw-store seed` CLI")?;

    let (ok, token, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &["login", "--username", ADMIN_USERNAME, "--password-stdin"],
        Some(&format!("{ADMIN_PASSWORD}\n")),
    )?;
    if !ok {
        bail!("kubeclaw-admin login failed: {stderr}");
    }

    Ok(AdminSession {
        _coordinator_pf: coordinator_pf,
        _pg_pf: pg_pf,
        admin_addr,
        admin_binary,
        token,
    })
}

fn write_json_file(name: &str, body: &serde_json::Value) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-tunnel-{name}-{}.json",
        std::process::id()
    ));
    std::fs::write(&path, serde_json::to_vec(body).expect("serialise")).expect("write json file");
    path
}

/// RAII guard: deletes the `credential_mode: local` channel type row this
/// suite registered, on drop -- correction 5's "any global row you create
/// needs a Drop-guard cleanup". Best-effort (`let _ =`), same as
/// `registry_authz_dod.rs`'s own `Cleanup`, so it never masks a real
/// assertion failure by panicking during unwind.
struct ChannelTypeGuard {
    admin_binary: std::path::PathBuf,
    admin_addr: String,
    token: String,
    channel_type: String,
}

impl Drop for ChannelTypeGuard {
    fn drop(&mut self) {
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
    }
}

/// Registers `channel_type` via the real production write path (`registry
/// put channel`, T18's own admin surface) with `credential_mode: local` --
/// never seeded directly into the database (correction 5).
fn register_local_channel_type(
    admin: &AdminSession,
    channel_type: &str,
) -> Result<ChannelTypeGuard> {
    let file = write_json_file(
        channel_type,
        &serde_json::json!({
            "type": channel_type,
            "image": format!("registry.example/{channel_type}@sha256:{FAKE_DIGEST}"),
            "credential_mode": "local",
            "verification": "none",
            "features": {"streaming": false, "attachments": false, "threads": false, "reactions": false, "max_message_bytes": 65536}
        }),
    );
    let result = run_admin_cli(
        &admin.admin_binary,
        &admin.admin_addr,
        &[
            "registry",
            "put",
            "channel",
            "--file",
            file.to_str().unwrap(),
            "--token",
            &admin.token,
        ],
        None,
    );
    let _ = std::fs::remove_file(&file);
    let (ok, _out, stderr) = result?;
    if !ok {
        bail!(
            "registering channel type {channel_type:?} (credential_mode: local) failed: {stderr}"
        );
    }
    Ok(ChannelTypeGuard {
        admin_binary: admin.admin_binary.clone(),
        admin_addr: admin.admin_addr.clone(),
        token: admin.token.clone(),
        channel_type: channel_type.to_string(),
    })
}

/// Mints a real `TYP_TUNNEL` token through the coordinator's admin surface
/// (T18: `kubeclaw-admin tunnel-token mint --credential-out <file>`) --
/// exactly how a real `credential_mode: local` adapter obtains one (T11),
/// never `KeyRing::mint`.
fn mint_tunnel_token(
    admin: &AdminSession,
    channel_type: &str,
    entry: &str,
    workload: &str,
) -> Result<String> {
    let out_path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-tunnel-token-{workload}-{}",
        std::process::id()
    ));
    let (ok, _out, stderr) = run_admin_cli(
        &admin.admin_binary,
        &admin.admin_addr,
        &[
            "tunnel-token",
            "mint",
            "--channel-type",
            channel_type,
            "--entry",
            entry,
            "--workload",
            workload,
            "--principal",
            "e2e-tunnel-principal",
            "--token",
            &admin.token,
            "--credential-out",
            out_path.to_str().unwrap(),
        ],
        None,
    )?;
    if !ok {
        let _ = std::fs::remove_file(&out_path);
        bail!("minting a tunnel token failed: {stderr}");
    }
    let token = std::fs::read_to_string(&out_path)
        .context("reading the minted tunnel token from --credential-out")?;
    let _ = std::fs::remove_file(&out_path);
    Ok(token.trim().to_string())
}

// ---------- broker audit-log assertion (correction 3) ----------

fn broker_logs() -> Result<String> {
    kubectl(&["-n", NAMESPACE, "logs", "deployment/broker"])
}

/// Counts `tunnel_audit` lines (`crates/broker/src/connect.rs::audit_tunnel`)
/// recording a denied connect attempt against this suite's own entry/dest --
/// see `a_tool_shaped_token_naming_the_same_entry_cannot_open_a_tunnel`'s doc
/// comment for why this is a before/after COUNT, not a content match on a
/// per-attempt marker.
fn count_denied_audit_lines(logs: &str) -> usize {
    let entry_marker = format!("entry={CATALOG_ENTRY}");
    let dest_marker = format!("dest={TUNNEL_TARGET}");
    logs.lines()
        .filter(|l| {
            l.contains("tunnel_audit")
                && l.contains("event=connect")
                && l.contains(&entry_marker)
                && l.contains(&dest_marker)
                && l.contains("decision=denied")
        })
        .count()
}

/// Bounded poll: waits for the count of matching denial lines to rise past
/// `before`, proving THIS attempt (not some other suite's, or a stale one)
/// produced a new one.
fn wait_for_a_new_denial_audit_line(before: usize, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        let logs = broker_logs()?;
        if count_denied_audit_lines(&logs) > before {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!(
                "broker never logged a new tunnel_audit denial line for entry={CATALOG_ENTRY} \
                 dest={TUNNEL_TARGET} (count stayed at {before}) within {timeout:?}"
            );
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

// ---------- assertions ----------

/// T11 (live proof): `reference/channel-local` (Task 8) obtains a real
/// `TYP_TUNNEL` token via the coordinator's admin mint route (T18) and
/// round-trips real bytes through the broker's CONNECT tunnel to
/// `tcp-echo-ext` (Task 9), the entry `tunnel-echo` already names in the
/// live catalog. Registers its own throwaway `credential_mode: local`
/// channel type (correction 5) rather than depending on some other
/// suite's fixture naming one.
#[test]
fn the_reference_adapter_round_trips_bytes_through_tcp_echo() -> Result<()> {
    let _ring = keyring();
    let admin = admin_session()?;
    let _channel_type_guard = register_local_channel_type(&admin, CHANNEL_TYPE)?;

    let tunnel_token = mint_tunnel_token(
        &admin,
        CHANNEL_TYPE,
        CATALOG_ENTRY,
        "tunnel-probe-ok-workload",
    )?;

    let logs = run_tunnel_probe_job("tunnel-probe-ok", &tunnel_token)?;
    assert!(
        logs.contains("TUNNEL_OK: kubeclaw-tunnel-probe"),
        "expected the reference adapter's default payload to round-trip through tcp-echo -- got: {logs}"
    );
    Ok(())
}

/// T13(ii) (live proof): a tool-shaped (`TYP_BROKER`) token naming the SAME
/// `tunnel-echo` entry a real tunnel token would name cannot open a tunnel
/// -- refused at the CONNECT handshake itself (`TUNNEL_DENIED status=403`),
/// backed by a broker-side `tunnel_audit` log line, not merely "the probe
/// Job failed for some reason" (`TUNNEL_ERROR` never counts as a denial;
/// see this file's top-level doc comment, correction 3).
///
/// This is the live proof of the broker's OWN structural gate. It is NOT a
/// proof that a real tool Job could ever be granted this entry -- it
/// can't: Task 5 refuses a tool manifest naming a tunnel entry at
/// registration, and Task 6 refuses it again at dispatch, so no live path
/// ever produces a real tool Job holding a tunnel-naming token in the
/// first place. What IS provable live is that if a `TYP_BROKER` token
/// (the shape every tool token actually has, minted with `KeyRing::mint`,
/// never `mint_tunnel`) is presented at the connect handler, it is
/// refused regardless of what it names -- proving T13(ii) independently of
/// the registration-time gate T13(i), which
/// `crates/coordinator/tests/admin_registry.rs` already proves in-process.
///
/// Audit-line disambiguation: `connect.rs::handle`'s `Err(_) =>` branch off
/// `verify_tunnel` -- the one a `TYP_BROKER` token always hits, since its
/// `typ` fails verification before any `Claims` are ever extracted -- always
/// logs `principal=anonymous`. There is no per-attempt marker (a workload or
/// subject string) available to thread into that specific audit line, since
/// verification fails before a subject can be read from it at all. The
/// logged line's content for this fixed entry/dest pair is therefore
/// identical across repeated attempts; this test disambiguates its own
/// attempt with a strict before/after COUNT of matching lines bracketing the
/// probe Job it runs, which is sound under this binary's own
/// `--test-threads=1` serialisation.
#[test]
fn a_tool_shaped_token_naming_the_same_entry_cannot_open_a_tunnel() -> Result<()> {
    let ring = keyring();
    let tool_shaped_token = ring.mint(
        "tunnel-probe-tool-denied-workload",
        "user:e2e-principal",
        &[CredentialId(CATALOG_ENTRY.to_string())],
        Duration::from_secs(60),
    )?;

    let before = count_denied_audit_lines(&broker_logs()?);
    let logs = run_tunnel_probe_job("tunnel-probe-tool-denied", &tool_shaped_token)?;
    assert!(
        logs.contains("TUNNEL_DENIED status=403"),
        "a tool-shaped (TYP_BROKER) token must be refused with exactly a 403 at the CONNECT \
         handshake itself -- 401/404 would mean a harness misconfiguration, and TUNNEL_ERROR must \
         never be read as a denial -- got: {logs}"
    );
    wait_for_a_new_denial_audit_line(before, Duration::from_secs(20))
        .context("expected a broker tunnel_audit denial line for this exact attempt")?;

    // Positive control, same Job shape and same entry, only the token's typ
    // differs: a real TYP_TUNNEL token against the identical entry succeeds.
    let admin = admin_session()?;
    let _channel_type_guard = register_local_channel_type(&admin, CHANNEL_TYPE)?;
    let real_tunnel_token = mint_tunnel_token(
        &admin,
        CHANNEL_TYPE,
        CATALOG_ENTRY,
        "tunnel-probe-control-workload",
    )?;
    let control_logs = run_tunnel_probe_job("tunnel-probe-control", &real_tunnel_token)?;
    assert!(
        control_logs.contains("TUNNEL_OK: kubeclaw-tunnel-probe"),
        "control: a real TYP_TUNNEL token against the same entry must succeed -- got: {control_logs}"
    );
    Ok(())
}
