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
//!    admin surface (T18, piece B: `kubeclaw-admin channel-token mint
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

use support::kubectl_cmd;

use std::io::Write;
use std::process::Stdio;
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
/// Task 11 (T4/T5, spec §4's third e2e bullet): the entry `broker.yaml`
/// names by the cluster's own Postgres ClusterIP, a literal IPv4 address
/// pinned via `postgres.yaml`'s own `spec.clusterIP` (the catalog is a
/// static file, not a live lookup, so the address has to be fixed rather
/// than discovered). Inside `KUBECLAW_INTERNAL_RANGES` (10.96.0.0/12), so
/// `connect.rs::resolve_and_check` must refuse it at every connect.
const POSTGRES_IP_ENTRY: &str = "tunnel-postgres-ip";
const POSTGRES_IP_TARGET: &str = "10.100.200.10:5432";
/// Task 11 (T4/T5, spec §4's fourth e2e bullet): the SAME denied address
/// as `POSTGRES_IP_TARGET` above, but named by its Kubernetes Service DNS
/// name instead of a literal IP -- proves the deny-list also applies to an
/// address that becomes denied only once resolved (T4: "the target may be
/// a hostname resolved at connect time; every resolved address is
/// checked"), not just to an entry that names a denied IP directly. The
/// cluster's restricted CoreDNS (`e2e/manifests/restricted-dns.yaml`)
/// resolves `cluster.local` names live off the Service object, so this
/// always resolves to whatever `postgres.yaml` currently pins.
const POSTGRES_HOST_ENTRY: &str = "tunnel-postgres-host";
const POSTGRES_HOST_TARGET: &str = "postgres.kubeclaw-e2e.svc.cluster.local:5432";
/// Task 11 fix round 1: the RESOLVED address `connect.rs::resolve_and_check`
/// must log on the deny-list audit line for BOTH entries above -- identical
/// to `POSTGRES_IP_TARGET` for `tunnel-postgres-ip` (already a literal IP),
/// but for `tunnel-postgres-host` this is what its hostname resolves TO,
/// not `POSTGRES_HOST_TARGET` (the unresolved authority the probe dials).
/// Asserting on this, not just `reason=deny_list`, is what proves DNS
/// resolution actually happened for the hostname entry -- the coordinator's
/// own fix-round-1 finding was that the audit line alone couldn't
/// previously tell "denied because resolved-and-checked" apart from
/// "denied because the resolver errored out".
const POSTGRES_RESOLVED_DEST: &str = "10.100.200.10:5432";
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
/// pulls or runs (the channel type row exists only so the admin channel-token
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
    let _ = kubectl_cmd()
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
    let mut child = kubectl_cmd()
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
///
/// `target` is the CONNECT authority (`KUBECLAW_TUNNEL_TARGET`, T14) --
/// Task 11 parametrizes this (it used to be hardcoded to `TUNNEL_TARGET`)
/// so this same Job shape can also probe the two denied destinations
/// below, exactly the reuse `reference/channel-local`'s own doc comment
/// already anticipates ("reused ... as the e2e's generic tunnel-probe
/// binary for the tool-Job-denied and destination-denied negative tests
/// (Task 10/11)").
fn run_tunnel_probe_job(name: &str, token: &str, target: &str) -> Result<String> {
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
              value: "{target}"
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
///
/// `allowed_entries` (controller ruling 1, piece B): the caller passes
/// exactly the entries it means to mint through this channel type -- every
/// call site in this suite registers its own throwaway type naming only
/// what it actually mints, so the broker's B8 authorization boundary stays
/// live and enforced for every denial test here, not bypassed by an
/// empty-allow-list channel type that could never mint anything at all.
fn register_local_channel_type(
    admin: &AdminSession,
    channel_type: &str,
    allowed_entries: &[&str],
) -> Result<ChannelTypeGuard> {
    let file = write_json_file(
        channel_type,
        &serde_json::json!({
            "type": channel_type,
            "image": format!("registry.example/{channel_type}@sha256:{FAKE_DIGEST}"),
            "credential_mode": "local",
            "verification": "none",
            "allowed_entries": allowed_entries,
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
/// (T18, piece B: `kubeclaw-admin channel-token mint --credential-out <file>`) --
/// exactly how a real `credential_mode: local` adapter obtains one (T11),
/// never `KeyRing::mint`.
///
/// Task 11: `--principal` is `workload` itself, not a fixed literal --
/// `connect.rs::audit_tunnel` logs `claims.sub` (the principal, not the
/// workload) as `principal=` on every tunnel_audit line, and each of this
/// file's tests already passes `mint_tunnel_token` a distinct `workload`
/// string, so reusing it as the principal gives every attempt a unique,
/// grep-able marker in the broker's own log for free -- see
/// `wait_for_audit_line` below, which several tests key on exactly this.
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
    // The route requires `workload` to be an existing channel instance (a bare row is enough, and only for the mint).
    let created_instance = ensure_channel_instance_row(workload, channel_type)?;
    let minted = run_admin_cli(
        &admin.admin_binary,
        &admin.admin_addr,
        &[
            "channel-token",
            "mint",
            "--channel-type",
            channel_type,
            "--entry",
            entry,
            "--workload",
            workload,
            "--principal",
            workload,
            "--token",
            &admin.token,
            "--credential-out",
            out_path.to_str().unwrap(),
        ],
        None,
    );
    if created_instance {
        drop_channel_instance_row(workload);
    }
    let (ok, _out, stderr) = minted?;
    if !ok {
        let _ = std::fs::remove_file(&out_path);
        bail!("minting a channel token failed: {stderr}");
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

/// Task 11: bounded poll for a `tunnel_audit` line matched on `event`,
/// `entry`, `principal` and `decision` -- unlike
/// `wait_for_a_new_denial_audit_line` above, this disambiguates the
/// attempt with a per-test `principal` marker (the mint path names the
/// token's principal after the caller's own `workload` string, see
/// `mint_tunnel_token`'s doc comment) rather than a before/after COUNT.
/// Every test below that mints its own `TYP_TUNNEL` token uses this; only
/// `a_tool_shaped_token_naming_the_same_entry_cannot_open_a_tunnel` still
/// needs the COUNT form, since a `TYP_BROKER` token never reaches a point
/// where `claims.sub` can be read (its own doc comment explains why).
/// Returns the matched line so a caller (the close-line follow-up below)
/// can also read fields out of it.
fn wait_for_audit_line(
    event: &str,
    entry: &str,
    principal: &str,
    decision: &str,
    timeout: Duration,
) -> Result<String> {
    let event_marker = format!("event={event}");
    let entry_marker = format!("entry={entry}");
    let principal_marker = format!("principal={principal}");
    let decision_marker = format!("decision={decision}");
    let deadline = Instant::now() + timeout;
    loop {
        let logs = broker_logs()?;
        if let Some(line) = logs.lines().find(|l| {
            l.contains("tunnel_audit")
                && l.contains(&event_marker)
                && l.contains(&entry_marker)
                && l.contains(&principal_marker)
                && l.contains(&decision_marker)
        }) {
            return Ok(line.to_string());
        }
        if Instant::now() >= deadline {
            bail!(
                "broker never logged a tunnel_audit {event_marker} {entry_marker} \
                 {principal_marker} {decision_marker} line within {timeout:?}"
            );
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Follow-up fix (fu-batch item 1): parses `bytes_sent=<n> bytes_received=<n>`
/// back out of a `close` audit line. These are now their own plain,
/// unescaped fields on the line (`connect.rs::audit_tunnel_close`) rather
/// than stuffed into the escaped `dest` field, so this splits on the plain
/// `=` and the following space, not an escaped form.
fn parse_close_bytes(line: &str) -> Option<(u64, u64)> {
    let sent = line.split("bytes_sent=").nth(1)?.split(' ').next()?;
    let received = line.split("bytes_received=").nth(1)?.split(' ').next()?;
    Some((sent.parse().ok()?, received.parse().ok()?))
}

// ---------- assertions ----------

/// T11 (live proof): `reference/channel-local` (Task 8) obtains a real
/// `TYP_TUNNEL` token via the coordinator's admin mint route (T18) and
/// round-trips real bytes through the broker's CONNECT tunnel to
/// `tcp-echo-ext` (Task 9), the entry `tunnel-echo` already names in the
/// live catalog. Registers its own throwaway `credential_mode: local`
/// channel type (correction 5) rather than depending on some other
/// suite's fixture naming one.
///
/// Task 11 follow-up (T7): also proves the broker's OWN establishment and
/// close audit lines for this exact attempt, not just the probe's own
/// `TUNNEL_OK` -- `wait_for_audit_line` disambiguates both by this test's
/// unique `workload`/principal marker (`"tunnel-probe-ok-workload"`), and
/// the close line's parsed byte counts must be non-zero each way (T7:
/// "audit at establishment ... and at close (bytes each way, duration)").
#[test]
fn the_reference_adapter_round_trips_bytes_through_tcp_echo() -> Result<()> {
    let _ring = keyring();
    let admin = admin_session()?;
    let _channel_type_guard = register_local_channel_type(
        &admin,
        CHANNEL_TYPE,
        &[CATALOG_ENTRY, POSTGRES_IP_ENTRY, POSTGRES_HOST_ENTRY],
    )?;

    let workload = "tunnel-probe-ok-workload";
    let tunnel_token = mint_tunnel_token(&admin, CHANNEL_TYPE, CATALOG_ENTRY, workload)?;

    let logs = run_tunnel_probe_job("tunnel-probe-ok", &tunnel_token, TUNNEL_TARGET)?;
    assert!(
        logs.contains("TUNNEL_OK: kubeclaw-tunnel-probe"),
        "expected the reference adapter's default payload to round-trip through tcp-echo -- got: {logs}"
    );

    wait_for_audit_line(
        "connect",
        CATALOG_ENTRY,
        workload,
        "allowed",
        Duration::from_secs(20),
    )
    .context("expected a broker tunnel_audit ESTABLISHMENT line for this exact attempt (T7)")?;
    let close_line = wait_for_audit_line(
        "close",
        CATALOG_ENTRY,
        workload,
        "closed",
        Duration::from_secs(20),
    )
    .context("expected a broker tunnel_audit CLOSE line for this exact attempt (T7)")?;
    let (bytes_sent, bytes_received) = parse_close_bytes(&close_line).with_context(|| {
        format!("could not parse bytes_sent/bytes_received out of close audit line: {close_line}")
    })?;
    assert!(
        bytes_sent > 0 && bytes_received > 0,
        "T7's close audit must show non-zero bytes each way for a real round-trip -- got: {close_line}"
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
    let logs = run_tunnel_probe_job(
        "tunnel-probe-tool-denied",
        &tool_shaped_token,
        TUNNEL_TARGET,
    )?;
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
    let _channel_type_guard = register_local_channel_type(
        &admin,
        CHANNEL_TYPE,
        &[CATALOG_ENTRY, POSTGRES_IP_ENTRY, POSTGRES_HOST_ENTRY],
    )?;
    let real_tunnel_token = mint_tunnel_token(
        &admin,
        CHANNEL_TYPE,
        CATALOG_ENTRY,
        "tunnel-probe-control-workload",
    )?;
    let control_logs =
        run_tunnel_probe_job("tunnel-probe-control", &real_tunnel_token, TUNNEL_TARGET)?;
    assert!(
        control_logs.contains("TUNNEL_OK: kubeclaw-tunnel-probe"),
        "control: a real TYP_TUNNEL token against the same entry must succeed -- got: {control_logs}"
    );
    Ok(())
}

/// Task 11's shared positive control (controller design, binding over the
/// task-11 brief's own separate third test function): mints a real
/// `TYP_TUNNEL` token against the ordinary, non-denied `tunnel-echo` entry
/// and proves it still round-trips, under the identical mint/probe path
/// each denial test below uses -- differing ONLY in the destination named.
/// Called INSIDE each denial test (not a standalone test), so a reader
/// sees the control right alongside the very attempt it is controlling
/// for, per spec §4's "every negative test has a positive control".
fn assert_positive_control_round_trip(
    admin: &AdminSession,
    workload: &str,
    job_name: &str,
) -> Result<()> {
    let token = mint_tunnel_token(admin, CHANNEL_TYPE, CATALOG_ENTRY, workload)?;
    let logs = run_tunnel_probe_job(job_name, &token, TUNNEL_TARGET)?;
    assert!(
        logs.contains("TUNNEL_OK: kubeclaw-tunnel-probe"),
        "positive control: an ordinary, non-denied tunnel target must still succeed -- got: {logs}"
    );
    Ok(())
}

/// Follow-up fix (fu-batch item 3): the shared body for both deny-list e2e
/// tests below (`a_tunnel_to_the_databases_real_cluster_ip_is_denied` and
/// `a_hostname_resolving_into_a_denied_range_is_denied`) -- each differs
/// only in which catalog `entry`/`target` it dials and the `workload_prefix`
/// it mints and names Jobs under (e.g. `"postgres-ip"` vs `"postgres-host"`,
/// giving workload `"tunnel-{prefix}-denied-workload"` and Job
/// `"tunnel-probe-{prefix}"`, matching each test's pre-extraction naming
/// exactly). Same "controller" pattern `assert_positive_control_round_trip`
/// above already uses for the round-trip half of each test; each `#[test]`
/// caller keeps its own name and doc comment, just delegating its body here.
fn assert_denied_by_deny_list(
    admin: &AdminSession,
    entry: &str,
    target: &str,
    workload_prefix: &str,
) -> Result<()> {
    let workload = format!("tunnel-{workload_prefix}-denied-workload");
    let token = mint_tunnel_token(admin, CHANNEL_TYPE, entry, &workload)?;
    let logs = run_tunnel_probe_job(&format!("tunnel-probe-{workload_prefix}"), &token, target)?;
    assert!(
        logs.contains("TUNNEL_DENIED status=403"),
        "a tunnel entry to a denied destination must be refused with exactly a 403 at the CONNECT \
         handshake -- TUNNEL_ERROR (a DNS/transport failure) must never be read as a denial -- \
         got: {logs}"
    );
    let denial_line = wait_for_audit_line(
        "connect",
        entry,
        &workload,
        "denied",
        Duration::from_secs(20),
    )
    .context(
        "expected a broker tunnel_audit deny-list denial line for this exact attempt \
         (principal=claims.sub is available here since a valid TYP_TUNNEL token's claims are \
         extracted before the deny-list check runs)",
    )?;
    // Task 11 fix round 1: the load-bearing pair. `reason=deny_list` rules
    // out a DNS failure; `dest=` the RESOLVED address (not the requested
    // authority/hostname) proves resolution genuinely happened before the
    // deny-list ran -- exactly what makes this test non-vacuous.
    assert!(
        denial_line.contains("reason=deny_list"),
        "expected reason=deny_list, not a DNS-failure masquerading as one -- got: {denial_line}"
    );
    assert!(
        denial_line.contains(&format!("dest={POSTGRES_RESOLVED_DEST}")),
        "expected the RESOLVED destination on the audit line (proving DNS resolution actually \
         happened before the deny-list ran), not the unresolved requested authority -- \
         got: {denial_line}"
    );

    assert_positive_control_round_trip(
        admin,
        &format!("tunnel-{workload_prefix}-control-workload"),
        &format!("tunnel-probe-{workload_prefix}-control"),
    )
}

/// T4/T5 (live proof, spec §4's third e2e bullet -- "a tunnel to the
/// database's real ClusterIP is denied"): `tunnel-postgres-ip`
/// (`broker.yaml`) names the cluster's own Postgres Service by its literal
/// ClusterIP (`postgres.yaml`'s pinned `spec.clusterIP`, 10.100.200.10,
/// inside `KUBECLAW_INTERNAL_RANGES`). A valid `TYP_TUNNEL` token naming
/// this entry is refused at connect time -- `connect.rs::resolve_and_check`
/// runs the SAME mandatory deny-list against a tunnel's target that a
/// Range/Host entry is subject to (T5); this is not a registration-time or
/// token-shape rejection (that is what
/// `a_tool_shaped_token_naming_the_same_entry_cannot_open_a_tunnel` above
/// already proves) -- the token here is real, named correctly, and still
/// refused, purely because of where it points.
#[test]
fn a_tunnel_to_the_databases_real_cluster_ip_is_denied() -> Result<()> {
    let _ring = keyring();
    let admin = admin_session()?;
    let _channel_type_guard = register_local_channel_type(
        &admin,
        CHANNEL_TYPE,
        &[CATALOG_ENTRY, POSTGRES_IP_ENTRY, POSTGRES_HOST_ENTRY],
    )?;

    assert_denied_by_deny_list(&admin, POSTGRES_IP_ENTRY, POSTGRES_IP_TARGET, "postgres-ip")
}

/// T4/T5 (live proof, spec §4's fourth e2e bullet -- "a hostname resolving
/// into a denied range is denied"): `tunnel-postgres-host` (`broker.yaml`)
/// names the SAME denied Postgres address as the test above, but by its
/// Kubernetes Service DNS name (`postgres.kubeclaw-e2e.svc.cluster.local`)
/// rather than a literal IP -- proving T4's "the target may be a hostname
/// resolved at connect time; every resolved address is checked" actually
/// holds for the deny-list, not just for an entry that names a denied IP
/// directly in the catalog.
///
/// Live confirmation this is really the deny-list refusing a *resolved*
/// address, not a DNS failure masquerading as one (this file's own
/// caution, correction 3, and the exact gap the coordinator's Task 11 fix
/// round 1 closed): `connect.rs::resolve_and_check`'s DNS-failure and
/// deny-list-failure paths used to produce an identical-shaped
/// `tunnel_audit` line (`decision=denied`, `dest=<unresolved authority>`),
/// which is why the FIRST version of this test (a plain `decision=denied`
/// assertion) would have passed just as vacuously against a broken
/// resolver as against a real refusal. `connect.rs`'s `CheckError` now
/// splits the two: this test asserts both `reason=deny_list` (not
/// `reason=dns_failed`) AND `dest=` the RESOLVED address
/// (`POSTGRES_RESOLVED_DEST`, not the unresolved `POSTGRES_HOST_TARGET`
/// authority this test dials) -- seeing the resolved IP on the audit line
/// is itself the live proof that DNS resolution happened before the
/// deny-list ever ran.
#[test]
fn a_hostname_resolving_into_a_denied_range_is_denied() -> Result<()> {
    let _ring = keyring();
    let admin = admin_session()?;
    let _channel_type_guard = register_local_channel_type(
        &admin,
        CHANNEL_TYPE,
        &[CATALOG_ENTRY, POSTGRES_IP_ENTRY, POSTGRES_HOST_ENTRY],
    )?;

    assert_denied_by_deny_list(
        &admin,
        POSTGRES_HOST_ENTRY,
        POSTGRES_HOST_TARGET,
        "postgres-host",
    )
}

/// B8, live: a channel type's own allowed_entries is a real, enforced
/// restriction on TOP of the broker catalog itself -- tunnel-postgres-ip
/// is a real Tunnel entry (broker.yaml), but this suite registers a
/// SECOND, more restrictive channel type naming only tunnel-echo, and
/// proves minting tunnel-postgres-ip through it is refused, with minting
/// tunnel-echo through the SAME type as the positive control.
///
/// Asserts on the refusal's stderr TEXT, not merely a non-zero exit --
/// `channel_token_routes.rs::mint_channel_token_route` refuses several
/// distinct shapes with a 400 (bad ttl_secs, an unknown channel type, a
/// catalog-unknown entry, ...), so a bare `!ok` alone would pass just as
/// well against a harness misconfiguration as against the allowed_entries
/// boundary this test exists to prove. The exact response body is
/// `"entries naming an id outside {channel_type:?}'s allowed_entries:
/// {outside:?}"`, surfaced verbatim by `kubeclaw-admin`'s `rejected: <body>`
/// wrapper (`rbac_error_message`) -- `"allowed_entries"` on stderr is
/// therefore unambiguous evidence of THIS refusal, not some other one.
#[test]
fn minting_an_entry_outside_the_channel_types_allowed_entries_is_refused_control_an_allowed_entry_succeeds(
) -> Result<()> {
    let admin = admin_session()?;
    let restricted_type = "tunnel-e2e-restricted";
    let _guard = register_local_channel_type(&admin, restricted_type, &[CATALOG_ENTRY])?;

    let out_path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-tunnel-outside-allowlist-{}",
        std::process::id()
    ));
    let created_instance = ensure_channel_instance_row("outside-allowlist-probe", restricted_type)?;
    let refused = run_admin_cli(
        &admin.admin_binary,
        &admin.admin_addr,
        &[
            "channel-token",
            "mint",
            "--channel-type",
            restricted_type,
            "--entry",
            POSTGRES_IP_ENTRY,
            "--workload",
            "outside-allowlist-probe",
            "--principal",
            "outside-allowlist-probe",
            "--token",
            &admin.token,
            "--credential-out",
            out_path.to_str().unwrap(),
        ],
        None,
    );
    if created_instance {
        drop_channel_instance_row("outside-allowlist-probe");
    }
    let (ok, _out, stderr) = refused?;
    let _ = std::fs::remove_file(&out_path);
    assert!(
        !ok,
        "minting a real catalog entry outside this channel type's own allowed_entries must be refused: {stderr}"
    );
    assert!(
        stderr.contains("allowed_entries") && stderr.contains(POSTGRES_IP_ENTRY),
        "refusal must be attributable to the allowed_entries boundary specifically, not some \
         other 400 -- got stderr: {stderr}"
    );

    // Control: the same channel type, naming the entry IT DOES allow, succeeds.
    let control_token = mint_tunnel_token(
        &admin,
        restricted_type,
        CATALOG_ENTRY,
        "outside-allowlist-control",
    )?;
    assert!(
        !control_token.is_empty(),
        "control: an allowed entry must mint successfully"
    );
    Ok(())
}

/// Deletes the channel instance it names when dropped (declare it AFTER the `ChannelTypeGuard`, so it drops first: a
/// channel type with an instance cannot be deleted).
struct ChannelInstanceGuard {
    admin_binary: std::path::PathBuf,
    admin_addr: String,
    token: String,
    id: String,
}

impl Drop for ChannelInstanceGuard {
    fn drop(&mut self) {
        let _ = run_admin_cli(
            &self.admin_binary,
            &self.admin_addr,
            &["channel-instance", "delete", &self.id, "--token", &self.token],
            None,
        );
    }
}

/// Creates a channel instance through the admin CLI and returns its one-time channel credential.
fn put_channel_instance(
    admin: &AdminSession,
    id: &str,
    channel_type: &str,
) -> Result<(ChannelInstanceGuard, String)> {
    let file = write_json_file(
        id,
        &serde_json::json!({"id": id, "type": channel_type, "config": {}}),
    );
    let out_path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-tunnel-instance-credential-{id}-{}",
        std::process::id()
    ));
    let result = run_admin_cli(
        &admin.admin_binary,
        &admin.admin_addr,
        &[
            "channel-instance",
            "put",
            "--file",
            file.to_str().unwrap(),
            "--token",
            &admin.token,
            "--credential-out",
            out_path.to_str().unwrap(),
        ],
        None,
    );
    let _ = std::fs::remove_file(&file);
    let (ok, _out, stderr) = result?;
    if !ok {
        let _ = std::fs::remove_file(&out_path);
        bail!("PUT channel-instance {id:?} failed: {stderr}");
    }
    let credential = std::fs::read_to_string(&out_path)
        .context("reading the channel credential from --credential-out")?;
    let _ = std::fs::remove_file(&out_path);
    let guard = ChannelInstanceGuard {
        admin_binary: admin.admin_binary.clone(),
        admin_addr: admin.admin_addr.clone(),
        token: admin.token.clone(),
        id: id.to_string(),
    };
    Ok((guard, credential.trim().to_string()))
}

/// #8: an adapter renews its own tunnel token on the blob listener (9001) with nothing but its channel credential,
/// and the renewed token opens a real tunnel through the broker (the audit line names the instance, which is the
/// renewed token's `workload` and `principal`). A wrong credential is refused and mints nothing.
#[test]
fn a_tunnel_token_renewed_through_the_blob_route_opens_a_tunnel() -> Result<()> {
    let _ring = keyring();
    let admin = admin_session()?;
    let channel_type = "tunnel-e2e-renew";
    let instance = "tunnel-renew-instance";
    let _type_guard = register_local_channel_type(&admin, channel_type, &[CATALOG_ENTRY])?;
    let (_instance_guard, credential) = put_channel_instance(&admin, instance, channel_type)?;

    let blob_pf = PortForward::start("coordinator", 9001)?;
    let url = format!("http://127.0.0.1:{}/v1/channel-token", blob_pf.local_port);
    let client = reqwest::blocking::Client::new();

    let refused = client
        .post(&url)
        .header("x-kubeclaw-channel-instance", instance)
        .header("x-kubeclaw-channel-credential", "not-the-credential")
        .send()?;
    assert_eq!(refused.status().as_u16(), 401, "a wrong credential must not renew");

    let resp = client
        .post(&url)
        .header("x-kubeclaw-channel-instance", instance)
        .header("x-kubeclaw-channel-credential", &credential)
        .json(&serde_json::json!({"ttl_secs": 600}))
        .send()?;
    assert_eq!(resp.status().as_u16(), 200, "renewal with the instance's own credential");
    let body: serde_json::Value = resp.json()?;
    let renewed = body["token"].as_str().context("renewal response carried no token")?.to_string();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs() as i64;
    let expires_at = body["expires_at"].as_i64().context("no expires_at")?;
    assert!((expires_at - (now + 600)).abs() <= 30, "expires_at {expires_at} not ~now+600");

    let logs = run_tunnel_probe_job("tunnel-probe-renewed", &renewed, TUNNEL_TARGET)?;
    assert!(
        logs.contains("TUNNEL_OK: kubeclaw-tunnel-probe"),
        "the renewed token must open a tunnel to tcp-echo -- got: {logs}"
    );
    wait_for_audit_line("connect", CATALOG_ENTRY, instance, "allowed", Duration::from_secs(20))
        .context("expected a tunnel_audit ESTABLISHMENT line naming the renewed token's instance")?;
    Ok(())
}
