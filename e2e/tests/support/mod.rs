// e2e/tests/support/mod.rs
//
// `#![allow(dead_code)]`: this module is a shared helper surface for any
// *future* e2e test binary (its own doc comment below), not only for
// `turn.rs`, the sole binary that `mod`s it in today. A brand-new
// `tests/*.rs` file is free to add `mod support;` and use
// `wait_for_deployment`/`mint`/`kubectl_apply`/`RolloutOutcome` without
// this module growing a second copy of them -- but until that binary
// exists, rustc (and `cargo clippy -- -D warnings`, Step 11) sees them as
// unused from `turn.rs`'s point of view and denies the build on a lint
// this module's own stated purpose makes a false positive.
#![allow(dead_code)]

pub mod device;
/// Shared pieces of the three-replica HA suite (`ha_*.rs`).
pub mod ha;
/// Active coordinator replicas for the 2-replica HA smoke tests.
pub mod replicas;
/// The overlay's test-only coordinator tick knobs and the e2e waits derived from them.
pub mod ticks;

mod backend;
#[allow(unused_imports)]
pub use backend::{
    await_vehicle, current_backend, current_exe_stem, ensure_backend, ensure_policy, exe_stem_of, heal_default_backend, is_backend_owner,
    policy_present, should_heal, BACKEND_OWNER_BINARIES, POLICY_CM, POLICY_JSON,
};

mod adoption;
mod probe;
#[allow(unused_imports)]
pub use probe::{contain_script, exec_command, exec_tail, first_probe_in_process, parse_exec_output, probe, probe_exec, probe_exec_bounded, sweep_standing_probe_pods, wrap_script, yaml_dq, DONE_SENTINEL, ProbeSpec, PROBE_POD_LABEL};
mod seed_host;

/// The e2e Postgres credentials, in one place: the in-cluster URL the seed argv builders carry and the loopback URL of a port-forward.
const E2E_PG_CREDENTIALS: &str = "kubeclaw:kubeclaw-e2e-password";
fn pg_url_in_cluster() -> String {
    format!("postgres://{E2E_PG_CREDENTIALS}@postgres.{NAMESPACE}.svc.cluster.local:5432/kubeclaw")
}
pub(crate) fn pg_url_host(local_port: u16) -> String {
    format!("postgres://{E2E_PG_CREDENTIALS}@127.0.0.1:{local_port}/kubeclaw")
}
#[allow(unused_imports)]
pub use seed_host::{credential_from_logs, forward_needs_recreate, host_seed_argv};
#[allow(unused_imports)]
pub use adoption::{
    adopt_needs_settle, keyring_adoption, rollout_settled, rollout_timeout_for, BringUpReason, KeyringDecision, RolloutStatus, KEYRING_MARKER,
};

use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use kubeclaw_broker::{CredentialId, KeyRing};

pub const NAMESPACE: &str = "kubeclaw-e2e";

/// The default minikube profile / kubectl context (`e2e/harness-lib.sh`: `PROFILE="${KUBECLAW_E2E_PROFILE:-kubeclaw-e2e}"`);
/// a test in `kube_context_pin.rs` keeps the two defaults equal.
pub const DEFAULT_KUBE_CONTEXT: &str = "kubeclaw-e2e";

/// The kubectl context every command is pinned to: `KUBECLAW_E2E_PROFILE` or [`DEFAULT_KUBE_CONTEXT`]. minikube names the
/// context after the profile, so this is also the `-p` argument of every minikube call.
pub fn kube_context() -> String {
    std::env::var("KUBECLAW_E2E_PROFILE")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_KUBE_CONTEXT.to_string())
}

/// Refuses unless every command is pinned to the dedicated e2e cluster: the context is [`DEFAULT_KUBE_CONTEXT`] (or a `kubeclaw-e2e-*`
/// shard profile) and never the local install. For cleanup that deletes rows or Jobs cluster-wide.
pub fn assert_e2e_cluster() -> Result<()> {
    let ctx = kube_context();
    ensure_e2e_context(&ctx)
}

pub fn ensure_e2e_context(ctx: &str) -> Result<()> {
    if ctx == DEFAULT_KUBE_CONTEXT || ctx.starts_with("kubeclaw-e2e-") {
        return Ok(());
    }
    bail!("HARNESS_BROKEN: destructive cleanup refused: the kubectl context {ctx:?} is not a dedicated e2e cluster (kubeclaw-e2e or kubeclaw-e2e-*)")
}

/// The e2e overlay (repo-relative) of the active profile, as `harness-lib.sh`'s `harness_overlay_dir` picks it from
/// `KUBECLAW_E2E_COORDINATOR_REPLICAS`: `e2e/manifests` for 1 (or unset), `e2e/manifests-replicas` for 2, `e2e/manifests-ha` for 3
/// (the HA profile); any other value is refused, as the harness refuses it.
/// Every test that re-applies the overlay (or layers a component over it) must use this one: applying `e2e/manifests` over the HA
/// profile turns its coordinator back into one single-mode replica with `Recreate` (R11b triage: egress_cni did, mid-gate).
pub fn profile_overlay_dir() -> Result<&'static str> {
    overlay_dir_for(
        std::env::var("KUBECLAW_E2E_COORDINATOR_REPLICAS").ok().as_deref(),
        std::env::var("KUBECLAW_E2E_DATA_PLANE").ok().as_deref(),
    )
}

/// The mapping behind [`profile_overlay_dir`] (pinned against `harness_overlay_dir` by harness_safety). Unset or empty replicas is 1;
/// unset or empty `data_plane` is `rust`. `envoy` selects `e2e/manifests-envoy` and only runs on the single-replica profile.
pub fn overlay_dir_for(replicas: Option<&str>, data_plane: Option<&str>) -> Result<&'static str> {
    let envoy = match data_plane.filter(|v| !v.is_empty()).unwrap_or("rust") {
        "rust" => false,
        "envoy" => true,
        other => bail!("HARNESS_BROKEN: KUBECLAW_E2E_DATA_PLANE={other:?} must be rust or envoy"),
    };
    let replicas = replicas.filter(|v| !v.is_empty()).unwrap_or("1");
    if envoy && replicas != "1" {
        bail!("HARNESS_BROKEN: KUBECLAW_E2E_DATA_PLANE=envoy runs on the single-replica profile only");
    }
    Ok(match replicas {
        "1" if envoy => "e2e/manifests-envoy",
        "1" => "e2e/manifests",
        "2" => "e2e/manifests-replicas",
        "3" => "e2e/manifests-ha",
        other => bail!("HARNESS_BROKEN: KUBECLAW_E2E_COORDINATOR_REPLICAS={other:?} must be 1, 2 or 3"),
    })
}

/// The directory the harness applies for `overlay` (one of [`overlay_dir_for`]'s results; `harness_layer_dir`, pinned by harness_safety):
/// its `with-hubble` layer (the overlay plus the Cilium flow reader) unless `hubble` is `0`. An unset or empty knob is on.
pub fn layer_dir_for(overlay: &str, hubble: Option<&str>) -> Result<String> {
    match hubble.filter(|v| !v.is_empty()).unwrap_or("1") {
        "1" => Ok(overlay.replacen("e2e/", "e2e/with-hubble/", 1)),
        "0" => Ok(overlay.to_string()),
        other => bail!("HARNESS_BROKEN: KUBECLAW_E2E_HUBBLE={other:?} must be 0 or 1"),
    }
}

/// [`layer_dir_for`] with the environment's `KUBECLAW_E2E_HUBBLE`: what to render when re-applying `overlay` to the live cluster, so the
/// flow reader's coordinator env and ingress rule are not stripped by a three-way apply of the bare overlay.
pub fn layer_of(overlay: &str) -> Result<String> {
    layer_dir_for(overlay, std::env::var("KUBECLAW_E2E_HUBBLE").ok().as_deref())
}

/// Whether the cluster already carries a WORKING flow reader: never with `KUBECLAW_E2E_HUBBLE=0` (the old apply-and-clean path must
/// run, so a reader left by a failed run is removed), otherwise the DaemonSet exists and the coordinator carries the reader's env.
pub fn reader_preinstalled(hubble: Option<&str>, ds_exists: bool, coordinator_has_env: bool) -> bool {
    hubble.filter(|v| !v.is_empty()).unwrap_or("1") != "0" && ds_exists && coordinator_has_env
}

/// [`reader_preinstalled`] read from the environment and the live cluster.
pub fn flow_reader_installed() -> bool {
    let ds = kubectl(&["-n", "kubeclaw-flow-reader", "get", "ds", "kubeclaw-flow-reader", "-o", "name"]).is_ok();
    let env = kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "deployment/coordinator",
        "-o",
        "jsonpath={.spec.template.spec.containers[0].env[?(@.name==\"KUBECLAW_FLOW_READER_SERVICE_ACCOUNT\")].name}",
    ])
    .map(|o| !o.trim().is_empty())
    .unwrap_or(false);
    reader_preinstalled(std::env::var("KUBECLAW_E2E_HUBBLE").ok().as_deref(), ds, env)
}

/// The probe Job the credential-position style tests run: a workload-labelled pod in the e2e namespace that mounts the minted
/// token Secret `token_secret` at /var/run/kubeclaw (file `token`) and runs `script` under `sh -c` (curl 8.10.1, cluster DNS).
pub fn workload_probe_job(name: &str, token_secret: &str, script: &str) -> String {
    format!(
        r#"apiVersion: batch/v1
kind: Job
metadata:
  name: {name}
  namespace: kubeclaw-e2e
  labels: {{ kubeclaw.io/workload: "true" }}
spec:
  backoffLimit: 0
  activeDeadlineSeconds: 90
  ttlSecondsAfterFinished: 300
  template:
    metadata:
      labels: {{ kubeclaw.io/workload: "true" }}
    spec:
      restartPolicy: Never
      automountServiceAccountToken: false
      dnsPolicy: "None"
      dnsConfig: {{ nameservers: ["10.96.0.53"] }}
      containers:
        - name: probe
          image: curlimages/curl:8.10.1
          command: ["/bin/sh", "-c"]
          args:
            - |
{script_indented}
          volumeMounts: [ {{ name: token, mountPath: /var/run/kubeclaw, readOnly: true }} ]
      volumes: [ {{ name: token, secret: {{ secretName: {token_secret} }} }} ]
"#,
        script_indented = script.lines().map(|l| format!("              {l}")).collect::<Vec<_>>().join("\n"),
    )
}

/// True when `KUBECLAW_E2E_DATA_PLANE` is exactly `envoy` (the profile `harness_overlay_dir` maps to `e2e/manifests-envoy`).
pub fn data_plane_is_envoy() -> bool {
    data_plane_is_envoy_value(std::env::var("KUBECLAW_E2E_DATA_PLANE").ok().as_deref())
}

/// The pure part of [`data_plane_is_envoy`]: only the exact value `envoy` (no case folding, no trimming).
pub fn data_plane_is_envoy_value(value: Option<&str>) -> bool {
    value == Some("envoy")
}

/// The fixture subnet prefix the overlays are written against (`HARNESS_FIXTURE_SUBNET` in harness-lib.sh).
pub const FIXTURE_SUBNET_PREFIX: &str = "192.168.58";

/// harness-lib.sh's `harness_render_rewrite` for a profile whose `KUBECLAW_E2E_SUBNET` is `subnet` (`a.b.c.0/24`, unset = fixture): every
/// `192.168.58.` becomes the profile's own prefix. harness_safety pins this against the shell function, same inputs, same output.
pub fn rewrite_fixture_subnet(text: &str, subnet: Option<&str>) -> String {
    let prefix = subnet.and_then(|s| s.strip_suffix(".0/24")).unwrap_or(FIXTURE_SUBNET_PREFIX);
    if prefix == FIXTURE_SUBNET_PREFIX {
        text.to_string()
    } else {
        text.replace(&format!("{FIXTURE_SUBNET_PREFIX}."), &format!("{prefix}."))
    }
}

/// Renders `rel_dir` (repo-relative) with the pinned kubectl and applies the profile's subnet rewrite (`KUBECLAW_E2E_SUBNET`), exactly
/// what `harness_apply_kustomization` applies. Every test that applies an overlay to the live cluster must go through this, never
/// through a bare `kustomize()`: the unrewritten fixture addresses would be written into a shard profile.
pub fn render_overlay(rel_dir: &str) -> Result<String> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..").canonicalize().context("repo root")?;
    let out = kubectl_cmd().args(["kustomize", rel_dir]).current_dir(root).output().context("spawning kubectl kustomize")?;
    ensure!(out.status.success(), "kubectl kustomize {rel_dir} failed: {}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8(out.stdout)?;
    Ok(rewrite_fixture_subnet(&text, std::env::var("KUBECLAW_E2E_SUBNET").ok().as_deref()))
}

/// `kubectl apply -f -` of rendered objects, each in its own namespace.
pub fn apply_rendered(yaml: &str) -> Result<()> {
    let mut child = kubectl_cmd()
        .args(["apply", "-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawning kubectl apply")?;
    child.stdin.take().expect("stdin was piped").write_all(yaml.as_bytes())?;
    let out = child.wait_with_output()?;
    ensure!(out.status.success(), "kubectl apply failed: {}", String::from_utf8_lossy(&out.stderr));
    Ok(())
}

/// The coordinator mode `dir`'s overlay runs (`harness_overlay_mode`): `single` for `e2e/manifests`, `active` for the others.
pub fn overlay_mode_of(dir: &str) -> &'static str {
    if dir == "e2e/manifests" || dir == "e2e/manifests-envoy" {
        "single"
    } else {
        "active"
    }
}

/// What `dir`'s overlay declares for the coordinator Deployment: `(spec.replicas, spec.strategy.type)`. The 2-replica overlay keeps
/// the base's `Recreate`; only the HA overlay (`deploy/components/coordinator-ha`) rolls.
pub fn overlay_shape_of(dir: &str) -> (u32, &'static str) {
    match dir {
        "e2e/manifests-replicas" => (2, "Recreate"),
        "e2e/manifests-ha" => (3, "RollingUpdate"),
        _ => (1, "Recreate"),
    }
}

/// Refuses (HARNESS_BROKEN) when the live coordinator is not the one [`profile_overlay_dir`] runs: its mode, its replica count or its
/// rollout strategy differ. A re-apply of the overlay would then flip them mid-test (a mode switch needs a full stop,
/// `harness_full_stop_on_mode_switch`; a 2-replica run against the HA cluster would silently turn it into 2 replicas with
/// `Recreate`); it usually means the test runs with the wrong `KUBECLAW_E2E_COORDINATOR_REPLICAS` for this cluster.
pub fn ensure_overlay_matches_live_mode() -> Result<&'static str> {
    let dir = profile_overlay_dir()?;
    let live = kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "deployment/coordinator",
        "-o",
        "jsonpath={.spec.template.spec.containers[0].env[?(@.name==\"KUBECLAW_COORDINATOR_MODE\")].value}|{.spec.replicas}|{.spec.strategy.type}",
    ])?;
    let mut f = live.trim().splitn(3, '|');
    let mode = match f.next().unwrap_or("") {
        "" => "single",
        m => m,
    };
    let replicas = f.next().unwrap_or("");
    let strategy = f.next().unwrap_or("");
    let (want_replicas, want_strategy) = overlay_shape_of(dir);
    if mode != overlay_mode_of(dir) || replicas != want_replicas.to_string() || strategy != want_strategy {
        bail!(
            "HARNESS_BROKEN: the live coordinator runs mode `{mode}`, {replicas} replica(s), strategy `{strategy}` but the profile overlay \
             {dir} (KUBECLAW_E2E_COORDINATOR_REPLICAS={:?}) declares mode `{}`, {want_replicas} replica(s), `{want_strategy}`; \
             re-applying it would change them mid-test. Run with the profile's KUBECLAW_E2E_COORDINATOR_REPLICAS.",
            std::env::var("KUBECLAW_E2E_COORDINATOR_REPLICAS").ok(),
            overlay_mode_of(dir)
        );
    }
    Ok(dir)
}

/// The directory holding the port-forward PID file: `KUBECLAW_E2E_RUN_DIR`, else
/// `${XDG_RUNTIME_DIR:-${TMPDIR:-/tmp}}/kubeclaw-e2e-<uid>-<profile>` -- the identical derivation as `harness-lib.sh`
/// (an empty variable counts as unset). Pure so a test can compare it with the shell for any inputs.
pub fn run_dir_for(
    run_dir: Option<std::ffi::OsString>,
    xdg_runtime_dir: Option<std::ffi::OsString>,
    tmpdir: Option<std::ffi::OsString>,
    uid: u32,
    profile: &str,
) -> std::path::PathBuf {
    let nonempty = |v: Option<std::ffi::OsString>| v.filter(|v| !v.is_empty());
    if let Some(d) = nonempty(run_dir) {
        return std::path::PathBuf::from(d);
    }
    let base = nonempty(xdg_runtime_dir)
        .or_else(|| nonempty(tmpdir))
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp"));
    base.join(format!("kubeclaw-e2e-{uid}-{profile}"))
}

/// The file the harness scripts read to stop the port-forwards a previous run left behind (`harness-lib.sh`
/// `PID_FILE`): one PID per line, appended by [`PortForward::start_in`].
pub fn port_forward_pid_file() -> std::path::PathBuf {
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    run_dir_for(
        std::env::var_os("KUBECLAW_E2E_RUN_DIR"),
        std::env::var_os("XDG_RUNTIME_DIR"),
        std::env::var_os("TMPDIR"),
        uid,
        &kube_context(),
    )
    .join("port-forward.pids")
}

/// Best effort (never fails a test): appends `pid\n` in ONE write to the PID file, in a 0700 directory that must not be a
/// symlink and must be owned by this uid; the file is opened O_NOFOLLOW.
fn record_port_forward_pid(pid: u32) {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
    let file = port_forward_pid_file();
    let Some(dir) = file.parent() else { return };
    let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir);
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    match std::fs::symlink_metadata(dir) {
        Ok(md) if md.is_dir() && md.uid() == uid => {}
        _ => return,
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&file)
    {
        let _ = f.write_all(format!("{pid}\n").as_bytes());
    }
}

/// The ONLY place a `kubectl` process is built: pinned to [`kube_context`] so a changed shared current-context
/// (another agent's `kubectl config use-context`) cannot redirect a test to another cluster.
pub fn kubectl_cmd() -> Command {
    let mut cmd = Command::new("kubectl");
    cmd.args(["--context", &kube_context()]);
    cmd
}
// Every e2e run shares this one namespace on the live cluster, so two
// runs launched at once still corrupt each other -- namespace-per-run
// would fix that but is out of scope for M2b task 1. `scripts/test.sh`'s
// flock guard (repo root) only serialises `cargo test` invocations on one
// machine; it does not, and cannot, fix concurrent e2e runs against a
// shared cluster.
// The active kid lives inside the keyring the test generates and seeds into the
// `broker-signing-key` Secret -- it is NOT configured by env var on either the
// broker or the coordinator (M1 removed that variable deliberately; the file is
// the single source of truth). `KeyRing::generate(kid)` below fixes it.
pub const SIGNING_KID: &str = "e2e-kid-1";

/// Renders a kustomization directory (repo-relative) with `kubectl kustomize`; needs no cluster. Shared by the
/// cluster-free `install_render.rs` and the cluster test `install_e2e.rs::production_overlay_passes_a_server_side_dry_run`.
pub fn kustomize(rel_path: &str) -> String {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..").canonicalize().expect("repo root");
    let out = kubectl_cmd()
        .args(["kustomize", rel_path])
        .current_dir(root)
        .output()
        .expect("failed to spawn kubectl kustomize -- is kubectl on PATH?");
    assert!(
        out.status.success(),
        "kubectl kustomize {rel_path} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("kustomize output is valid UTF-8")
}

/// Shared body for `kubectl`/`kubectl_run_rm` below -- the two differ in
/// exactly one thing (the child's stdin), so this is the one place that
/// spawns the process and checks its exit status (quality-review round 2,
/// finding #5: the two were previously a verbatim duplicate of each other
/// except for that one field).
fn kubectl_with_stdin(args: &[&str], stdin: Stdio) -> Result<String> {
    let out = kubectl_cmd()
        .args(args)
        .stdin(stdin)
        .output()
        .context("failed to spawn kubectl - is it on PATH?")?;
    if !out.status.success() {
        bail!(
            "kubectl {:?} failed ({}): {}",
            args,
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn kubectl(args: &[&str]) -> Result<String> {
    // `Stdio::inherit()`: `Command::output()`'s own documented default for
    // stdin when left unconfigured -- spelled out explicitly here now that
    // this shares a body with `kubectl_run_rm`'s deliberately different
    // choice below.
    kubectl_with_stdin(args, Stdio::inherit())
}

/// Same contract as `kubectl` above, but for a `kubectl run --rm -i ...`
/// invocation specifically: `kubectl`'s inherited stdin blocks a `-i`
/// attach waiting for THIS process's stdin to reach EOF -- which, under
/// this harness, it never does (the exact hang `seed_e2e_fixture`'s own
/// doc comment above documents finding, confirmed directly: `kubectl get
/// pod` showed `Succeeded` while `.output()` sat blocked for 13+ minutes).
/// An explicit null stdin closes immediately, so kubectl's own exit
/// follows the pod's, the same fix every `seed_e2e_*` function already
/// applies inline -- extracted here so a second `-i` caller (the install
/// e2e DNS probe pods) doesn't inline it a second time.
pub fn kubectl_run_rm(args: &[&str]) -> Result<String> {
    kubectl_with_stdin(args, Stdio::null())
}

pub fn kubectl_apply(yaml: &str) -> Result<()> {
    kubectl_apply_in(NAMESPACE, yaml)
}

/// `kubectl apply -n <namespace> -f -` (the G6a capability lives in its OWN namespace).
pub fn kubectl_apply_in(namespace: &str, yaml: &str) -> Result<()> {
    use std::io::Write;
    let mut child = kubectl_cmd()
        .args(["apply", "-n", namespace, "-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn kubectl apply")?;
    child
        .stdin
        .take()
        .expect("stdin was piped")
        .write_all(yaml.as_bytes())
        .context("failed to write manifest to kubectl stdin")?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!(
            "kubectl apply failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}

pub fn create_binary_secret(secret_name: &str, key: &str, bytes: &[u8]) -> Result<()> {
    let _ = kubectl_cmd()
        .args([
            "delete",
            "secret",
            secret_name,
            "-n",
            NAMESPACE,
            "--ignore-not-found",
        ])
        .output();
    let path = std::env::temp_dir().join(format!("kubeclaw-e2e-turn-{}-{key}", std::process::id()));
    std::fs::write(&path, bytes).context("failed to write temp file for kubectl create secret")?;
    let status = kubectl_cmd()
        .args([
            "create",
            "secret",
            "generic",
            secret_name,
            "-n",
            NAMESPACE,
            "--from-file",
            &format!("{key}={}", path.display()),
        ])
        .status()
        .context("failed to spawn kubectl create secret")?;
    let _ = std::fs::remove_file(&path);
    if !status.success() {
        bail!("kubectl create secret {secret_name} failed");
    }
    Ok(())
}

/// Same as `create_binary_secret`, but for a Secret carrying several keys
/// at once -- `channel-web-credentials` (M2c Task 8) needs both `credential`
/// (the gRPC session credential) and `token` (the broker capability token,
/// now minted via `kubeclaw-admin channel-token mint` -- piece B, B5/B8) in
/// the one Secret channel-web's manifest mounts twice, at two different
/// paths.
pub fn create_binary_secret_multi(secret_name: &str, entries: &[(&str, &[u8])]) -> Result<()> {
    let _ = kubectl_cmd()
        .args([
            "delete",
            "secret",
            secret_name,
            "-n",
            NAMESPACE,
            "--ignore-not-found",
        ])
        .output();
    let mut paths = Vec::new();
    let mut from_file_args = Vec::new();
    for (key, bytes) in entries {
        let path =
            std::env::temp_dir().join(format!("kubeclaw-e2e-multi-{}-{key}", std::process::id()));
        std::fs::write(&path, bytes)
            .context("failed to write temp file for kubectl create secret")?;
        from_file_args.push(format!("{key}={}", path.display()));
        paths.push(path);
    }
    let mut args: Vec<String> = vec![
        "create".into(),
        "secret".into(),
        "generic".into(),
        secret_name.into(),
        "-n".into(),
        NAMESPACE.into(),
    ];
    for f in &from_file_args {
        args.push("--from-file".into());
        args.push(f.clone());
    }
    let status = kubectl_cmd()
        .args(&args)
        .status()
        .context("failed to spawn kubectl create secret")?;
    for path in &paths {
        let _ = std::fs::remove_file(path);
    }
    if !status.success() {
        bail!("kubectl create secret {secret_name} failed");
    }
    Ok(())
}

/// Generates a fresh KeyRing, seeds it as `broker-signing-key`, and waits for
/// both the broker and coordinator Deployments to roll out -- they mount the
/// identical Secret (see e2e/manifests/coordinator.yaml's comment on why one
/// shared keyring, not two independently generated ones).
///
/// Task 10 fix, found by actually running this against a live cluster: a
/// Secret mounted via `subPath` (both broker.yaml and coordinator.yaml use
/// this, and document why: kubelet never live-refreshes a subPath mount
/// for an already-running pod) does NOT trigger a Deployment rollout on its
/// own. This function's original form recreated the Secret and then merely
/// *waited* for `rollout status` -- which is a no-op success against pods
/// that were already Ready, so it silently returned `Ok` without the
/// running broker or coordinator ever actually picking up the new key.
/// That is invisible the first time this runs against a freshly created,
/// not-yet-started Deployment (cluster-up.sh deliberately leaves both
/// Pods in `ContainerCreating`, so the *first* rollout is real) -- but
/// egress.rs's own equivalent (`bring_up_broker`) already brings the
/// broker up with ITS OWN generated key before this ever runs (cargo runs
/// `tests/*.rs` binaries one after another in the same `cargo test`
/// invocation), so by the time this function seeds a second, different
/// key, the broker Pod is already Ready and never remounts it -- broker
/// and coordinator end up signing/verifying against two different keys,
/// which surfaces downstream as every capability token failing
/// verification with `InvalidSignature`. `rollout restart` forces an
/// actual new Pod for both Deployments every time, so the Secret just
/// written is always what gets mounted, regardless of prior state.
/// Widens `tool_manifest`'s image CHECK, in the e2e database only, to also
/// accept the locally-built `:e2e` images `cluster-up.sh` produces.
///
/// The shipped constraint (0003_registry.sql) requires a real `@sha256:`
/// digest on every registered tool image -- a supply-chain control, so that
/// what a Job runs cannot be swapped underneath its manifest by re-pushing
/// a tag. `cluster-up.sh` builds its images straight into minikube's docker
/// daemon, where they have no registry digest to name, so the e2e fixtures
/// genuinely cannot satisfy it.
///
/// This was briefly a migration (`0009_tool_manifest_allow_e2e_tag.sql`),
/// which was the wrong trade: it put a permanent hole in EVERY real install
/// -- anything tagged `:e2e` bypassing the digest requirement -- to spare a
/// test fixture. Applying it here instead confines the relaxation to this
/// throwaway database, and
/// `tool_manifest_requires_a_real_digest_and_rejects_every_floating_tag`
/// (crates/store/tests/migrations.rs) holds the shipped constraint strict.
///
/// Idempotent: every test binary calls this once at start-up, against a
/// database the previous run may already have altered.
fn relax_tool_image_check_for_local_images() -> Result<()> {
    psql_scalar(
        "ALTER TABLE tool_manifest DROP CONSTRAINT IF EXISTS tool_manifest_image_check; \
         ALTER TABLE tool_manifest ADD CONSTRAINT tool_manifest_image_check \
         CHECK (image LIKE '%@sha256:%' OR image LIKE '%:e2e'); \
         ALTER TABLE sandbox_manifest DROP CONSTRAINT IF EXISTS sandbox_manifest_image_check; \
         ALTER TABLE sandbox_manifest ADD CONSTRAINT sandbox_manifest_image_check \
         CHECK (image LIKE '%@sha256:%' OR image LIKE '%:e2e')",
    )
    .context("failed to widen tool_manifest's and sandbox_manifest's image CHECKs for locally-built e2e images")?;
    Ok(())
}

/// A value unique across processes and calls: the new keyring generation.
fn new_generation() -> String {
    format!("{}-{}", std::process::id(), unique("g"))
}

pub fn bring_up_broker_and_coordinator() -> Result<KeyRing> {
    let keyring = KeyRing::generate(SIGNING_KID);
    let json = keyring
        .to_json()
        .context("failed to serialise the freshly generated KeyRing")?;
    create_binary_secret("broker-signing-key", "keyring.json", json.as_bytes())?;
    // The marker (D7): the same new value on the Secret and on both pod templates. Patching the template (instead of
    // `rollout restart`) both rolls the pods and records which key they were started with.
    let generation = new_generation();
    kubectl(&[
        "-n",
        NAMESPACE,
        "annotate",
        "secret",
        "broker-signing-key",
        &format!("{KEYRING_MARKER}={generation}"),
        "--overwrite",
    ])
    .context("failed to write the keyring generation marker on the broker-signing-key Secret")?;
    let patch = format!(
        r#"{{"spec":{{"template":{{"metadata":{{"annotations":{{"{KEYRING_MARKER}":"{generation}"}}}}}}}}}}"#
    );
    for d in ["broker", "coordinator"] {
        kubectl(&[
            "-n",
            NAMESPACE,
            "patch",
            &format!("deployment/{d}"),
            "--type",
            "merge",
            "-p",
            &patch,
        ])
        .with_context(|| format!("failed to roll the {d} Deployment onto the freshly seeded signing key"))?;
    }

    // Task 8 fix, found by actually running capability.rs repeatedly against
    // a live cluster: `rollout status` reporting success only means the NEW
    // ReplicaSet is fully available -- it does NOT wait for the OLD pod to
    // finish terminating. Observed directly: the old broker/coordinator pod
    // sat `Terminating` for 80+ seconds (well past a normal grace period,
    // apparently backed up by this same harness's own repeated rapid
    // restarts) while a brand new pod was already `Running`, so two
    // generations answered the Service simultaneously. Every existing e2e
    // suite tolerates that window because broker and coordinator are always
    // restarted together and stay mutually consistent even mid-transition
    // -- but a capability (Task 8) independently fetches and CACHES a copy
    // of the broker's verify-only keys, so a request that happens to hit the
    // NEW coordinator (signs with the new key) after the capability's cache
    // was refreshed against the OLD, still-answering broker pod fails
    // signature verification for real, and refresh-on-unknown-kid cannot
    // save it -- this harness reuses the same `kid` on every regenerate
    // (unlike a real `KeyRing::rotate`, which always mints a new one), so
    // the mismatch looks like "known kid, wrong key" rather than "unknown
    // kid". Waiting here for the OLD generation to fully disappear is what
    // makes "this function returned" mean "there is exactly one broker and
    // one coordinator answering", which every caller already assumes.
    // Extracted into `wait_for_rollout_stable` (M2d Task 7 fix round 1) so
    // any OTHER caller restarting broker/coordinator/an adapter mid-test
    // gets the identical guarantee, not just this bring-up path.
    wait_for_rollout_stable("broker", "app=broker", Duration::from_secs(120), Duration::from_secs(60))
        .context("broker never became ready (and stayed the only generation answering) after its signing-key Secret was seeded")?;
    wait_for_rollout_stable(
        "coordinator",
        "app=coordinator",
        Duration::from_secs(180),
        Duration::from_secs(60),
    )
    .context("coordinator never became ready (and stayed the only generation answering) after its signing-key Secret was seeded")?;

    // After the coordinator is up, since it is what runs the migrations
    // this statement then alters, and before any test seeds a fixture.
    relax_tool_image_check_for_local_images()?;
    restart_key_caching_capabilities()?;
    Ok(keyring)
}

/// The capability Deployments that fetch and CACHE the broker's verify-only keys. A bring-up regenerates the ring under the SAME kid
/// (see above), so a running capability keeps the old key for a known kid and rejects every new token with `InvalidSignature` until
/// it restarts: every later test file on the shard then sees `unknown tool echo__*`. Restart the ones that exist, after the new broker
/// and coordinator are the only generation answering.
const KEY_CACHING_CAPABILITIES: [&str; 4] = ["capability-echo", "capability-summarise", "capability-auth-proxy", "capability-external"];

fn restart_key_caching_capabilities() -> Result<()> {
    for d in KEY_CACHING_CAPABILITIES {
        let present = kubectl(&["-n", NAMESPACE, "get", "deployment", d, "--ignore-not-found", "-o", "name"])?;
        if present.trim().is_empty() {
            continue;
        }
        kubectl(&["-n", NAMESPACE, "rollout", "restart", &format!("deployment/{d}")])
            .with_context(|| format!("failed to restart {d} onto the new signing key"))?;
        wait_for_rollout_stable(d, &format!("app={d}"), Duration::from_secs(120), Duration::from_secs(60))
            .with_context(|| format!("{d} never became ready after the signing-key bring-up"))?;
    }
    Ok(())
}

/// Makes sure the coordinator is listening, for tests that only need it up and
/// never called `bring_up_broker_and_coordinator` themselves. `cluster-up.sh`
/// deliberately does not wait for the coordinator/broker (the broker-signing-key
/// Secret does not exist until that helper creates it), so a binary that runs
/// first after cluster-up would otherwise hit a coordinator that never binds.
/// Idempotent per process, and a no-op when the coordinator is already Ready so
/// it never restarts a control plane another test brought up.
pub fn ensure_control_plane() -> Result<()> {
    use std::sync::OnceLock;
    static DONE: OnceLock<std::result::Result<(), String>> = OnceLock::new();
    DONE.get_or_init(|| {
        with_housekeeping(ensure_control_plane_inner).map_err(|e| format!("{e:#}"))
    })
    .clone()
    .map_err(|e| anyhow::anyhow!("failed to bring up broker + coordinator: {e}"))
}

fn ensure_control_plane_inner() -> Result<()> {
    (|| -> std::result::Result<(), String> {
        // A failed probe must fail the ensure with its real cause, never read as "not ready".
        let ready = kubectl(&[
            "-n",
            NAMESPACE,
            "get",
            "deployment",
            "coordinator",
            "-o",
            "jsonpath={.status.readyReplicas}",
        ])
        .map_err(|e| format!("could not read the coordinator's readyReplicas: {e:#}"))?;
        // An empty value is kubectl's real answer for zero ready replicas; >= 1 tolerates a surge rollout.
        if ready.trim().parse::<u32>().unwrap_or(0) >= 1 {
            // Postgres may have restarted since the binary that last brought the control plane up, and the
            // coordinator's migrations then put the strict image CHECK back: relax it here too, so no
            // binary's fixtures depend on which binary ran first.
            return relax_tool_image_check_for_local_images().map_err(|e| format!("{e:#}"));
        }
        bring_up_broker_and_coordinator()
            .map(|_| ())
            .map_err(|e| format!("{e:#}"))
    })()
    .map_err(|e| anyhow::anyhow!(e))
}

/// The one-per-process housekeeping around a control-plane readiness step, in this order: SWEEP (standing probe pods left by dead runs,
/// deleted by label), then `ready` (readiness / bring-up), then HEAL (restore the default secret backend and policy a crashed
/// owner file left changed; owner binaries are excluded). Both `ensure_control_plane` and `adopt_or_bring_up` go through here, so every
/// binary that touches the control plane gets it exactly once whichever door it enters by.
fn with_housekeeping<T>(ready: impl FnOnce() -> Result<T>) -> Result<T> {
    use std::sync::{Once, OnceLock};
    static SWEPT: Once = Once::new();
    static HEALED: OnceLock<std::result::Result<(), String>> = OnceLock::new();
    SWEPT.call_once(sweep_standing_probe_pods);
    let out = ready()?;
    // Owner binaries (secret_backends, capability_user_credentials) set the state they need themselves and never heal.
    HEALED
        .get_or_init(|| {
            if should_heal(&current_exe_stem()) {
                heal_default_backend().map_err(|e| format!("{e:#}"))
            } else {
                Ok(())
            }
        })
        .clone()
        .map_err(|e| anyhow::anyhow!("healing the default secret backend: {e}"))?;
    Ok(out)
}

/// Waits for `deployment/<name>`'s rollout to report success AND for
/// exactly one pod matching `label_selector` to remain -- `rollout status`
/// alone only guarantees the NEW ReplicaSet is available, not that the OLD
/// pod has finished terminating (see the inline comment this replaced in
/// `bring_up_broker_and_coordinator`, which first found this race). Any
/// caller that restarts a Deployment mid-test and then immediately talks to
/// it (or to something that caches state fetched from it, e.g. a
/// capability's verify-key cache) needs this, not just a bare `rollout
/// restart` + `rollout status`.
///
/// A Deployment of several replicas (the HA profile's coordinator, HA R11) waits for exactly `spec.replicas` pods that are not
/// terminating instead (`rollout_settled`), and its `rollout status` timeout is `rollout_timeout` per replica (`rollout_timeout_for`).
/// One replica behaves exactly as before.
pub fn wait_for_rollout_stable(
    name: &str,
    label_selector: &str,
    rollout_timeout: Duration,
    stable_timeout: Duration,
) -> Result<()> {
    let replicas = deployment_spec_replicas(name)?;
    let rollout_timeout = rollout_timeout_for(rollout_timeout, replicas);
    kubectl(&[
        "-n",
        NAMESPACE,
        "rollout",
        "status",
        &format!("deployment/{name}"),
        &format!("--timeout={}s", rollout_timeout.as_secs()),
    ])
    .with_context(|| format!("deployment/{name} never became ready"))?;
    wait_for_settled_pods(label_selector, replicas, stable_timeout).with_context(|| {
        format!("the old deployment/{name} pod never finished terminating after the rollout")
    })
}

/// `spec.replicas` of `deployment/<name>` (a missing field is Kubernetes' default, 1).
fn deployment_spec_replicas(name: &str) -> Result<usize> {
    let raw = kubectl(&["-n", NAMESPACE, "get", &format!("deployment/{name}"), "-o", "jsonpath={.spec.replicas}"])
        .with_context(|| format!("reading deployment/{name} spec.replicas"))?;
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(1);
    }
    raw.parse().with_context(|| format!("deployment/{name} spec.replicas is not a number: {raw:?}"))
}

/// Restarts `deployment/<name>` and waits for the restart to be both ready
/// and stable (see `wait_for_rollout_stable`'s own doc comment for why
/// both, not just the first). Used by every mid-test Deployment restart
/// that needs its target to actually be a single, fully-switched-over
/// generation before continuing -- not merely "the new one exists".
pub fn restart_deployment_and_wait_stable(name: &str, label_selector: &str) -> Result<()> {
    kubectl(&[
        "-n",
        NAMESPACE,
        "rollout",
        "restart",
        &format!("deployment/{name}"),
    ])
    .with_context(|| format!("failed to restart deployment/{name}"))?;
    wait_for_rollout_stable(
        name,
        label_selector,
        Duration::from_secs(120),
        Duration::from_secs(60),
    )
}

/// Waits until the pods matching `label_selector` have settled for a Deployment of `replicas` (`rollout_settled`: one replica, exactly
/// one pod; several, exactly `replicas` not terminating) -- see `wait_for_rollout_stable`'s own doc comment for why "the rollout
/// reported success" is not the same guarantee as "only one generation is currently answering".
fn wait_for_settled_pods(label_selector: &str, replicas: usize, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        let raw = kubectl(&["-n", NAMESPACE, "get", "pods", "-l", label_selector, "-o", "json"])?;
        let v: serde_json::Value =
            serde_json::from_str(&raw).with_context(|| format!("parsing the pods matching '{label_selector}'"))?;
        let items = v["items"].as_array().cloned().unwrap_or_default();
        let terminating = items.iter().filter(|p| !p["metadata"]["deletionTimestamp"].is_null()).count();
        if rollout_settled(items.len(), terminating, replicas) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            let names: Vec<&str> = items.iter().filter_map(|p| p["metadata"]["name"].as_str()).collect();
            bail!(
                "the pods matching '{label_selector}' never settled for {replicas} replica(s) after {timeout:?}: {} pods, {terminating} \
                 terminating: {names:?}",
                items.len()
            );
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

pub fn mint(
    keyring: &KeyRing,
    workload: &str,
    principal: &str,
    credentials: &[&str],
    ttl_secs: u64,
) -> Result<String> {
    let creds: Vec<CredentialId> = credentials
        .iter()
        .map(|c| CredentialId(c.to_string()))
        .collect();
    keyring.mint(workload, principal, &creds, Duration::from_secs(ttl_secs), &kubeclaw_broker::ScopeClaim::Unscoped)
}

#[derive(Debug, PartialEq, Eq)]
pub enum RolloutOutcome {
    Ready,
    TimedOut,
}

pub fn wait_for_deployment(name: &str, timeout: Duration) -> RolloutOutcome {
    let deadline = Instant::now() + timeout;
    loop {
        let ok = kubectl_cmd()
            .args([
                "-n",
                NAMESPACE,
                "rollout",
                "status",
                &format!("deployment/{name}"),
                "--timeout=1s",
            ])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            return RolloutOutcome::Ready;
        }
        if Instant::now() >= deadline {
            return RolloutOutcome::TimedOut;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Names of every Job currently in the namespace, succeeded or not. Test 2
/// diffs two snapshots of this rather than filtering by a label the
/// coordinator's Job-naming scheme isn't specified anywhere in this plan --
/// "a new Job showed up" is the only assumption-free signal available.
pub fn job_names() -> Result<Vec<String>> {
    let json = kubectl(&["get", "jobs", "-n", NAMESPACE, "-o", "json"])?;
    let v: serde_json::Value = serde_json::from_str(&json)
        .context("job list was not valid JSON - kubectl/apiserver problem, not a test result")?;
    Ok(v["items"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|item| item["metadata"]["name"].as_str().map(str::to_string))
        .collect())
}

/// The `spec.template.spec.containers[0].image` a named Job was created
/// with -- set at CREATE time, before any pull is attempted
/// (`K8sJobRunner::run`, crates/coordinator/src/jobs/k8s/), so this is
/// safe to read the instant the Job appears in `job_names()`, regardless
/// of whether it ever successfully pulls or runs.
pub fn job_image(name: &str) -> Result<String> {
    let json = kubectl(&["get", "job", name, "-n", NAMESPACE, "-o", "json"])?;
    let v: serde_json::Value = serde_json::from_str(&json)
        .context("job status was not valid JSON - kubectl/apiserver problem, not a test result")?;
    v["spec"]["template"]["spec"]["containers"][0]["image"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("job {name} has no spec.template.spec.containers[0].image"))
}

/// Runs a single-value query against the e2e Postgres through `kubectl
/// exec`, returning the scalar as a trimmed string (`-tAc`: tuple-only,
/// unaligned, one command).
///
/// Exists because some turn outcomes have no durable *Kubernetes* object to
/// assert on. A tool Job is deleted by the coordinator's own
/// `JobCleanupGuard` the moment its turn finishes, so any assertion phrased
/// as `kubectl get job` is racing the product's reaper and loses that race
/// on a healthy cluster — failing while the product is entirely correct.
/// The conversation row the turn writes is permanent, so assertions belong
/// there instead.
/// Where the fixture profile's IRC server keeps its TLS material (`ca.pem` is what `irc.rs` trusts), resolved exactly like
/// harness-lib.sh's `HARNESS_ERGO_TLS_DIR`: `KUBECLAW_E2E_ERGO_TLS_DIR`, else `$XDG_STATE_HOME/kubeclaw-e2e/ergo-tls`, else
/// `$HOME/.local/state/kubeclaw-e2e/ergo-tls` (an empty variable counts as unset, as in bash `${X:-}`). It is outside
/// every checkout, so the test reads the CA the running server uses whichever worktree it is built from.
pub fn ergo_tls_dir() -> std::path::PathBuf {
    let var = |k: &str| std::env::var(k).ok();
    ergo_tls_dir_from(var("KUBECLAW_E2E_ERGO_TLS_DIR").as_deref(), var("XDG_STATE_HOME").as_deref(), var("HOME").as_deref())
}

/// `ergo_tls_dir` over explicit values (the override, `XDG_STATE_HOME`, `HOME`), for the harness_safety parity test.
pub fn ergo_tls_dir_from(over: Option<&str>, xdg: Option<&str>, home: Option<&str>) -> std::path::PathBuf {
    let set = |v: Option<&str>| v.filter(|s| !s.is_empty()).map(str::to_string);
    if let Some(d) = set(over) {
        return d.into();
    }
    let state = set(xdg).unwrap_or_else(|| format!("{}/.local/state", home.unwrap_or("")));
    format!("{state}/kubeclaw-e2e/ergo-tls").into()
}

pub fn psql_scalar(sql: &str) -> Result<String> {
    let pod = kubectl(&[
        "get",
        "pod",
        "-n",
        NAMESPACE,
        "-l",
        "app=postgres",
        "-o",
        "jsonpath={.items[0].metadata.name}",
    ])?;
    let pod = pod.trim().to_string();
    if pod.is_empty() {
        bail!("no postgres pod found in {NAMESPACE} - cluster problem, not a test result");
    }
    let out = kubectl(&[
        "exec", "-n", NAMESPACE, &pod, "--", "psql", "-U", "kubeclaw", "-d", "kubeclaw", "-tAc",
        sql,
    ])?;
    Ok(out.trim().to_string())
}

/// Current logs of one Deployment's pod (`kubectl logs deploy/<name>`
/// resolves that shorthand to the pod behind it directly). Assumes a
/// single-replica Deployment, true of every workload in this namespace.
/// Used to prove a capability actually handled a request server-side, not
/// merely that the turn calling it didn't error -- some capability paths
/// (e.g. a fail-open hook) are invisible in the turn's own output on
/// failure, so the only genuine evidence of "this ran" lives here.
pub fn deployment_logs(name: &str) -> Result<String> {
    kubectl(&["-n", NAMESPACE, "logs", &format!("deployment/{name}")])
}

/// The current logs of EVERY coordinator pod, concatenated (`kubectl logs -l app=coordinator`, all lines). On the HA profile a turn
/// runs on whichever of the three replicas admitted it, so `deployment_logs("coordinator")` (one pod) can miss its lines.
pub fn coordinator_logs_all() -> Result<String> {
    kubectl(&[
        "-n",
        NAMESPACE,
        "logs",
        "-l",
        "app=coordinator",
        "-c",
        "coordinator",
        "--tail=-1",
        "--max-log-requests=10",
    ])
}

/// `(name, podIP)` of every coordinator pod that is not terminating, sorted by name.
pub fn coordinator_pods() -> Result<Vec<(String, String)>> {
    let out = kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "pods",
        "-l",
        "app=coordinator",
        "-o",
        "jsonpath={range .items[*]}{.metadata.name}{\"|\"}{.status.podIP}{\"|\"}{.metadata.deletionTimestamp}{\"\\n\"}{end}",
    ])?;
    let mut pods: Vec<(String, String)> = out
        .lines()
        .filter_map(|l| {
            let mut f = l.split('|');
            let (name, ip, deleting) = (f.next()?, f.next()?, f.next()?);
            (!name.is_empty() && deleting.is_empty()).then(|| (name.to_string(), ip.to_string()))
        })
        .collect();
    pods.sort();
    Ok(pods)
}

/// One coordinator pod's own `/metrics` (9004) through a port-forward to the pod (the NetworkPolicy does not see a port-forward).
pub fn coordinator_pod_metrics(pod: &str) -> Result<String> {
    let pf = PortForward::start_target(NAMESPACE, &format!("pod/{pod}"), 9004)?;
    reqwest::blocking::Client::new()
        .get(format!("http://127.0.0.1:{}/metrics", pf.local_port))
        .timeout(Duration::from_secs(15))
        .send()
        .and_then(|r| r.error_for_status())
        .and_then(|r| r.text())
        .with_context(|| format!("scraping {pod}'s /metrics through a port-forward"))
}

/// How long a coordinator that is not the leader may keep serving stale capability health after the leader wrote it: about 2x the
/// documented follower reload of "about 5 s" (docs/INSTALL.md, "Per-coordinator limits": caches derived from the registry, capability
/// health among them, follow a registry write made on another coordinator within about 5 s), so a regression from 5 s to 15 s fails.
pub const FOLLOWER_HEALTH_LAG: Duration = Duration::from_secs(10);

/// `spec.replicas` of the coordinator Deployment.
pub fn coordinator_replicas() -> Result<u32> {
    kubectl(&["-n", NAMESPACE, "get", "deployment/coordinator", "-o", "jsonpath={.spec.replicas}"])?
        .trim()
        .parse()
        .context("the coordinator Deployment's spec.replicas was not a number")
}

/// Runs `attempt` until `stale` no longer holds for its answer, and returns that answer; the caller then asserts the exact answer it
/// wants. `stale` names the ONE interim answer a coordinator that has not yet reloaded the leader's capability health gives (see
/// [`FOLLOWER_HEALTH_LAG`]); any other answer ends the wait at once, so it is asserted by the caller and never retried over. With
/// one replica there is no follower: `attempt` runs exactly once, as a plain single-shot assertion. On timeout the error names the lag
/// bound and the last answer.
pub fn settle_follower_health<T: std::fmt::Debug>(
    what: &str,
    mut attempt: impl FnMut() -> Result<T>,
    stale: impl Fn(&T) -> bool,
) -> Result<T> {
    if coordinator_replicas()? <= 1 {
        return attempt();
    }
    let last = std::cell::RefCell::new(String::new());
    wait_until(
        &format!("{what} (follower health lag bound {FOLLOWER_HEALTH_LAG:?}, INSTALL \"Per-coordinator limits\")"),
        FOLLOWER_HEALTH_LAG,
        Duration::from_secs(1),
        || {
            let v = attempt()?;
            if stale(&v) {
                *last.borrow_mut() = format!("{v:?}");
                return Ok(None);
            }
            Ok(Some(v))
        },
        || last.borrow().clone(),
    )
}

/// The podIP of a coordinator whose own `/metrics` has `series` (a name with its exact label set) at `min` or more. The metrics
/// are per process: on the HA profile a turn is counted by whichever of the three replicas ran it, so a test that probes the
/// metrics listener over the network must probe that replica. One replica: that pod (or an error naming the values seen).
pub fn coordinator_ip_counting(series: &str, min: f64) -> Result<String> {
    // A series that is absent reads 0.0, so a `min` of 0 or less would match any pod.
    ensure!(min > 0.0, "coordinator_ip_counting needs min > 0 (an absent series reads 0): {min}");
    // The counter is bumped at turn end, which can be just after the End frame reached the client: wait for it. The pod found may
    // have counted an earlier file's turn too; callers assert `>=` on a cumulative counter, as they did with one replica.
    let seen = std::cell::RefCell::new(Vec::new());
    wait_until(
        &format!("a coordinator pod with `{series}` >= {min}"),
        Duration::from_secs(30),
        Duration::from_secs(2),
        || {
            let mut values = Vec::new();
            for (name, ip) in coordinator_pods()? {
                let body = coordinator_pod_metrics(&name)?;
                let value = body
                    .lines()
                    .find_map(|l| l.strip_prefix(series).and_then(|r| r.strip_prefix(' ')))
                    .and_then(|v| v.trim().parse::<f64>().ok())
                    .unwrap_or(0.0);
                if value >= min && !ip.is_empty() {
                    return Ok(Some(ip));
                }
                values.push(format!("{name}={value}"));
            }
            *seen.borrow_mut() = values;
            Ok(None)
        },
        || format!("values seen: {:?}", seen.borrow()),
    )
}

/// `GET <path>` (an admin list route answering `{items, next_cursor}`) on EVERY coordinator pod's admin listener with `token`: one
/// `(pod, items)` entry per pod, in pod-name order. In active mode every replica lists every coordinator's live turns from rows
/// (`/admin/turns`, HA R11 P2), so a test can compare the replicas' views one by one. Sessions live in Postgres: one token works on
/// all of them.
pub fn admin_list_per_coordinator(token: &str, path: &str) -> Result<Vec<(String, Vec<serde_json::Value>)>> {
    let mut lists = Vec::new();
    for (name, _) in coordinator_pods()? {
        let pf = PortForward::start_target(NAMESPACE, &format!("pod/{name}"), 9002)?;
        let body: serde_json::Value = reqwest::blocking::Client::new()
            .get(format!("http://127.0.0.1:{}{path}", pf.local_port))
            .bearer_auth(token)
            .timeout(Duration::from_secs(15))
            .send()
            .and_then(|r| r.error_for_status())
            .and_then(|r| r.json())
            .with_context(|| format!("GET {path} on {name}"))?;
        lists.push((name, body["items"].as_array().cloned().unwrap_or_default()));
    }
    Ok(lists)
}

/// Counts `deployment_logs(deployment)`'s lines matching `matches` right
/// now. Paired with `wait_for_a_new_matching_log_line` below for the
/// standard "assert a log line appeared as a result of THIS test's own
/// action" shape: read this BEFORE the action, then poll for the count to
/// rise, rather than a bare post-action content match, which a stale line
/// left over from a prior run of the same test (against a persistent,
/// not-restarted-between-runs cluster) could otherwise satisfy for free.
/// Lines are ANSI-stripped first: `tracing`'s default formatter colours
/// field names (`instance_id\x1b[2m=\x1b[0m"x"`), so a raw `field="x"`
/// substring never matches a coordinator log line.
pub fn count_matching_log_lines(deployment: &str, matches: impl Fn(&str) -> bool) -> Result<usize> {
    Ok(strip_ansi_codes(&deployment_logs(deployment)?)
        .lines()
        .filter(|l| matches(l))
        .count())
}

/// Bounded poll for a NEW line matching `matches` in `deployment_logs
/// (deployment)` -- generalizes `tests/tunnel.rs`'s own
/// `wait_for_a_new_denial_audit_line`/`count_denied_audit_lines`
/// before/after-count technique (kept local to that file, since its own
/// matcher is specific to `tunnel_audit`'s `event=`/`dest=` fields) for a
/// second caller whose audit line is shaped differently (the broker's
/// plain `audit ... entry=<id> decision=<decision>` lines, `proxy.rs`'s
/// own `audit_line`, which carries no `event=` field at all) rather than
/// have it reimplement the identical "immediate read races log-visibility
/// latency, AND a stale line can otherwise satisfy a bare match" reasoning
/// a third time.
pub fn wait_for_a_new_matching_log_line(
    deployment: &str,
    before: usize,
    matches: impl Fn(&str) -> bool,
    timeout: Duration,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        if count_matching_log_lines(deployment, &matches)? > before {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!(
                "deployment/{deployment} never logged a new matching line (count stayed at \
                 {before}) within {timeout:?}"
            );
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

pub fn job_succeeded(name: &str) -> Result<bool> {
    let json = kubectl(&["get", "job", name, "-n", NAMESPACE, "-o", "json"])?;
    let v: serde_json::Value = serde_json::from_str(&json)
        .context("job status was not valid JSON - kubectl/apiserver problem, not a test result")?;
    Ok(v["status"]["succeeded"].as_i64().unwrap_or(0) >= 1)
}

/// Validates a tag against `^[A-Za-z0-9._-]+$` before it is interpolated
/// into the remote command string `resolve_registry_digest_ref` hands to
/// `minikube ssh` -- that string is parsed by a shell on the cluster node
/// (see the `remote_cmd` comment below), so an unvalidated `tag` is a
/// remote command injection vector, e.g. a caller passing `"e2e'; id"`.
/// Kept pure (no I/O) so it is unit-testable without a cluster. Its
/// `#[cfg(test)]` unit tests live in `registry_addon.rs`, the one suite
/// that owns this helper -- keeping them here would compile and run them
/// into every e2e test binary that declares `mod support;`.
pub(crate) fn validate_registry_tag(tag: &str) -> Result<()> {
    let valid = !tag.is_empty()
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !valid {
        bail!("invalid registry tag {tag:?} - must match ^[A-Za-z0-9._-]+$");
    }
    Ok(())
}

/// A registry repository name as pushed by `cluster-up.sh`/`secret-backends-up.sh` (`tool-http-get`, `tool-http-request`): lower-case
/// alphanumerics and `-`. Same purpose as `validate_registry_tag`: it reaches a remote shell command unescaped.
pub(crate) fn validate_registry_repo(repo: &str) -> Result<()> {
    let valid = !repo.is_empty()
        && repo
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if !valid {
        bail!("invalid registry repository {repo:?} - must match ^[a-z0-9-]+$");
    }
    Ok(())
}

/// Resolves the registry addon's pushed `tool-http-get:<tag>` image to a
/// digest-pinned ref usable in a Job/Pod spec (spec A20). The addon's
/// Service ClusterIP is assigned fresh by every `cluster-up.sh` run, so it
/// is looked up here, never hardcoded (spike finding,
/// `.superpowers/sdd/2026-09-25-v2-registry-authz/spike-registry-addon.md`).
///
/// Reads the digest via `minikube ssh -- docker inspect` on the CLUSTER
/// NODE's own daemon -- the same daemon `cluster-up.sh` pushed into --
/// rather than `eval $(minikube docker-env)` from this process, which only
/// rewires environment variables for a *shell*, not for a
/// `std::process::Command` built directly the way this function (and every
/// other helper in this file) does.
///
/// The `minikube ssh` call is wrapped in the `timeout` binary: `Command::
/// output()` on its own blocks until the child exits, with no ceiling if
/// the node is unreachable, so an explicit bound is added here rather than
/// relying on the "it'll return eventually" assumption the rest of this
/// module's helpers make (that existing gap is not this function's to fix,
/// but this function does not repeat it).
pub fn resolve_registry_digest_ref(tag: &str) -> Result<String> {
    resolve_registry_digest_ref_for("tool-http-get", tag)
}

/// `resolve_registry_digest_ref` for any repository the e2e bring-up pushed (`tool-http-get`, `tool-http-request`).
pub fn resolve_registry_digest_ref_for(repo: &str, tag: &str) -> Result<String> {
    validate_registry_repo(repo)?;
    validate_registry_tag(tag)?;
    let ip = kubectl(&[
        "-n",
        "kube-system",
        "get",
        "svc",
        "registry",
        "-o",
        "jsonpath={.spec.clusterIP}",
    ])?;
    let ip = ip.trim();
    if ip.is_empty() {
        bail!(
            "registry addon Service has no clusterIP - is `minikube addons enable registry` \
             applied and rolled out?"
        );
    }
    let repo_ref = format!("{ip}:80/{repo}:{tag}");
    // `minikube ssh --` re-joins its trailing args and hands them to a
    // shell on the node, rather than exec'ing them as an argv array --
    // passing `--format` and the Go template as separate args gets the
    // template word-split on the remote end ("unclosed action" from
    // `text/template`, confirmed empirically). A single pre-quoted command
    // string is what actually reaches the remote shell intact.
    let remote_cmd = format!("docker inspect --format '{{{{index .RepoDigests 0}}}}' {repo_ref}");
    let out = Command::new("timeout")
        .args([
            "30",
            "minikube",
            "-p",
            &kube_context(),
            "ssh",
            "--",
            &remote_cmd,
        ])
        .output()
        .context(
            "failed to spawn `minikube ssh -- docker inspect` to resolve the pushed image's digest",
        )?;
    if !out.status.success() {
        bail!(
            "docker inspect on the minikube node failed for {repo_ref} (exit {}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let digest_ref = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let hex = digest_ref
        .split_once("@sha256:")
        .map(|(_, hex)| hex)
        .filter(|hex| {
            hex.len() == 64
                && hex
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        });
    if digest_ref.is_empty() || hex.is_none() {
        bail!(
            "unexpected `docker inspect` RepoDigests output for {repo_ref} - expected \
             `<ref>@sha256:<64 lowercase hex>`, got {digest_ref:?}"
        );
    }
    Ok(digest_ref)
}

/// Names of every Secret currently in the namespace. Added for the
/// timed-out-Job cleanup assertion (turn.rs) -- the same "diff two
/// snapshots" approach `job_names` already uses, since the capability
/// token Secret's name is a random `kubeclaw-tool-token-<job_id>` this test
/// never gets to see chosen.
pub fn secret_names() -> Result<Vec<String>> {
    let json = kubectl(&["get", "secrets", "-n", NAMESPACE, "-o", "json"])?;
    let v: serde_json::Value = serde_json::from_str(&json)
        .context("secret list was not valid JSON - kubectl/apiserver problem, not a test result")?;
    Ok(v["items"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|item| item["metadata"]["name"].as_str().map(str::to_string))
        .collect())
}

/// True when a seed pod's captured output shows the one failure worth
/// retrying: `seed-e2e-fixture` could not reach Postgres. The first seed
/// pods created after `postgres-ingress` is (re)applied can lose a race
/// with the CNI's identity/policy propagation for the new pod, so their
/// first connection is refused or times out. The binary's `connecting to
/// Postgres` context (kubeclaw-coordinator.rs) plus an I/O-level cause is
/// the signature; anything else (bad args, constraint violation, wrong
/// password) is a real error and must fail at once. Pure, so it is
/// unit-testable without a cluster (tests in `registry_addon.rs`, for the
/// reason `validate_registry_tag`'s are).
pub(crate) fn is_transient_pg_connect_error(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    lower.contains("connecting to postgres")
        && [
            "connection refused",
            "timed out",
            "timeout",
            "connection reset",
            "broken pipe",
            "unexpected eof",
            "no route to host",
            "network is unreachable",
            "failed to lookup address",
        ]
        .iter()
        .any(|needle| lower.contains(needle))
}

/// Every `seed_e2e_fixture*` variant ends here: the host runner (D13). The in-image pod path is `run_seed_pod`, used by exactly one
/// canary (`seed_e2e_fixture_in_pod`, called from audit_admin.rs).
fn run_seed(args: &[String]) -> Result<String> {
    seed_host::run_seed_on_host(args)
}


/// Runs one `seed-e2e-fixture` Pod (named `pod_name`, with `args` as the
/// `kubeclaw-coordinator` argv) and returns the printed channel credential.
/// Shared by every `seed_e2e_fixture*` variant.
///
/// The Pod is run WITHOUT `--rm -i`: `kubectl run --rm` deletes the Pod and
/// (observed) can lose its output, leaving only "pod ... terminated
/// (Error)". Instead: run, poll to a terminal phase, read `kubectl logs`
/// (stdout and stderr of the container), delete. A failure whose logs match
/// `is_transient_pg_connect_error` is retried (3 attempts, 2 s apart);
/// every other failure bails immediately with the captured logs.
fn run_seed_pod(pod_name: &str, args: &[String]) -> Result<String> {
    const ATTEMPTS: usize = 3;
    let mut last = String::new();
    for attempt in 1..=ATTEMPTS {
        match seed_pod_attempt(pod_name, args) {
            Ok(logs) => return credential_from_logs(&logs),
            Err(e) => {
                let text = format!("{e:#}");
                if !is_transient_pg_connect_error(&text) {
                    bail!("seed-e2e-fixture failed: {text}");
                }
                last = text;
                if attempt < ATTEMPTS {
                    std::thread::sleep(Duration::from_secs(2));
                }
            }
        }
    }
    bail!("seed-e2e-fixture failed after {ATTEMPTS} attempts (Postgres unreachable): {last}")
}

/// Best-effort `kubectl delete pod`; null stdin like every kubectl call here.
fn delete_seed_pod(pod_name: &str) {
    let _ = kubectl_cmd()
        .args([
            "delete",
            "pod",
            pod_name,
            "-n",
            NAMESPACE,
            "--ignore-not-found",
            "--wait=true",
            // Bounded: this also runs from SeedPodGuard::drop, including during a panic unwind.
            "--timeout=60s",
        ])
        .stdin(Stdio::null())
        .output();
}

/// Deletes the seed Pod when dropped, so every exit path of
/// `seed_pod_attempt` (early `?`, bail, panic) cleans up.
struct SeedPodGuard<'a>(&'a str);

impl Drop for SeedPodGuard<'_> {
    fn drop(&mut self) {
        delete_seed_pod(self.0);
    }
}

/// Polls `pod_name` until it is `Succeeded` or `Failed` and returns that
/// phase. Bails if `kubectl get pod` keeps failing (3 consecutive errors,
/// with its stderr) or if `timeout` passes first, in which case the error
/// names the container's waiting reason/message (e.g. `ErrImageNeverPull`).
fn wait_for_terminal_phase(pod_name: &str, timeout: Duration) -> Result<String> {
    let get = |jsonpath: &str| {
        kubectl_cmd()
            .args(["get", "pod", pod_name, "-n", NAMESPACE, "-o", jsonpath])
            .stdin(Stdio::null())
            .output()
            .context("failed to spawn kubectl get pod for seed-e2e-fixture")
    };
    let deadline = Instant::now() + timeout;
    let mut consecutive_errors = 0;
    let mut last_phase = String::new();
    loop {
        let o = get("jsonpath={.status.phase}")?;
        if o.status.success() {
            consecutive_errors = 0;
            last_phase = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if last_phase == "Succeeded" || last_phase == "Failed" {
                return Ok(last_phase);
            }
        } else {
            consecutive_errors += 1;
            if consecutive_errors >= 3 {
                bail!(
                    "kubectl get pod {pod_name} failed {consecutive_errors} times in a row: {}",
                    String::from_utf8_lossy(&o.stderr)
                );
            }
        }
        if Instant::now() >= deadline {
            let waiting = get("jsonpath={.status.containerStatuses[0].state.waiting}")
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default();
            bail!(
                "seed pod {pod_name} did not reach a terminal phase within {}s \
                 (last phase {last_phase:?}; container waiting: {})",
                timeout.as_secs(),
                if waiting.is_empty() { "<none>" } else { &waiting }
            );
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// `kubectl logs` (stdout then stderr) of the seed Pod; one retry if the
/// first read is empty or failed.
fn seed_pod_logs(pod_name: &str) -> String {
    let mut logs = String::new();
    for _ in 0..2 {
        if let Ok(o) = kubectl_cmd()
            .args(["logs", pod_name, "-n", NAMESPACE])
            .stdin(Stdio::null())
            .output()
        {
            logs = format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            );
            if o.status.success() && !logs.trim().is_empty() {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    logs
}

/// One attempt of `run_seed_pod`: pre-delete any prior Pod of this name,
/// run, wait for a terminal phase, return its logs on `Succeeded` or an
/// error carrying them otherwise. Always deletes the Pod afterwards
/// (`SeedPodGuard`).
fn seed_pod_attempt(pod_name: &str, args: &[String]) -> Result<String> {
    delete_seed_pod(pod_name);
    let _guard = SeedPodGuard(pod_name);
    let mut full_args: Vec<&str> = vec![
        "run",
        pod_name,
        "-n",
        NAMESPACE,
        "--restart=Never",
        // postgres-ingress admits only app=coordinator and pods carrying this label.
        "--labels=kubeclaw.io/postgres-client=true",
        "--image=kubeclaw-coordinator:e2e",
        "--image-pull-policy=Never",
        // `seed-e2e-fixture` refuses to run at all without this (Task 10
        // fix): it is test-only surface that bypasses the coordinator's
        // own authz path, and the release binary ships it with no feature
        // exclusion, so an explicit opt-in env var is the only thing that
        // keeps it from ever being pointed at a real database. Only the
        // e2e harness -- here -- sets it.
        "--env=KUBECLAW_ALLOW_SEED_FIXTURE=1",
        "--command",
        "--",
        "kubeclaw-coordinator",
    ];
    full_args.extend(args.iter().map(String::as_str));
    // `.stdin(Stdio::null())`, explicitly, on every kubectl call here: an
    // earlier version ran `kubectl run ... --rm -i`, which attaches to the
    // pod's stdin, and with no explicit stdin it inherited this process's
    // own -- which, run under this harness, never reaches EOF. The pod
    // finished and exited fine, but the LOCAL kubectl client hung forever
    // waiting for local stdin to close (verified directly: `kubectl get
    // pod` showed `Succeeded` while the call sat blocked for 13+ minutes).
    // Nothing here attaches any more, but a null stdin keeps that class of
    // hang impossible.
    let out = kubectl_cmd()
        .args(&full_args)
        .stdin(Stdio::null())
        .output()
        .context("failed to spawn kubectl run for seed-e2e-fixture")?;
    if !out.status.success() {
        bail!(
            "kubectl run failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let phase = wait_for_terminal_phase(pod_name, Duration::from_secs(120))?;
    let logs = seed_pod_logs(pod_name);
    if phase != "Succeeded" {
        bail!("seed pod {pod_name} ended in phase {phase:?}; logs: {logs}");
    }
    if logs.trim().is_empty() {
        bail!("seed pod {pod_name} succeeded but its logs are empty or unavailable");
    }
    Ok(logs)
}

/// The argv of the common fixture shape, carrying the in-cluster database URL.
fn seed_args(
    channel_instance_id: &str,
    principal_username: &str,
    grant_tools: &[&str],
    register_tools: &[(&str, &str, &str)],
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "seed-e2e-fixture".into(),
        "--database-url".into(),
        pg_url_in_cluster(),
        "--channel-instance-id".into(),
        channel_instance_id.into(),
        "--channel-type".into(),
        "http".into(),
        "--principal-username".into(),
        principal_username.into(),
    ];
    for t in grant_tools {
        args.push("--grant-tool".into());
        args.push((*t).into());
    }
    for (name, image, credential_id) in register_tools {
        args.push("--register-tool".into());
        args.push(format!("{name}:{image}:{credential_id}"));
    }
    args
}

/// Runs `kubeclaw-coordinator seed-e2e-fixture` on the host (D13) against the e2e Postgres and returns the printed channel credential.
pub fn seed_e2e_fixture(
    channel_instance_id: &str,
    principal_username: &str,
    grant_tools: &[&str],
    register_tools: &[(&str, &str, &str)],
) -> Result<String> {
    run_seed(&seed_args(channel_instance_id, principal_username, grant_tools, register_tools))
}

/// The canary: the identical fixture shape as `seed_e2e_fixture`, but through the one-shot Pod in the coordinator image, so the
/// in-image seed path (and `KUBECLAW_ALLOW_SEED_FIXTURE` in a pod) stays exercised.
pub fn seed_e2e_fixture_in_pod(
    channel_instance_id: &str,
    principal_username: &str,
    grant_tools: &[&str],
    register_tools: &[(&str, &str, &str)],
) -> Result<String> {
    run_seed_pod(&format!("seed-{channel_instance_id}"), &seed_args(channel_instance_id, principal_username, grant_tools, register_tools))
}

/// Like `seed_e2e_fixture`, but additionally marks every name in
/// `workspace_tools` (already present in `register_tools`)
/// `needs_workspace = true` via the `--workspace-tool` flag
/// (docs/specs/2026-09-30-v2-tool-attachments.md).
pub fn seed_e2e_fixture_with_workspace_tool(
    channel_instance_id: &str,
    principal_username: &str,
    grant_tools: &[&str],
    register_tools: &[(&str, &str, &str)],
    workspace_tools: &[&str],
) -> Result<String> {
    let mut args: Vec<String> = vec![
        "seed-e2e-fixture".into(),
        "--database-url".into(),
        pg_url_in_cluster(),
        "--channel-instance-id".into(),
        channel_instance_id.into(),
        "--channel-type".into(),
        "http".into(),
        "--principal-username".into(),
        principal_username.into(),
    ];
    for t in grant_tools {
        args.push("--grant-tool".into());
        args.push((*t).into());
    }
    for (name, image, credential_id) in register_tools {
        args.push("--register-tool".into());
        args.push(format!("{name}:{image}:{credential_id}"));
    }
    for name in workspace_tools {
        args.push("--workspace-tool".into());
        args.push((*name).into());
    }
    run_seed(&args)
}

/// Same shape as `seed_e2e_fixture`, plus a per-tool `resources` JSONB
/// override (`--register-tool-resources`) -- e.g. giving one fixture tool a
/// tiny memory limit to reproduce architecture spec §7.2's Job-OOM failure
/// mode against a real cluster. `register_tools` is `(name, image,
/// credential_id, resources_json)`; pass `"{}"` for `resources_json` to get
/// the exact same tool `seed_e2e_fixture` would register.
///
/// Copied rather than parameterized into `seed_e2e_fixture` itself -- same
/// reasoning as this module's other near-duplicate seed functions
/// (`seed_e2e_fixture_web_channel`'s doc comment): a one-line divergence
/// turning into a shared function's extra parameter would touch every
/// existing caller (`turn.rs`'s other two tests, `capability.rs`, ...) for
/// a distinction only this one caller needs.
pub fn seed_e2e_fixture_with_tool_resources(
    channel_instance_id: &str,
    principal_username: &str,
    grant_tools: &[&str],
    register_tools: &[(&str, &str, &str, &str)],
) -> Result<String> {
    let mut args: Vec<String> = vec![
        "seed-e2e-fixture".into(),
        "--database-url".into(),
        pg_url_in_cluster(),
        "--channel-instance-id".into(),
        channel_instance_id.into(),
        "--channel-type".into(),
        "http".into(),
        "--principal-username".into(),
        principal_username.into(),
    ];
    for t in grant_tools {
        args.push("--grant-tool".into());
        args.push((*t).into());
    }
    for (name, image, credential_id, resources_json) in register_tools {
        args.push("--register-tool".into());
        args.push(format!("{name}:{image}:{credential_id}"));
        args.push("--register-tool-resources".into());
        args.push(format!("{name}:{resources_json}"));
    }
    run_seed(&args)
}

/// Same shape as `seed_e2e_fixture`, plus a `capability_manifest` row per
/// entry in `capabilities` (Task 8: `--register-capability`) and raw
/// resource grants (`--grant`, never prefixed the way `--grant-tool` is,
/// since `capability:<name>` is already the full resource string
/// `authorize_capability` -- crates/coordinator/src/turn/tools.rs --
/// checks against).
///
/// `capabilities` is `(name, endpoint, hooks)`; `hooks` may be empty for a
/// capability that offers no hooks at all.
pub fn seed_e2e_fixture_with_capability(
    channel_instance_id: &str,
    principal_username: &str,
    grants: &[&str],
    capabilities: &[(&str, &str, &[&str])],
) -> Result<String> {
    seed_e2e_fixture_with_capability_and(
        channel_instance_id,
        principal_username,
        grants,
        capabilities,
        &[],
    )
}

/// `extra_args` are appended verbatim to the `seed-e2e-fixture` command line
/// (e.g. `--capability-uses summarise:{"llm":true}`); everything else is as
/// `seed_e2e_fixture_with_capability`.
pub fn seed_e2e_fixture_with_capability_and(
    channel_instance_id: &str,
    principal_username: &str,
    grants: &[&str],
    capabilities: &[(&str, &str, &[&str])],
    extra_args: &[&str],
) -> Result<String> {
    seed_e2e_fixture_with_capability_and_type(
        channel_instance_id,
        "http",
        principal_username,
        grants,
        capabilities,
        extra_args,
    )
}

/// `seed_e2e_fixture_with_capability_and` with the channel type a parameter
/// instead of the hard-coded `http` (an OIDC test needs a `web` instance).
pub fn seed_e2e_fixture_with_capability_and_type(
    channel_instance_id: &str,
    channel_type: &str,
    principal_username: &str,
    grants: &[&str],
    capabilities: &[(&str, &str, &[&str])],
    extra_args: &[&str],
) -> Result<String> {
    let mut args: Vec<String> = vec![
        "seed-e2e-fixture".into(),
        "--database-url".into(),
        pg_url_in_cluster(),
        "--channel-instance-id".into(),
        channel_instance_id.into(),
        "--channel-type".into(),
        channel_type.into(),
        "--principal-username".into(),
        principal_username.into(),
    ];
    for g in grants {
        args.push("--grant".into());
        args.push((*g).into());
    }
    for (name, endpoint, hooks) in capabilities {
        args.push("--register-capability".into());
        args.push(format!("{name}:{endpoint}:{}", hooks.join(",")));
    }
    for a in extra_args {
        args.push((*a).to_string());
    }
    run_seed(&args)
}

/// Same shape as `seed_e2e_fixture_with_capability`, but `--channel-type
/// web` instead of the hardcoded `http` every other e2e suite wants
/// (M2c Task 8: `identity.rs` needs a `channel_instance` of type "web" so
/// its OIDC login flows through a `channel_manifest` row with
/// `verification: oidc_jwt`). Copied rather than parameterized -- same
/// reasoning as this module's other near-duplicate seed functions and
/// `parse_sse_events`'s own doc comment: a one-line divergence turning into
/// a shared function's extra parameter would touch every existing caller
/// (`turn.rs`, `capability.rs`) for a distinction only this one caller
/// needs.
///
/// The `principal_username`/native `identity` row this still creates is
/// never used by the OIDC path (`native_identity` is always empty on that
/// path, per `channel/mod.rs`'s own doc comment) -- it exists only because
/// `seed-e2e-fixture` always creates one, and is harmless.
pub fn seed_e2e_fixture_web_channel(
    channel_instance_id: &str,
    principal_username: &str,
    capabilities: &[(&str, &str, &[&str])],
) -> Result<String> {
    let mut args: Vec<String> = vec![
        "seed-e2e-fixture".into(),
        "--database-url".into(),
        pg_url_in_cluster(),
        "--channel-instance-id".into(),
        channel_instance_id.into(),
        "--channel-type".into(),
        "web".into(),
        "--principal-username".into(),
        principal_username.into(),
    ];
    for (name, endpoint, hooks) in capabilities {
        args.push("--register-capability".into());
        args.push(format!("{name}:{endpoint}:{}", hooks.join(",")));
    }
    run_seed(&args)
}

/// Same shape as `seed_e2e_fixture_web_channel`, but `--channel-type
/// matrix` and no `--register-capability` loop (M2d Task 7: `matrix.rs`
/// needs a `channel_instance` of type "matrix" so its turns dispatch
/// through a `channel_manifest` row this test then forces to
/// `verification: matrix_event`; it registers no capability, since its
/// turns are plain text, never `CALL_TOOL:`). Copied rather than
/// parameterized -- same reasoning as this module's other near-duplicate
/// seed functions.
///
/// The `principal_username`/native `identity` row this still creates is
/// the "existing seeded user" `matrix.rs` later links a real Matrix mxid
/// to via `kubeclaw-admin link-identity` -- not unused the way it is on
/// the OIDC path, since Matrix identities are linked, never
/// JIT-provisioned (spec M14).
pub fn seed_e2e_fixture_matrix_channel(
    channel_instance_id: &str,
    principal_username: &str,
) -> Result<String> {
    let args: Vec<String> = vec![
        "seed-e2e-fixture".into(),
        "--database-url".into(),
        pg_url_in_cluster(),
        "--channel-instance-id".into(),
        channel_instance_id.into(),
        "--channel-type".into(),
        "matrix".into(),
        "--principal-username".into(),
        principal_username.into(),
    ];
    run_seed(&args)
}

/// Merge-patches one key into an existing Secret's `stringData` -- the
/// Kubernetes API server base64-encodes and merges it into `.data` on
/// write, so this never touches (or needs to know) any other key already
/// in the Secret. Exists for `broker-credentials` (M2d Task 7:
/// `matrix.rs` writes the freshly-registered bot's own access token into
/// its `matrix-bot-token` key), which `create_binary_secret`/
/// `create_binary_secret_multi` cannot do without clobbering the other
/// upstream credentials cluster-up.sh already seeded into the same
/// Secret.
pub fn patch_secret_string(secret_name: &str, key: &str, value: &str) -> Result<()> {
    let patch = serde_json::json!({ "stringData": { key: value } }).to_string();
    kubectl(&[
        "-n",
        NAMESPACE,
        "patch",
        "secret",
        secret_name,
        "--type=merge",
        "-p",
        &patch,
    ])?;
    Ok(())
}

/// The same SSE-parsing pattern as
/// conformance/channel/tests/reference_adapter.rs's `parse_sse_events` --
/// duplicated rather than imported because that file belongs to a
/// different crate (`kubeclaw-conformance-channel`) with no shared library
/// target this test could depend on.
pub fn parse_sse_events(body: &str) -> Vec<serde_json::Value> {
    body.split("\n\n")
        .map(str::trim)
        .filter(|chunk| !chunk.is_empty())
        .map(|chunk| {
            let json = chunk
                .strip_prefix("data: ")
                .unwrap_or_else(|| panic!("SSE line missing 'data: ' prefix: {chunk:?}"));
            serde_json::from_str(json)
                .unwrap_or_else(|e| panic!("SSE event body is not valid JSON: {chunk:?}: {e}"))
        })
        .collect()
}

pub fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind ephemeral port")
        .local_addr()
        .unwrap()
        .port()
}

/// A `kubectl port-forward` to a Service, kept alive for the life of the
/// guard and killed on drop. Blocks in its constructor until the local port
/// actually accepts a connection, so callers never race port-forward's own
/// startup lag.
pub struct PortForward {
    child: std::process::Child,
    pub local_port: u16,
}

impl PortForward {
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// True when the kubectl child has exited or its local port no longer accepts a connection.
    pub fn is_dead(&mut self) -> bool {
        let exited = !matches!(self.child.try_wait(), Ok(None));
        let connects = std::net::TcpStream::connect(("127.0.0.1", self.local_port)).is_ok();
        forward_needs_recreate(exited, connects)
    }

    pub fn start(service: &str, remote_port: u16) -> Result<PortForward> {
        Self::start_in(NAMESPACE, service, remote_port)
    }

    pub fn start_in(namespace: &str, service: &str, remote_port: u16) -> Result<PortForward> {
        Self::start_target(namespace, &format!("svc/{service}"), remote_port)
    }

    /// As `start_in`, for any port-forward target (`svc/<name>`, `deploy/<name>`, `pod/<name>`).
    pub fn start_target(namespace: &str, target: &str, remote_port: u16) -> Result<PortForward> {
        let local_port = free_port();
        let mut cmd = kubectl_cmd();
        cmd.args([
                "port-forward",
                "-n",
                namespace,
                target,
                &format!("{local_port}:{remote_port}"),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        close_inherited_fds_on_exec(&mut cmd);
        let child = cmd.spawn().context("failed to spawn kubectl port-forward")?;
        record_port_forward_pid(child.id());
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if std::net::TcpStream::connect(("127.0.0.1", local_port)).is_ok() {
                return Ok(PortForward { child, local_port });
            }
            if Instant::now() >= deadline {
                bail!(
                    "HARNESS_BROKEN: kubectl port-forward to {namespace}/{target}:{remote_port} never \
                     accepted a local connection on 127.0.0.1:{local_port} (if this is the \
                     coordinator, it may not be up: call support::ensure_control_plane() or \
                     bring_up_broker_and_coordinator() first)"
                );
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

/// Marks every inherited fd >= 3 close-on-exec in the child. A long-lived child (a port-forward) otherwise inherits the
/// `flock(1)` fd that `scripts/test.sh` / `flock /tmp/kubeclaw-test.lock cargo test` holds, and an orphaned one (the test
/// binary killed or panicking past its Drop) keeps `/tmp/kubeclaw-test.lock` locked for every later run.
pub(crate) fn close_inherited_fds_on_exec(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    const CLOSE_RANGE_CLOEXEC: libc::c_uint = 4;
    // SAFETY: the closure only makes one async-signal-safe syscall between fork and exec. An unsupported kernel
    // (ENOSYS) is ignored: the child then simply inherits the fds, as before.
    unsafe {
        cmd.pre_exec(|| {
            libc::syscall(libc::SYS_close_range, 3 as libc::c_uint, libc::c_uint::MAX, CLOSE_RANGE_CLOEXEC);
            Ok(())
        });
    }
}

impl Drop for PortForward {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Builds `reference/channel-http` for local (non-cluster) execution and
/// returns the path to the compiled binary. e2e is a *detached* workspace
/// (its own empty `[workspace]` table), so this must build against the
/// repo root's workspace explicitly via `--manifest-path` -- a bare
/// `cargo build -p kubeclaw-channel-http` run from inside e2e/ would fail,
/// since that package isn't a member of e2e's own (empty) workspace.
pub fn channel_http_binary() -> Result<std::path::PathBuf> {
    let mut repo_root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    repo_root.pop(); // e2e/ -> repo root
    let manifest_path = repo_root.join("Cargo.toml");
    let status = Command::new(env!("CARGO"))
        .env("CC", "/usr/bin/x86_64-linux-gnu-gcc-14")
        .args(["build", "-p", "kubeclaw-channel-http", "--manifest-path"])
        .arg(&manifest_path)
        .status()
        .context("failed to invoke `cargo build -p kubeclaw-channel-http`")?;
    if !status.success() {
        bail!("building reference/channel-http failed");
    }
    let bin = repo_root.join("target/debug/kubeclaw-channel-http");
    if !bin.exists() {
        bail!("expected reference adapter binary at {bin:?} - did the package name change?");
    }
    Ok(bin)
}

/// Builds `conformance/capability` for local execution and returns the path to the compiled
/// `kubeclaw-conformance-capability` binary (same `--manifest-path` reasoning as `channel_http_binary`).
pub fn conformance_capability_binary() -> Result<std::path::PathBuf> {
    let mut repo_root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    repo_root.pop(); // e2e/ -> repo root
    let status = Command::new(env!("CARGO"))
        .env("CC", "/usr/bin/x86_64-linux-gnu-gcc-14")
        .args(["build", "-p", "kubeclaw-conformance-capability", "--manifest-path"])
        .arg(repo_root.join("Cargo.toml"))
        .status()
        .context("failed to invoke `cargo build -p kubeclaw-conformance-capability`")?;
    if !status.success() {
        bail!("building conformance/capability failed");
    }
    let bin = repo_root.join("target/debug/kubeclaw-conformance-capability");
    if !bin.exists() {
        bail!("expected conformance binary at {bin:?} - did the package name change?");
    }
    Ok(bin)
}

/// A locally-run `reference/channel-http` process, killed on drop. Waits on
/// its `/healthz` before returning, exactly like
/// conformance/channel/tests/reference_adapter.rs's own `wait_for_healthy`.
pub struct ChannelHttpProcess {
    child: std::process::Child,
    pub http_addr: String,
    /// The adapter's stdout (where `tracing_subscriber::fmt` writes), so tests can assert on its log lines.
    log_path: std::path::PathBuf,
    /// A12: kept alive for the life of the process -- `child` holds
    /// `KUBECLAW_BLOB_BASE_URL` pointed at this port-forward's local port,
    /// so dropping it early would break every attachment upload the
    /// adapter tries for as long as it keeps running. Declared after
    /// `child` so Drop order kills the adapter process first and tears
    /// the port-forward down only once nothing is using it anymore.
    _blob_pf: PortForward,
}

impl ChannelHttpProcess {
    pub fn start(
        binary: &std::path::Path,
        coordinator_addr: &str,
        instance_id: &str,
        credential_file: &std::path::Path,
    ) -> Result<ChannelHttpProcess> {
        Self::start_with_env(binary, coordinator_addr, instance_id, credential_file, &[])
    }

    /// Same as `start`, plus extra environment variables on the spawned
    /// process -- added for `findings.rs` (M2d Task 6), which needs to raise
    /// `KUBECLAW_MAX_MESSAGE_BYTES` past the adapter's 64KiB default so an
    /// oversized message can reach the coordinator's render cap at all; no
    /// other caller needs this, so `start` keeps its original 4-arg shape
    /// rather than every existing call site growing an empty slice.
    pub fn start_with_env(
        binary: &std::path::Path,
        coordinator_addr: &str,
        instance_id: &str,
        credential_file: &std::path::Path,
        extra_env: &[(&str, &str)],
    ) -> Result<ChannelHttpProcess> {
        // A12: the adapter now uploads attachments to the coordinator's blob
        // server (:9001), a plain HTTP listener separate from the gRPC
        // stream `coordinator_addr` above dials -- needs its own
        // port-forward, started here rather than threaded through every
        // caller, since none of them need to see this address for anything
        // else.
        let blob_pf = PortForward::start("coordinator", 9001)?;
        let blob_base_url = format!("http://127.0.0.1:{}", blob_pf.local_port);

        let http_port = free_port();
        let http_addr = format!("127.0.0.1:{http_port}");
        let log_path = std::env::temp_dir().join(format!("channel-http-{http_port}.log"));
        let log_file = std::fs::File::create(&log_path)
            .context("failed to create the channel-http adapter log file")?;
        let mut cmd = Command::new(binary);
        cmd.env("KUBECLAW_COORDINATOR_ADDR", coordinator_addr)
            .env("KUBECLAW_CHANNEL_INSTANCE_ID", instance_id)
            .env("KUBECLAW_CHANNEL_CREDENTIAL_FILE", credential_file)
            .env("KUBECLAW_HTTP_BIND", &http_addr)
            .env("KUBECLAW_BLOB_BASE_URL", &blob_base_url)
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::null());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let child = cmd
            .spawn()
            .context("failed to spawn reference channel-http adapter")?;
        let client = reqwest::blocking::Client::new();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Ok(r) = client
                .get(format!("http://{http_addr}/healthz"))
                .timeout(Duration::from_millis(500))
                .send()
            {
                if r.status().is_success() {
                    return Ok(ChannelHttpProcess {
                        child,
                        http_addr,
                        log_path,
                        _blob_pf: blob_pf,
                    });
                }
            }
            if Instant::now() >= deadline {
                bail!("HARNESS_BROKEN: reference channel-http adapter never became healthy at {http_addr}");
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// Everything the adapter has logged so far, ANSI colour codes stripped.
    pub fn log(&self) -> String {
        strip_ansi_codes(&std::fs::read_to_string(&self.log_path).unwrap_or_default())
    }
}

impl Drop for ChannelHttpProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---------- M2c Task 8: local operator-binary helpers ----------

/// Builds `crates/coordinator` for local (non-cluster) execution -- same
/// pattern and same reasoning as `channel_http_binary` above (e2e is a
/// detached workspace, so `--manifest-path` must point at the repo root
/// explicitly). Used to run the `mint-workload-token` operator subcommand
/// (crates/coordinator/src/bin/kubeclaw-coordinator.rs) exactly the way a
/// real operator would: offline, holding a copy of the keyring file, never
/// as an in-cluster Job.
pub fn coordinator_binary() -> Result<std::path::PathBuf> {
    let mut repo_root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    repo_root.pop();
    let manifest_path = repo_root.join("Cargo.toml");
    let status = Command::new(env!("CARGO"))
        .env("CC", "/usr/bin/x86_64-linux-gnu-gcc-14")
        .args(["build", "-p", "kubeclaw-coordinator", "--manifest-path"])
        .arg(&manifest_path)
        .status()
        .context("failed to invoke `cargo build -p kubeclaw-coordinator`")?;
    if !status.success() {
        bail!("building kubeclaw-coordinator failed");
    }
    let bin = repo_root.join("target/debug/kubeclaw-coordinator");
    if !bin.exists() {
        bail!("expected kubeclaw-coordinator binary at {bin:?}");
    }
    Ok(bin)
}

/// Builds `crates/store` for local execution -- same pattern again. Used to
/// run `kubeclaw-store seed`, the operator CLI that creates a local admin
/// account (architecture §8), against the e2e Postgres through a
/// port-forward.
pub fn store_binary() -> Result<std::path::PathBuf> {
    let mut repo_root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    repo_root.pop();
    let manifest_path = repo_root.join("Cargo.toml");
    let status = Command::new(env!("CARGO"))
        .env("CC", "/usr/bin/x86_64-linux-gnu-gcc-14")
        .args(["build", "-p", "kubeclaw-store", "--manifest-path"])
        .arg(&manifest_path)
        .status()
        .context("failed to invoke `cargo build -p kubeclaw-store`")?;
    if !status.success() {
        bail!("building kubeclaw-store failed");
    }
    let bin = repo_root.join("target/debug/kubeclaw-store");
    if !bin.exists() {
        bail!("expected kubeclaw-store binary at {bin:?}");
    }
    Ok(bin)
}

/// Builds `crates/coordinator`'s `kubeclaw-admin` binary for local
/// (non-cluster) execution -- same pattern as `store_binary`/
/// `coordinator_binary` above. Used to drive the admin CLI against the
/// e2e cluster's coordinator admin surface through a port-forward.
pub fn admin_cli_binary() -> Result<std::path::PathBuf> {
    let mut repo_root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    repo_root.pop();
    let manifest_path = repo_root.join("Cargo.toml");
    let status = Command::new(env!("CARGO"))
        .env("CC", "/usr/bin/x86_64-linux-gnu-gcc-14")
        .args(["build", "-p", "kubeclaw-coordinator", "--manifest-path"])
        .arg(&manifest_path)
        .status()
        .context("failed to invoke `cargo build -p kubeclaw-coordinator`")?;
    if !status.success() {
        bail!("building kubeclaw-coordinator failed");
    }
    let bin = repo_root.join("target/debug/kubeclaw-admin");
    if !bin.exists() {
        bail!("expected kubeclaw-admin binary at {bin:?}");
    }
    Ok(bin)
}

/// Runs the real `kubeclaw-coordinator mint-workload-token` operator
/// subcommand locally against `keyring_path` (a copy of the same keyring
/// JSON seeded into the `broker-signing-key` Secret) and returns the
/// minted token. This is the exact command an operator runs to provision a
/// CAPABILITY Deployment's broker capability token (M2c Task 8 ruling --
/// see that subcommand's own doc comment for why it exists and why it
/// carries no `KUBECLAW_ALLOW_SEED_FIXTURE`-style gate). No longer used for
/// a CHANNEL adapter's token as of piece B: `identity.rs`/`matrix.rs` mint
/// those via `kubeclaw-admin channel-token mint` instead (the only path
/// that enforces a channel type's `allowed_entries`, at both registration
/// and mint time -- `mint-workload-token` opens no database connection and
/// cannot read it). Kept here, unused for now, because this support module
/// deliberately keeps a shared surface for every helper an e2e test might
/// need, and no equivalent admin-mint route exists yet for a capability
/// Deployment's token.
pub fn mint_workload_token_via_cli(
    keyring_path: &std::path::Path,
    workload: &str,
    principal: &str,
    credentials: &[&str],
    ttl_secs: u64,
) -> Result<String> {
    let binary = coordinator_binary()?;
    let mut args: Vec<String> = vec![
        "mint-workload-token".into(),
        "--keyring-path".into(),
        keyring_path.display().to_string(),
        "--workload".into(),
        workload.into(),
        "--principal".into(),
        principal.into(),
        "--ttl-secs".into(),
        ttl_secs.to_string(),
    ];
    for c in credentials {
        args.push("--credential".into());
        args.push((*c).into());
    }
    let out = Command::new(&binary)
        .args(&args)
        .output()
        .context("failed to spawn kubeclaw-coordinator mint-workload-token")?;
    if !out.status.success() {
        bail!(
            "mint-workload-token failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .lines()
        .find_map(|l| l.strip_prefix("TOKEN="))
        .map(|s| s.trim().to_string())
        .ok_or_else(|| anyhow::anyhow!("mint-workload-token produced no TOKEN= line: {stdout}"))
}

/// Runs the real `kubeclaw-store seed` operator CLI locally against
/// `database_url` to create the local admin account. An existing admin makes
/// it fail (exit 3). Callers whose admin has a fixed password and is not
/// mutated by the test should use [`seed_local_admin_if_missing`] instead;
/// only a caller that needs a genuinely fresh row deletes it first.
pub fn seed_local_admin(database_url: &str, username: &str, password: &str) -> Result<()> {
    seed_local_admin_with(database_url, username, password, false)
}

/// As [`seed_local_admin`], but an already-existing admin is left unchanged
/// (`kubeclaw-store seed --if-missing`) instead of failing with exit 3.
pub fn seed_local_admin_if_missing(
    database_url: &str,
    username: &str,
    password: &str,
) -> Result<()> {
    seed_local_admin_with(database_url, username, password, true)
}

fn seed_local_admin_with(
    database_url: &str,
    username: &str,
    password: &str,
    if_missing: bool,
) -> Result<()> {
    let binary = store_binary()?;
    let mut cmd = Command::new(&binary);
    cmd.args([
        "--database-url",
        database_url,
        "seed",
        "--admin-username",
        username,
        "--admin-password",
        password,
    ]);
    if if_missing {
        cmd.arg("--if-missing");
    }
    let out = cmd
        .output()
        .context("failed to spawn kubeclaw-store seed")?;
    if !out.status.success() {
        bail!(
            "kubeclaw-store seed failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}

/// Runs the real `kubeclaw-admin` binary against `admin_addr`, feeding
/// `stdin_input` (if any) and returning (success, stdout, stderr) each
/// trimmed of surrounding whitespace. Shared by `identity.rs` and
/// `matrix.rs` (M2d Task 7 fix round 1: was a byte-identical duplicate in
/// each file; moved here rather than left copy-pasted a second time).
pub fn run_admin_cli(
    binary: &std::path::Path,
    admin_addr: &str,
    args: &[&str],
    stdin_input: Option<&str>,
) -> Result<(bool, String, String)> {
    let mut cmd = Command::new(binary);
    cmd.arg("--url").arg(admin_addr).args(args);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.stdin(if stdin_input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    let mut child = cmd.spawn().context("failed to spawn kubeclaw-admin")?;
    if let Some(input) = stdin_input {
        child
            .stdin
            .take()
            .expect("piped stdin")
            .write_all(input.as_bytes())
            .context("failed to write kubeclaw-admin stdin")?;
    }
    let out = child
        .wait_with_output()
        .context("failed to wait for kubeclaw-admin")?;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).trim().to_string(),
        String::from_utf8_lossy(&out.stderr).trim().to_string(),
    ))
}

/// The live admin session and freshly minted token `mint_channel_token_via_cli`
/// produces. `admin_addr`/`admin_binary`/`admin_token` are exposed for a
/// caller (`matrix.rs`) that needs to keep driving the SAME admin session
/// afterward (e.g. `link-identity`) without a second login; the two
/// port-forwards are kept alive for exactly as long as this value is, and
/// killed on its `Drop` -- same lifetime the identical fields had as bare
/// locals before this was extracted.
pub struct MintedChannelToken {
    pub token: String,
    pub admin_addr: String,
    pub admin_binary: std::path::PathBuf,
    pub admin_token: String,
    _coordinator_pf: PortForward,
    _pg_pf: PortForward,
}

/// `POST /admin/channel-tokens` requires `workload` to be an existing channel instance. Makes sure a bare instance row
/// exists for the duration of a mint (it is only checked at mint time) and removes it afterwards if this call created it,
/// so a type delete or a fixture teardown is never blocked by a leftover instance. Returns whether it created one.
pub fn ensure_channel_instance_row(id: &str, channel_type: &str) -> Result<bool> {
    let n = psql_scalar(&format!(
        "WITH ins AS (INSERT INTO channel_instance (id, type, config) VALUES ('{id}', '{channel_type}', '{{}}'::jsonb) \
         ON CONFLICT (id) DO NOTHING RETURNING id) SELECT count(*) FROM ins"
    ))?;
    Ok(n.trim() == "1")
}

pub fn drop_channel_instance_row(id: &str) {
    let _ = psql_scalar(&format!("DELETE FROM channel_instance WHERE id = '{id}'"));
}

/// Mints a channel adapter's workload token through the real admin surface
/// end to end -- port-forward to postgres, idempotent reseed of a local
/// admin (`admin_username`/`admin_password`), port-forward to the
/// coordinator, `kubeclaw-admin login`, then `kubeclaw-admin channel-token
/// mint --credential-out <tmp>`, reading the file and removing it on both
/// the success and failure paths (the token itself is never printed to
/// stdout/stderr on either path).
///
/// `workload` is passed as both `--workload` and `--principal` -- the same
/// convention `tunnel.rs`'s own `mint_tunnel_token` documents: the admin
/// surface's audit trail logs `claims.sub` (the principal), so reusing the
/// caller's workload name as the principal gives every mint a unique,
/// grep-able marker for free, with no caller of this function so far
/// needing the two to differ.
///
/// Extracted from `identity.rs` and `matrix.rs`, which each inlined this
/// same ~35-line flow verbatim (M2e piece B fix-up).
pub fn mint_channel_token_via_cli(
    admin_username: &str,
    admin_password: &str,
    channel_type: &str,
    entry: &str,
    workload: &str,
) -> Result<MintedChannelToken> {
    let pg_pf = PortForward::start("postgres", 5432)?;
    let database_url = pg_url_host(pg_pf.local_port);
    // Idempotent re-seed: `--if-missing` leaves an admin a prior run created
    // untouched (same fixed password per caller), so no SQL delete is needed.
    seed_local_admin_if_missing(&database_url, admin_username, admin_password)
        .context("seeding the local admin used to mint a channel token")?;

    let coordinator_pf = PortForward::start("coordinator", 9002)?;
    let admin_addr = format!("http://127.0.0.1:{}", coordinator_pf.local_port);
    let admin_binary = admin_cli_binary()?;

    let admin_token = admin_login_waiting_out_throttle(&admin_binary, &admin_addr, admin_username, admin_password)?;

    let out_path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-channel-token-{workload}-{}",
        std::process::id()
    ));
    let created_instance = ensure_channel_instance_row(workload, channel_type)?;
    let mint_result = run_admin_cli(
        &admin_binary,
        &admin_addr,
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
            &admin_token,
            "--credential-out",
            out_path.to_str().unwrap(),
        ],
        None,
    );
    if created_instance {
        drop_channel_instance_row(workload);
    }
    let (ok, _out, stderr) = mint_result?;
    if !ok {
        let _ = std::fs::remove_file(&out_path);
        bail!("minting {workload:?}'s token via channel-token mint failed: {stderr}");
    }
    let read_result = std::fs::read_to_string(&out_path);
    let _ = std::fs::remove_file(&out_path);
    let token = read_result
        .context("reading the minted channel token from --credential-out")?
        .trim()
        .to_string();

    Ok(MintedChannelToken {
        token,
        admin_addr,
        admin_binary,
        admin_token,
        _coordinator_pf: coordinator_pf,
        _pg_pf: pg_pf,
    })
}

// ---------- Task 6 (signed_webhook, docs/specs/2026-10-01-v2-signed-
// webhook.md): the fake Slack signer, the local `reference/channel-webhook`
// process, and reply-polling helpers shared by `signed_webhook.rs`. The
// vehicle itself is run the same way `channel_http_binary`/
// `ChannelHttpProcess` already run `reference/channel-http` -- a plain
// local host process dialing the coordinator through a port-forward, NOT
// a k8s Deployment -- matching this repo's own established convention for
// every OTHER adapter that only ever receives a push (an HTTP POST) and
// has no live external counterpart to dial outbound (channel-irc/
// channel-matrix are deployed in-cluster only because they must reach a
// real external Ergo/Conduit server through the broker's tunnel; this
// adapter has no such requirement). ----------

/// A fixed, e2e-only HMAC secret -- never a real Slack signing secret,
/// matching every other e2e credential this harness seeds (fake-llm's
/// token, the Matrix bot's test password).
pub const E2E_SLACK_SIGNING_SECRET: &str = "e2e-fixture-signing-secret";

pub struct SignedSlackEvent {
    pub body: Vec<u8>,
    pub headers: std::collections::HashMap<String, String>,
}

/// Builds a Slack-Events-API-shaped, genuinely HMAC-signed POST, exactly as
/// a real Slack app would send one -- the e2e test's whole point is
/// exercising the REAL coordinator/broker round trip, not a canned
/// response. Matches the worked example's own `verification_config`
/// exactly (spec §10): `basestring_template: "v0:{timestamp}:{body}"`,
/// `signature_header: x-slack-signature`, `signature_prefix: "v0="`,
/// `timestamp_header: x-slack-request-timestamp`.
pub fn sign_slack_event(
    team_id: &str,
    user: &str,
    channel: &str,
    text: &str,
    event_type: &str,
    bot_id: Option<&str>,
    timestamp_offset_secs: i64,
) -> SignedSlackEvent {
    let ts = (now_secs() + timestamp_offset_secs).to_string();
    let mut event = serde_json::json!({
        "type": event_type, "team_id": team_id,
        "event": { "type": "message", "user": user, "channel": channel, "text": text }
    });
    if let Some(bot_id) = bot_id {
        event["event"]["bot_id"] = serde_json::json!(bot_id);
    }
    let body = serde_json::to_vec(&event).expect("serialising a fixed-shape fixture to JSON");
    let basestring = format!("v0:{ts}:{}", String::from_utf8_lossy(&body));
    use hmac::{Hmac, Mac};
    let sig = Hmac::<sha2::Sha256>::new_from_slice(E2E_SLACK_SIGNING_SECRET.as_bytes())
        .expect("HMAC accepts a key of any length")
        .chain_update(basestring.as_bytes())
        .finalize()
        .into_bytes();
    let mut headers = std::collections::HashMap::new();
    headers.insert("x-slack-request-timestamp".to_string(), ts);
    headers.insert(
        "x-slack-signature".to_string(),
        format!("v0={}", hex::encode(sig)),
    );
    SignedSlackEvent { body, headers }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Builds `reference/channel-webhook` for local (non-cluster) execution --
/// same pattern as `channel_http_binary` above.
pub fn channel_webhook_binary() -> Result<std::path::PathBuf> {
    let mut repo_root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    repo_root.pop(); // e2e/ -> repo root
    let manifest_path = repo_root.join("Cargo.toml");
    let status = Command::new(env!("CARGO"))
        .env("CC", "/usr/bin/x86_64-linux-gnu-gcc-14")
        .args(["build", "-p", "kubeclaw-channel-webhook", "--manifest-path"])
        .arg(&manifest_path)
        .status()
        .context("failed to invoke `cargo build -p kubeclaw-channel-webhook`")?;
    if !status.success() {
        bail!("building reference/channel-webhook failed");
    }
    let bin = repo_root.join("target/debug/kubeclaw-channel-webhook");
    if !bin.exists() {
        bail!("expected reference adapter binary at {bin:?} - did the package name change?");
    }
    Ok(bin)
}

/// A locally-run `reference/channel-webhook` process, killed on drop. Unlike
/// `ChannelHttpProcess`, this vehicle exposes no `/healthz` route (it has
/// exactly one route, `POST /webhook` -- Task 6's own minimality
/// instruction), so readiness is a bare TCP connect retry against its own
/// listener instead.
pub struct WebhookProcess {
    child: std::process::Child,
    pub http_addr: String,
}

impl WebhookProcess {
    pub fn start(
        binary: &std::path::Path,
        coordinator_addr: &str,
        instance_id: &str,
        credential_file: &std::path::Path,
    ) -> Result<WebhookProcess> {
        let http_port = free_port();
        let http_addr = format!("127.0.0.1:{http_port}");
        let child = Command::new(binary)
            .env("KUBECLAW_COORDINATOR_ADDR", coordinator_addr)
            .env("KUBECLAW_CHANNEL_INSTANCE_ID", instance_id)
            .env("KUBECLAW_CHANNEL_TYPE", "slack")
            .env("KUBECLAW_CHANNEL_CREDENTIAL_FILE", credential_file)
            .env("KUBECLAW_HTTP_BIND", &http_addr)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("failed to spawn reference channel-webhook adapter")?;
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if std::net::TcpStream::connect(&http_addr).is_ok() {
                return Ok(WebhookProcess { child, http_addr });
            }
            if Instant::now() >= deadline {
                bail!("HARNESS_BROKEN: reference channel-webhook adapter never bound {http_addr}");
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

impl Drop for WebhookProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Polls `message`/`conversation` for the latest assistant reply in
/// `conversation_ref` -- the same signal `turn.rs`'s own inline query
/// trusts (go-httpbin/tool-result proofs aside, a non-empty assistant
/// message in the right conversation is this schema's one durable record
/// of "a turn actually completed"). Used as the positive control every
/// refusal test in `signed_webhook.rs` sits alongside.
pub fn await_reply_in_conversation(conversation_ref: &str, budget: Duration) -> Result<String> {
    let sql = format!(
        "SELECT coalesce(m.content->0->>'text', '') FROM message m \
         JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.conversation_ref = '{conversation_ref}' AND m.role = 'assistant' \
         ORDER BY m.created_at DESC LIMIT 1"
    );
    let deadline = Instant::now() + budget;
    loop {
        let seen = psql_scalar(&sql)?;
        if !seen.is_empty() {
            return Ok(seen);
        }
        if Instant::now() >= deadline {
            bail!(
                "no assistant reply ever appeared in conversation {conversation_ref:?} within {budget:?}"
            );
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Count of assistant replies ever recorded in `conversation_ref` --
/// `0` if the conversation was never even created (every refused
/// `signed_webhook` delivery stops before `load_or_create_conversation`
/// runs, so this is also the right "no reply" signal for a refusal that
/// never got as far as creating a conversation row at all).
pub fn count_replies_in_conversation(conversation_ref: &str) -> Result<usize> {
    let sql = format!(
        "SELECT count(*) FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.conversation_ref = '{conversation_ref}' AND m.role = 'assistant'"
    );
    psql_scalar(&sql)?
        .parse::<usize>()
        .context("parsing a reply count back from psql")
}

/// Settles for `settle`, then asserts no assistant reply ever appeared in
/// `conversation_ref` -- the negative counterpart to
/// `await_reply_in_conversation`, used by every `signed_webhook.rs`
/// refusal case.
pub fn assert_no_reply_in_conversation(conversation_ref: &str, settle: Duration) -> Result<()> {
    std::thread::sleep(settle);
    let n = count_replies_in_conversation(conversation_ref)?;
    if n != 0 {
        bail!("expected no assistant reply in conversation {conversation_ref:?}, found {n}");
    }
    Ok(())
}

/// Strips ANSI SGR escape sequences (`ESC [ ... <letter>`) from `s`.
/// `tracing_subscriber::fmt::init()` (the plain shorthand every binary in
/// this repo's `main()` uses, with no `.with_ansi(false)`) colorizes its
/// output UNCONDITIONALLY -- confirmed empirically (a throwaway probe
/// using this repo's own pinned `tracing`/`tracing-subscriber` versions
/// still emitted color codes with stdout redirected to a plain file, i.e.
/// no TTY-ness auto-detection kicks in for this shorthand) -- so a raw
/// `kubectl logs` capture has escape codes interleaved between a field's
/// name and its `=`/value (e.g. `reason` and `="signature_invalid"` are
/// separated by a reset+dim sequence). A naive substring match on
/// `reason="signature_invalid"` against the raw bytes never matches.
/// `wait_for_log_line` strips this before comparing so every caller's
/// needle can be written as the human-readable line it actually reads.
pub fn strip_ansi_codes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next(); // consume '['
            for next in chars.by_ref() {
                if next.is_ascii_alphabetic() {
                    break; // final byte of the CSI sequence (commonly 'm')
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Polls `deployment/<deployment>`'s current logs (ANSI-stripped, see
/// `strip_ansi_codes`) until they contain `needle`, or bails with the
/// last-observed log tail on timeout. Moved here from `matrix.rs` (Task 6
/// fix round 1) so `signed_webhook.rs` can reuse it instead of a second
/// copy -- `matrix.rs`'s own original doc comment explained its purpose:
/// polling for POSITIVE evidence an event actually happened (there, the
/// adapter's own `event_id=...` re-forward line; here, the coordinator's
/// own `reason="..."` rejection line) before any assertion that depends on
/// it runs, rather than a fixed sleep that can race a slow cluster.
pub fn wait_for_log_line(deployment: &str, needle: &str, budget: Duration) -> Result<()> {
    let deadline = Instant::now() + budget;
    let mut last_logs = String::new();
    loop {
        if let Ok(logs) = deployment_logs(deployment) {
            let clean = strip_ansi_codes(&logs);
            if clean.contains(needle) {
                return Ok(());
            }
            last_logs = clean;
        }
        if Instant::now() >= deadline {
            bail!(
                "timed out after {budget:?} waiting for deployment/{deployment}'s logs to \
                 contain {needle:?} -- last observed logs:\n{last_logs}"
            );
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Matches `KUBECLAW_OIDC_ISSUER` (coordinator.yaml) and the `issuer:` line
/// in dex.yaml's ConfigMap exactly -- the coordinator's `OidcVerifier`
/// rejects any token whose `iss` claim disagrees with this string.
pub const DEX_ISSUER: &str = "http://dex.kubeclaw-e2e.svc.cluster.local:5556";
pub const OIDC_CLIENT_ID: &str = "kubeclaw-web";
/// dex.yaml's second static client: the ADMIN audience (`KUBECLAW_ADMIN_OIDC_AUDIENCE`).
pub const ADMIN_OIDC_CLIENT_ID: &str = "kubeclaw-admin";
pub const ADMIN_OIDC_CLIENT_SECRET: &str = "kubeclaw-admin-secret-e2e";
pub const ADMIN_OIDC_REDIRECT_URI: &str = "http://localhost/admin-callback";
pub const WEB_OIDC_CLIENT_SECRET: &str = "kubeclaw-web-secret-e2e";
pub const WEB_OIDC_REDIRECT_URI: &str =
    "http://channel-web.kubeclaw-e2e.svc.cluster.local:8080/callback";

/// Mints an ID token for `client_id` straight from Dex (authorization code
/// flow with the client secret, no PKCE, driven by hand with redirects off),
/// so a test can hold a token for either audience without channel-web.
/// `client` must have redirects disabled.
pub fn dex_id_token(
    client: &reqwest::blocking::Client,
    dex_local_base: &str,
    client_id: &str,
    client_secret: &str,
    redirect_uri: &str,
) -> Result<String> {
    let enc = |s: &str| -> String {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    (b as char).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect()
    };
    let auth_url = format!(
        "{dex_local_base}/auth?client_id={}&redirect_uri={}&response_type=code&scope={}&state=e2e",
        enc(client_id),
        enc(redirect_uri),
        enc("openid email"),
    );
    let hop1 = follow_redirect(client, &auth_url)?;
    let hop2 = follow_redirect(client, &rewrite_location(&hop1, dex_local_base))?;
    let hop3 = follow_redirect(client, &rewrite_location(&hop2, dex_local_base))?;
    let code = hop3
        .split(['?', '&'])
        .find_map(|kv| kv.strip_prefix("code="))
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("Dex's final redirect carried no code: {hop3}"))?;
    let resp = client
        .post(format!("{dex_local_base}/token"))
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("redirect_uri", redirect_uri),
            ("client_id", client_id),
            ("client_secret", client_secret),
        ])
        .send()
        .context("POST dex /token failed")?;
    let status = resp.status();
    let body: serde_json::Value = resp.json().context("parsing dex /token response")?;
    body["id_token"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("dex /token ({status}) returned no id_token: {body:?}"))
}

/// POSTs `/message` to channel-web, retrying a `503 coordinator link down`
/// briefly. channel-web's readiness probe is a bare TCP check on its own
/// HTTP listener (unlike capability-echo's, it binds that listener before
/// its background gRPC session to the coordinator is necessarily
/// established -- see `reference/channel-web/src/main.rs`'s `main`), so a
/// request sent the instant `wait_for_ready` returns can race that link's
/// own retry/backoff loop. This is not masking a real failure: a
/// persistent 503 here still fails after the retry budget, this only
/// absorbs the startup race.
pub fn post_message(
    client: &reqwest::blocking::Client,
    web_base: &str,
    id_token: &str,
    conversation: &str,
    text: &str,
    idempotency_key: &str,
) -> Result<reqwest::blocking::Response> {
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let resp = client
            .post(format!("{web_base}/message"))
            .bearer_auth(id_token)
            .json(&serde_json::json!({
                "conversation": conversation,
                "text": text,
                "idempotency_key": idempotency_key,
            }))
            .send()
            .with_context(|| format!("POST /message ({idempotency_key}) failed"))?;
        if resp.status() != reqwest::StatusCode::SERVICE_UNAVAILABLE
            || std::time::Instant::now() >= deadline
        {
            return Ok(resp);
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

pub fn wait_for_ready(name: &str) -> Result<()> {
    let outcome = wait_for_deployment(name, Duration::from_secs(90));
    if outcome != RolloutOutcome::Ready {
        bail!("HARNESS_BROKEN: deployment/{name} never became Ready -- is its manifest applied and image built?");
    }
    Ok(())
}

// ---------- OIDC helpers: driving Authorization Code + PKCE by hand ----------

/// Rewrites a `Location` header's path+query onto `local_base`
/// (`http://127.0.0.1:<port>`). Both Dex and channel-web only ever
/// redirect within their own origin or to the other's in-cluster DNS name
/// -- neither is reachable directly from this test process, which only
/// holds port-forwards to each -- so borrowing just the path+query and
/// re-basing it onto whichever port-forward this hop targets is always
/// correct here, and needs no URL-parsing dependency this crate doesn't
/// already have.
pub fn rewrite_location(location: &str, local_base: &str) -> String {
    let path_and_query = location
        .strip_prefix("http://")
        .or_else(|| location.strip_prefix("https://"))
        .and_then(|rest| rest.split_once('/'))
        .map(|(_, p)| format!("/{p}"))
        .unwrap_or_else(|| location.to_string());
    format!("{local_base}{path_and_query}")
}

/// GETs `url` with redirects disabled and returns the `Location` header --
/// every hop in this dance is a 3xx, so a non-redirect response here is
/// always this test's own setup being wrong, never a valid outcome to fall
/// through silently on.
pub fn follow_redirect(client: &reqwest::blocking::Client, url: &str) -> Result<String> {
    let resp = client
        .get(url)
        .send()
        .with_context(|| format!("GET {url} failed"))?;
    if !resp.status().is_redirection() {
        bail!(
            "expected a redirect from {url}, got {}: {}",
            resp.status(),
            resp.text().unwrap_or_default()
        );
    }
    resp.headers()
        .get(reqwest::header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("redirect from {url} carried no Location header"))
}

/// Drives the full Authorization Code + PKCE dance against the real,
/// in-cluster Dex through two port-forwards, exactly as far as the
/// coordinator's own `OidcVerifier` never goes (this adapter never fetches
/// JWKS or holds the client secret) -- and returns the resulting ID token.
///
/// `dex_local_base`/`web_local_base` are the `http://127.0.0.1:<port>`
/// bases of the `dex` and `channel-web` port-forwards. `conversation` is
/// the value channel-web's `/login?conversation=` binds the PKCE verifier
/// to.
pub fn login_via_dex(
    client: &reqwest::blocking::Client,
    dex_local_base: &str,
    web_local_base: &str,
    conversation: &str,
) -> Result<String> {
    // Hop 1: channel-web's own /login mints verifier+state and 302s to
    // Dex's real /auth (an in-cluster DNS name we rewrite onto our own
    // Dex port-forward -- see `rewrite_location`'s doc comment).
    let login_url = format!("{web_local_base}/login?conversation={conversation}");
    let hop1 = follow_redirect(client, &login_url)?;
    assert!(
        hop1.contains(&format!("client_id={OIDC_CLIENT_ID}")),
        "channel-web's /login must redirect to Dex with the configured client_id: {hop1}"
    );
    // D5 (gap-closure): channel-web must request the `groups` scope
    // (KUBECLAW_OIDC_SCOPES, channel-web.yaml) -- without it, no
    // spec-compliant IdP (Dex included) ever puts a `groups` claim in the
    // ID token, and the coordinator's group-based RBAC sync
    // (`reconcile_groups`) has nothing to reconcile. Asserted here, at
    // hop 1, so a future revert of that config fails loudly right away
    // rather than three hops later as an opaque "unknown tool".
    assert!(
        hop1.contains("scope=") && hop1.contains("groups"),
        "channel-web's /login must request the groups scope: {hop1}"
    );
    let auth_url = rewrite_location(&hop1, dex_local_base);

    // Hop 2: Dex's /auth picks the (only) connector -- mockCallback --
    // and redirects to /auth/mock with the same query.
    let hop2 = follow_redirect(client, &auth_url)?;
    let mock_url = rewrite_location(&hop2, dex_local_base);

    // Hop 3: mockCallback asserts its fixed test identity with no user
    // interaction and redirects to Dex's own internal /callback.
    let hop3 = follow_redirect(client, &mock_url)?;
    let dex_callback_url = rewrite_location(&hop3, dex_local_base);

    // Hop 4: Dex's /callback issues the authorization `code` and redirects
    // to channel-web's /callback (again rewritten onto our own
    // port-forward, this time channel-web's).
    let hop4 = follow_redirect(client, &dex_callback_url)?;
    let web_callback_url = rewrite_location(&hop4, web_local_base);
    assert!(
        web_callback_url.contains("code=") && web_callback_url.contains("state="),
        "Dex's own /callback must hand back an authorization code and state: {web_callback_url}"
    );

    // Hop 5: channel-web's /callback exchanges the code (through the
    // broker's credentialled oidc-token catalog entry, never holding the
    // client secret itself) and returns the verified ID token as JSON.
    let resp = client
        .get(&web_callback_url)
        .send()
        .context("GET channel-web /callback failed")?;
    assert!(
        resp.status().is_success(),
        "channel-web's /callback must succeed once Dex hands back a valid code: {} / {}",
        resp.status(),
        resp.text().unwrap_or_default()
    );
    let body: serde_json::Value = resp
        .json()
        .context("parsing channel-web /callback response")?;
    body["id_token"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("channel-web /callback carried no id_token: {body:?}"))
}

/// The terminal SSE event of a `/message` response (`{"done":true,"text":...}`
/// plus `attachments` / `consulted_links` when the turn carried any).
pub fn final_event(resp: reqwest::blocking::Response) -> Result<serde_json::Value> {
    let status = resp.status();
    let body = resp.text().context("reading the SSE body")?;
    assert!(status.is_success(), "the channel returned {status}: {body}");
    parse_sse_events(&body)
        .pop()
        .with_context(|| format!("no SSE events: {body}"))
}

/// The `text` of the last SSE event of a `/message` response.
pub fn final_text(resp: reqwest::blocking::Response) -> Result<String> {
    Ok(final_event(resp)?["text"]
        .as_str()
        .unwrap_or_default()
        .to_string())
}

/// The first JSON object in `text` (fake-llm prefixes a tool result with "tool result received: ").
pub fn first_json_object(text: &str) -> Result<serde_json::Value> {
    let start = text
        .find('{')
        .with_context(|| format!("no JSON object in {text:?}"))?;
    serde_json::Deserializer::from_str(&text[start..])
        .into_iter::<serde_json::Value>()
        .next()
        .context("empty JSON stream")?
        .context("parsing the JSON object")
}

/// A logged-in OIDC session on the web channel: port-forwards stay up for its lifetime.
pub struct OidcWebSession {
    pub client: reqwest::blocking::Client,
    pub web_base: String,
    pub id_token: String,
    pub conversation: String,
    _dex: PortForward,
    _web: PortForward,
}

impl OidcWebSession {
    /// Posts `text` into this session's conversation and returns the final reply text.
    pub fn say(&self, text: &str, idempotency_key: &str) -> Result<String> {
        final_text(post_message(
            &self.client,
            &self.web_base,
            &self.id_token,
            &self.conversation,
            text,
            idempotency_key,
        )?)
    }

    /// A fresh Dex login for the same (fixed mock) identity and conversation: a long test uses it
    /// before a late call instead of holding the first token past Dex's `idTokens` lifetime.
    pub fn fresh_token(&self) -> Result<String> {
        let dex_base = format!("http://127.0.0.1:{}", self._dex.local_port);
        login_via_dex(&self.client, &dex_base, &self.web_base, &self.conversation)
            .context("re-logging in through Dex for a fresh token")
    }
}

/// Everything the existing OIDC e2e tests inline after seeding: mint channel-web's workload token,
/// store it with the channel credential, restart channel-web, wait for dex and capability-echo,
/// port-forward and complete the Dex Authorization Code + PKCE login.
pub fn start_oidc_web_session(
    channel_credential: &str,
    conversation: &str,
) -> Result<OidcWebSession> {
    let minted = mint_channel_token_via_cli(
        "e2e-oidc-web-admin",
        "oidc-web-admin-pw-e2e",
        "web",
        "oidc-token",
        "channel-web",
    )
    .context("minting channel-web's token via channel-token mint")?;
    create_binary_secret_multi(
        "channel-web-credentials",
        &[
            ("credential", channel_credential.as_bytes()),
            ("token", minted.token.as_bytes()),
        ],
    )?;
    kubectl(&[
        "-n",
        NAMESPACE,
        "rollout",
        "restart",
        "deployment/channel-web",
    ])
    .context("restarting channel-web after seeding its credentials Secret")?;
    kubectl(&[
        "-n",
        NAMESPACE,
        "rollout",
        "status",
        "deployment/channel-web",
        "--timeout=120s",
    ])
    .context("channel-web never became ready after its credentials Secret was seeded")?;
    wait_for_ready("dex")?;
    wait_for_ready("capability-echo")?;
    let dex = PortForward::start("dex", 5556)?;
    let web = PortForward::start("channel-web", 8080)?;
    let dex_base = format!("http://127.0.0.1:{}", dex.local_port);
    let web_base = format!("http://127.0.0.1:{}", web.local_port);
    // 90 s, matching the unverified half's client: a tool-Job turn outlasts reqwest's 30 s default.
    // Only this session's client; other OIDC tests build their own and are unaffected.
    let client = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(90))
        .build()?;
    let id_token = login_via_dex(&client, &dex_base, &web_base, conversation)
        .context("driving the OIDC Authorization Code + PKCE flow against the real Dex")?;
    Ok(OidcWebSession {
        client,
        web_base,
        id_token,
        conversation: conversation.to_string(),
        _dex: dex,
        _web: web,
    })
}

/// What the cluster says about one Deployment: its pod-template marker and its rollout status.
fn deployment_state(name: &str) -> Result<(Option<String>, RolloutStatus)> {
    let raw = kubectl(&["-n", NAMESPACE, "get", &format!("deployment/{name}"), "-o", "json"])
        .with_context(|| format!("reading deployment/{name}"))?;
    let v: serde_json::Value = serde_json::from_str(&raw).with_context(|| format!("parsing deployment/{name}"))?;
    let n = |p: &serde_json::Value| p.as_i64().unwrap_or(0);
    let marker = v["spec"]["template"]["metadata"]["annotations"][KEYRING_MARKER]
        .as_str()
        .map(str::to_string);
    Ok((
        marker,
        RolloutStatus {
            generation: n(&v["metadata"]["generation"]),
            observed_generation: n(&v["status"]["observedGeneration"]),
            replicas: n(&v["status"]["replicas"]),
            updated: n(&v["status"]["updatedReplicas"]),
            ready: n(&v["status"]["readyReplicas"]),
        },
    ))
}

/// The Secret's marker and, when `keyring.json` parses, the ring. `None` when the Secret does not exist. Key material stays in memory.
fn read_signing_secret() -> Result<Option<(Option<String>, Option<KeyRing>)>> {
    use base64::Engine;
    let out = kubectl_cmd()
        .args(["-n", NAMESPACE, "get", "secret", "broker-signing-key", "--ignore-not-found", "-o", "json"])
        .stdin(Stdio::null())
        .output()
        .context("failed to spawn kubectl get secret")?;
    if !out.status.success() {
        bail!("kubectl get secret broker-signing-key failed ({})", out.status);
    }
    if out.stdout.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    // Dropping the parse error's detail on purpose: it could quote Secret bytes.
    let v: serde_json::Value =
        serde_json::from_slice(&out.stdout).map_err(|_| anyhow::anyhow!("the Secret JSON did not parse"))?;
    let marker = v["metadata"]["annotations"][KEYRING_MARKER].as_str().map(str::to_string);
    let ring = v["data"]["keyring.json"]
        .as_str()
        .and_then(|b| base64::engine::general_purpose::STANDARD.decode(b).ok())
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|s| KeyRing::from_json(&s).ok());
    Ok(Some((marker, ring)))
}

/// On the adopt path: waits (via `wait_for_rollout_stable`) only when `adopt_needs_settle` says old pods linger.
fn settle_if_pods_linger(name: &str, selector: &str, replicas: i64, rollout_timeout: Duration) -> Result<()> {
    let raw = kubectl(&["-n", NAMESPACE, "get", "pods", "-l", selector, "-o", "json"])
        .with_context(|| format!("listing the {name} pods"))?;
    let v: serde_json::Value = serde_json::from_str(&raw).with_context(|| format!("parsing the {name} pod list"))?;
    let items = v["items"].as_array().cloned().unwrap_or_default();
    let terminating = items.iter().filter(|p| !p["metadata"]["deletionTimestamp"].is_null()).count();
    if adopt_needs_settle(items.len(), terminating, replicas) {
        wait_for_rollout_stable(name, selector, rollout_timeout, Duration::from_secs(60))
            .with_context(|| format!("the {name} had lingering old pods that never finished terminating"))?;
    }
    Ok(())
}

/// Adopt the Secret's key when the cluster proves the running pods hold it (`keyring_adoption`), else the full bring-up. Either way
/// the image CHECK is widened (D9), so the database is the same on both paths. No process-level cache: `shared_ring` adds that.
/// Assumes serial e2e processes (one at a time, as `gate.sh` runs them): the Secret and the two Deployments are read non-atomically,
/// and bring-up takes no cross-process lock.
pub fn adopt_or_bring_up() -> Result<(KeyRing, KeyringDecision)> {
    with_housekeeping(|| {
        let (marker, ring) = read_signing_secret()?.unwrap_or((None, None));
        let (b_marker, b_roll) = deployment_state("broker")?;
        let (c_marker, c_roll) = deployment_state("coordinator")?;
        let decision = keyring_adoption(
            ring.is_some(),
            marker.as_deref(),
            [b_marker.as_deref(), c_marker.as_deref()],
            [b_roll, c_roll],
        );
        match (decision, ring) {
            (KeyringDecision::Adopt, Some(ring)) => {
                // A complete rollout can still have an old-key pod Terminating (status counts skip it): settle first, only if so.
                settle_if_pods_linger("broker", "app=broker", b_roll.replicas, Duration::from_secs(120))?;
                settle_if_pods_linger("coordinator", "app=coordinator", c_roll.replicas, Duration::from_secs(180))?;
                relax_tool_image_check_for_local_images()?;
                Ok((ring, decision))
            }
            _ => Ok((bring_up_broker_and_coordinator()?, decision)),
        }
    })
}

/// The shared signing key + broker + coordinator, once per test binary: adopted from the cluster when possible (D7), else brought up.
pub fn shared_ring() -> &'static KeyRing {
    static RING: std::sync::OnceLock<KeyRing> = std::sync::OnceLock::new();
    RING.get_or_init(|| {
        adopt_or_bring_up()
            .expect("adopt or bring up the shared signing key, broker and coordinator")
            .0
    })
}

/// Writes a channel credential to a process-unique temp file (the older e2e
/// files each carry a private copy of this; new files use this one).
pub fn write_temp_credential(name: &str, credential: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-credential-{name}-{}",
        std::process::id()
    ));
    std::fs::write(&path, credential).expect("failed to write channel credential temp file");
    path
}

impl ChannelHttpProcess {
    fn post(
        &self,
        user: &str,
        conversation: &str,
        text: &str,
        idempotency_key: &str,
    ) -> Result<reqwest::blocking::Response> {
        reqwest::blocking::Client::new()
            .post(format!("http://{}/message", self.http_addr))
            .json(&serde_json::json!({
                "user": user,
                "conversation": conversation,
                "text": text,
                "idempotency_key": idempotency_key,
            }))
            .timeout(Duration::from_secs(60))
            .send()
            .with_context(|| format!("POST /message ({idempotency_key}) failed"))
    }

    /// POSTs one message and returns the final SSE event's `text`.
    pub fn say(
        &self,
        user: &str,
        conversation: &str,
        text: &str,
        idempotency_key: &str,
    ) -> Result<String> {
        final_text(self.post(user, conversation, text, idempotency_key)?)
    }

    /// POSTs one message and returns the terminal SSE event (rich fields included).
    pub fn say_done(
        &self,
        user: &str,
        conversation: &str,
        text: &str,
        idempotency_key: &str,
    ) -> Result<serde_json::Value> {
        final_event(self.post(user, conversation, text, idempotency_key)?)
    }

    /// The Ends channel-http received with no waiting request, oldest first (`GET /unsolicited`).
    pub fn unsolicited(&self) -> Result<Vec<serde_json::Value>> {
        let resp = reqwest::blocking::Client::new()
            .get(format!("http://{}/unsolicited", self.http_addr))
            .timeout(Duration::from_secs(10))
            .send()
            .context("GET /unsolicited")?;
        let status = resp.status();
        let body = resp.text().context("reading the /unsolicited body")?;
        ensure!(status.is_success(), "GET /unsolicited returned {status}: {body}");
        let v: serde_json::Value = serde_json::from_str(&body)
            .with_context(|| format!("GET /unsolicited body was not JSON: {body}"))?;
        v["ends"]
            .as_array()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("GET /unsolicited has no ends array: {body}"))
    }

    /// POSTs one message and returns the HTTP status with the raw SSE body, never asserting on either
    /// (a refused message, e.g. `conversation_not_owned`, is data to the caller).
    pub fn say_raw(&self, user: &str, conversation: &str, text: &str, idempotency_key: &str) -> Result<(u16, String)> {
        let resp = self.post(user, conversation, text, idempotency_key)?;
        let status = resp.status().as_u16();
        Ok((status, resp.text().context("reading the SSE body")?))
    }

    /// `POST /cancel`: returns the adapter's reply `{cancelled, text, error}` (the coordinator's own
    /// answer to the CANCEL, see the spec's R4).
    pub fn cancel(&self, user: &str, conversation: &str) -> Result<serde_json::Value> {
        let resp = reqwest::blocking::Client::new()
            .post(format!("http://{}/cancel", self.http_addr))
            .json(&serde_json::json!({"user": user, "conversation": conversation}))
            .timeout(Duration::from_secs(30))
            .send()
            .context("POST /cancel failed")?;
        let status = resp.status();
        let body = resp.text().unwrap_or_default();
        if !status.is_success() {
            bail!("POST /cancel returned {status}: {body}");
        }
        serde_json::from_str(&body)
            .with_context(|| format!("POST /cancel body was not JSON: {body}"))
    }

    /// Starts `POST /message` on a background thread and returns a handle yielding the final SSE text,
    /// so a test can act (cancel, post another message) while the turn runs.
    pub fn say_in_background(
        &self,
        user: &str,
        conversation: &str,
        text: &str,
        idempotency_key: &str,
    ) -> std::thread::JoinHandle<Result<String>> {
        let addr = self.http_addr.clone();
        let body = serde_json::json!({
            "user": user,
            "conversation": conversation,
            "text": text,
            "idempotency_key": idempotency_key,
        });
        std::thread::spawn(move || {
            let resp = reqwest::blocking::Client::new()
                .post(format!("http://{addr}/message"))
                .json(&body)
                .timeout(Duration::from_secs(180))
                .send()
                .context("background POST /message failed")?;
            final_text(resp)
        })
    }
}

/// Fails fast with the instruction when the cluster's coordinator predates G5a (its image has no
/// `/admin/turns`), so a stale cluster is a one-line diagnosis, not a cancel that silently never
/// stops anything.
pub fn turn_control_configured(session: &AdminSession) -> Result<()> {
    session.json(&["turn", "list"]).map(|_| ()).map_err(|e| {
        anyhow::anyhow!(
            "PRECONDITION: the coordinator does not serve /admin/turns ({e:#}); the cluster \
             predates G5a: rebuild and re-apply with `cd e2e && ./cluster-up.sh`"
        )
    })
}

/// Fails fast with the instruction when the cluster predates G5c: the coordinator lacks `KUBECLAW_BACKGROUND_JOBS_MAX=4` (the
/// overlay is applied only at cluster-up), its Role cannot `patch` jobs, or `tool-slow:e2e` was never built.
pub fn background_jobs_configured(_session: &AdminSession) -> Result<()> {
    let env = kubectl(&["-n", NAMESPACE, "get", "deployment/coordinator", "-o", "jsonpath={.spec.template.spec.containers[0].env[*].name}"])?;
    let max = kubectl(&["-n", NAMESPACE, "get", "deployment/coordinator", "-o", "jsonpath={.spec.template.spec.containers[0].env[?(@.name==\"KUBECLAW_BACKGROUND_JOBS_MAX\")].value}"])?;
    ensure!(
        max.trim() == "4",
        "PRECONDITION: KUBECLAW_BACKGROUND_JOBS_MAX is {max:?}, the cap test needs \"4\": re-apply with `kubectl apply -k e2e/manifests` (`cd e2e && ./cluster-up.sh`)"
    );
    ensure!(
        env.split_whitespace().any(|n| n == "KUBECLAW_BACKGROUND_JOBS_MAX"),
        "PRECONDITION: the coordinator has no KUBECLAW_BACKGROUND_JOBS_MAX: this cluster predates G5c -- rebuild and re-apply with `cd e2e && ./cluster-up.sh` (`kubectl apply -k e2e/manifests`) (env names seen: {env})"
    );
    // `kubectl auth can-i` exits 1 for "no": an Err here is the same finding.
    let can = kubectl(&["-n", NAMESPACE, "auth", "can-i", "patch", "jobs.batch", &format!("--as=system:serviceaccount:{NAMESPACE}:coordinator")]).unwrap_or_default();
    ensure!(
        can.trim() == "yes",
        "PRECONDITION: the coordinator ServiceAccount cannot patch jobs (answered {can:?}): re-apply with `cd e2e && ./cluster-up.sh` (`kubectl apply -k e2e/manifests`)"
    );
    let inspect = Command::new("timeout")
        .args(["60", "minikube", "-p", &kube_context(), "ssh", "--", "docker image inspect tool-slow:e2e --format ok"])
        .output()
        .context("running `minikube ssh` to look for tool-slow:e2e")?;
    ensure!(
        inspect.status.success(),
        "PRECONDITION: the image tool-slow:e2e is missing from the cluster's docker daemon -- run `cd e2e && ./cluster-up.sh`"
    );
    Ok(())
}

/// The `idTokens: "<n>m|s"` lifetime in a Dex config (e2e/manifests/dex.yaml); `None` when absent or unparsable.
pub fn parse_dex_lifetime(dex_yaml: &str) -> Option<Duration> {
    let line = dex_yaml.lines().find(|l| l.trim_start().starts_with("idTokens:"))?;
    let v = line.split_once(':')?.1.trim().trim_matches('"');
    let (n, unit) = v.split_at(v.len().checked_sub(1)?);
    let n: u64 = n.parse().ok()?;
    match unit {
        "s" => Some(Duration::from_secs(n)),
        "m" => Some(Duration::from_secs(n * 60)),
        _ => None,
    }
}

/// The coordinator's configured `KUBECLAW_OIDC_CLOCK_SKEW_SECS` (60 when the Deployment does not set it).
pub fn coordinator_clock_skew() -> Result<Duration> {
    let v = kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "deployment/coordinator",
        "-o",
        r#"jsonpath={.spec.template.spec.containers[0].env[?(@.name=="KUBECLAW_OIDC_CLOCK_SKEW_SECS")].value}"#,
    ])?;
    Ok(Duration::from_secs(v.trim().parse().unwrap_or(60)))
}

/// `prefix-<nanoseconds>`: a name unique per call, for conversations, idempotency keys and external ids.
pub fn unique(prefix: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{prefix}-{nanos}")
}

/// Polls `probe` every `interval` until it returns `Some(v)` (or `budget` runs out). `probe` returns
/// `Err` for a probe that itself failed (never a legitimate value) and `Ok(None)` for "not yet"; the
/// timeout error carries `what` and the last `describe`d state so a failure names what it saw.
pub fn wait_until<T>(
    what: &str,
    budget: Duration,
    interval: Duration,
    mut probe: impl FnMut() -> Result<Option<T>>,
    describe: impl Fn() -> String,
) -> Result<T> {
    let deadline = Instant::now() + budget;
    loop {
        if let Some(v) = probe()? {
            return Ok(v);
        }
        if Instant::now() >= deadline {
            bail!(
                "{what} did not happen within {budget:?}; last seen: {}",
                describe()
            );
        }
        std::thread::sleep(interval);
    }
}

/// `capability service-token mint <capability>` -> the token, via `--credential-out`. A previous failed run may have
/// left the principal disabled; `enable` is idempotent and fails only when the principal does not exist yet, which
/// is fine (the mint creates it).
pub fn mint_service_token(admin: &AdminSession, capability: &str) -> Result<String> {
    let out = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-svc-{capability}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&out);
    let _ = run_admin_cli(
        &admin.binary,
        &admin.addr,
        &[
            "user",
            "enable",
            &format!("svc:{capability}"),
            "--token",
            &admin.token,
        ],
        None,
    );
    let (ok, _, stderr) = run_admin_cli(
        &admin.binary,
        &admin.addr,
        &[
            "capability",
            "service-token",
            "mint",
            capability,
            "--credential-out",
            out.to_str().unwrap(),
            "--token",
            &admin.token,
        ],
        None,
    )?;
    let read = std::fs::read_to_string(&out);
    let _ = std::fs::remove_file(&out);
    ensure!(ok, "service-token mint for {capability} failed: {stderr}");
    Ok(read
        .context("reading the service token from --credential-out")?
        .trim()
        .to_string())
}

/// POST `http://127.0.0.1:<broker_local_port>/kubeclaw-gateway{path}` (a port-forward to the BROKER: workloads
/// reach the gateway only through its passthrough route) with the token in `x-kubeclaw-delegation`. The body is
/// returned verbatim.
pub fn gateway_post_via_broker(
    broker_local_port: u16,
    path: &str,
    token: &str,
    body: &serde_json::Value,
) -> Result<(u16, String)> {
    let resp = reqwest::blocking::Client::new()
        .post(format!(
            "http://127.0.0.1:{broker_local_port}/kubeclaw-gateway{path}"
        ))
        .header("x-kubeclaw-delegation", token)
        .json(body)
        .timeout(Duration::from_secs(30))
        .send()
        .with_context(|| format!("POST {path} through the broker's kubeclaw-gateway route"))?;
    let status = resp.status().as_u16();
    Ok((
        status,
        resp.text().context("reading the gateway response body")?,
    ))
}

/// `GET http://127.0.0.1:<broker_local_port>/kubeclaw-gateway<path>` with `x-kubeclaw-delegation: <token>`: (status, body text verbatim).
pub fn gateway_get_via_broker(
    broker_local_port: u16,
    path: &str,
    token: &str,
) -> Result<(u16, String)> {
    let resp = reqwest::blocking::Client::new()
        .get(format!(
            "http://127.0.0.1:{broker_local_port}/kubeclaw-gateway{path}"
        ))
        .header("x-kubeclaw-delegation", token)
        .timeout(Duration::from_secs(30))
        .send()
        .with_context(|| format!("GET {path} through the broker's kubeclaw-gateway route"))?;
    let status = resp.status().as_u16();
    Ok((
        status,
        resp.text().context("reading the gateway response body")?,
    ))
}

/// Every upstream call fake-llm has recorded (`GET /debug/calls`, through a port-forward to it), in arrival order.
pub fn fake_llm_call_list(fake_llm_local_port: u16) -> Result<Vec<serde_json::Value>> {
    let v: serde_json::Value = reqwest::blocking::get(format!(
        "http://127.0.0.1:{fake_llm_local_port}/debug/calls"
    ))
    .context("GET /debug/calls")?
    .json()
    .context("fake-llm /debug/calls was not JSON")?;
    let calls = v["calls"]
        .as_array()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("fake-llm /debug/calls has no calls array: {v}"))?;
    ensure!(
        v["count"].as_u64() == Some(calls.len() as u64),
        "fake-llm /debug/calls count disagrees with its calls array: {v}"
    );
    Ok(calls)
}

/// Fails fast with the instruction when the cluster's coordinator predates G5b (its image has no
/// `/admin/tasks`), so a stale cluster is a one-line diagnosis, not an opaque 404 deep in a test. No overlay
/// configuration is needed: the capability is registered by the test through the fixture.
pub fn background_tasks_configured(session: &AdminSession) -> Result<()> {
    session
        .json(&["task", "list", "--limit", "1"])
        .map(|_| ())
        .map_err(|e| {
            anyhow::anyhow!(
                "PRECONDITION: the coordinator does not serve /admin/tasks ({e:#}); the cluster predates G5b: \
                 rebuild and re-apply with `cd e2e && ./cluster-up.sh`"
            )
        })
}

/// A logged-in `kubeclaw-admin` session against the deployed coordinator: an
/// idempotent re-seed of a local admin, a port-forward to the admin port and a
/// real `kubeclaw-admin login`. Port-forwards live as long as this value.
pub struct AdminSession {
    pub addr: String,
    pub binary: std::path::PathBuf,
    pub token: String,
    _admin_pf: PortForward,
    _pg_pf: PortForward,
}

/// Forgets the login limiter's per-address failures of the loopback address (`login_attempt` key `ip:127.0.0.1`). Every login a test
/// makes arrives through a kubectl port-forward, so that ONE key counts the failed logins of every file on the cluster, survives
/// coordinator restarts (HA R5 moved the limiter into Postgres) and is never reset by a success; once it passes the five free
/// failures, a later file's right credentials get `429 login_throttled`. A file whose assertions need exact login answers (a 401
/// for a wrong password, a 200 for the right one) calls this first. It touches no `user:` key and no other address.
pub fn forget_loopback_login_failures() -> Result<()> {
    psql_scalar("DELETE FROM login_attempt WHERE key = 'ip:127.0.0.1'").map(|_| ())
}

/// `kubeclaw-admin login` with the right password, waiting out the login limiter. The limiter's per-address backoff is shared by
/// every test file on a cluster (all logins arrive through a port-forward), so a file that runs right after one that fails logins
/// on purpose (`identity`) can be refused with "login throttled" although its own credentials are right. That refusal is retried
/// for up to 90 s; any other failure is returned at once.
pub fn admin_login_waiting_out_throttle(
    binary: &std::path::Path,
    addr: &str,
    username: &str,
    password: &str,
) -> Result<String> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
    loop {
        let (ok, token, stderr) = run_admin_cli(
            binary,
            addr,
            &["login", "--username", username, "--password-stdin"],
            Some(&format!("{password}\n")),
        )?;
        if ok {
            return Ok(token);
        }
        if !stderr.contains("login throttled") || std::time::Instant::now() >= deadline {
            bail!("kubeclaw-admin login failed: {stderr}");
        }
        std::thread::sleep(std::time::Duration::from_secs(3));
    }
}

pub fn admin_session(username: &str, password: &str) -> Result<AdminSession> {
    ensure_control_plane()?;
    let pg_pf = PortForward::start("postgres", 5432)?;
    let database_url = pg_url_host(pg_pf.local_port);
    // Idempotent re-run: a prior run may have left this admin behind (fixed
    // password per caller), so `--if-missing` rather than a SQL delete.
    seed_local_admin_if_missing(&database_url, username, password)?;
    let admin_pf = PortForward::start("coordinator", 9002)?;
    let addr = format!("http://127.0.0.1:{}", admin_pf.local_port);
    let binary = admin_cli_binary()?;
    let token = admin_login_waiting_out_throttle(&binary, &addr, username, password)?;
    Ok(AdminSession {
        addr,
        binary,
        token,
        _admin_pf: admin_pf,
        _pg_pf: pg_pf,
    })
}

impl AdminSession {
    /// Runs `kubeclaw-admin <args> --token <token>` and parses stdout as JSON.
    pub fn json(&self, args: &[&str]) -> Result<serde_json::Value> {
        let mut full: Vec<&str> = args.to_vec();
        full.extend(["--token", &self.token]);
        let (ok, out, err) = run_admin_cli(&self.binary, &self.addr, &full, None)?;
        if !ok {
            bail!("kubeclaw-admin {args:?} failed: {err}");
        }
        serde_json::from_str(&out)
            .with_context(|| format!("kubeclaw-admin {args:?} stdout was not JSON: {out}"))
    }
}

/// `POST http://127.0.0.1:<broker_local_port>/kubeclaw-gateway/v1/service-token` with `{"token": <sa_token>}` through a
/// port-forward to the BROKER (workloads reach the gateway only through its passthrough route). Status and parsed body.
pub fn exchange_via_broker(broker_local_port: u16, sa_token: &str) -> Result<(u16, serde_json::Value)> {
    let resp = reqwest::blocking::Client::new()
        .post(format!("http://127.0.0.1:{broker_local_port}/kubeclaw-gateway/v1/service-token"))
        .json(&serde_json::json!({ "token": sa_token }))
        .timeout(Duration::from_secs(30))
        .send()
        .context("POST /v1/service-token through the broker's kubeclaw-gateway route")?;
    let status = resp.status().as_u16();
    let text = resp.text().context("reading the exchange response body")?;
    Ok((status, serde_json::from_str(&text).unwrap_or(serde_json::Value::Null)))
}

/// Fails fast with the instruction when the cluster predates G6a (the overlay and the images are applied only at
/// cluster-up): the coordinator's `system:auth-delegator` binding, the `coordinator-egress` capability-namespace peer,
/// the exchange route on the DEPLOYED coordinator image and the `capability-external:e2e` image.
pub fn workload_identity_configured() -> Result<()> {
    let can = kubectl(&["auth", "can-i", "create", "tokenreviews.authentication.k8s.io", &format!("--as=system:serviceaccount:{NAMESPACE}:coordinator")]).unwrap_or_default();
    ensure!(
        can.trim() == "yes",
        "PRECONDITION: the coordinator ServiceAccount cannot create tokenreviews (answered {can:?}): re-apply with `cd e2e && ./cluster-up.sh` (`kubectl apply -k e2e/manifests`)"
    );
    let egress = kubectl(&["-n", NAMESPACE, "get", "networkpolicy", "coordinator-egress", "-o", "json"])?;
    ensure!(
        egress.contains("kubeclaw.io/capability-namespace"),
        "PRECONDITION: coordinator-egress has no capability-namespace peer: this cluster predates G6a -- `cd e2e && ./cluster-up.sh`"
    );
    let inspect = Command::new("timeout")
        .args(["60", "minikube", "-p", &kube_context(), "ssh", "--", "docker image inspect capability-external:e2e --format ok"])
        .output()
        .context("running `minikube ssh` to look for capability-external:e2e")?;
    ensure!(
        inspect.status.success(),
        "PRECONDITION: the image capability-external:e2e is missing from the cluster's docker daemon -- run `cd e2e && ./cluster-up.sh`"
    );
    // The deployed coordinator serves the route: GET through the broker is the gateway's 405, a stale image's is a 404.
    let pf = PortForward::start("broker", 8443)?;
    let status = reqwest::blocking::get(format!("http://127.0.0.1:{}/kubeclaw-gateway/v1/service-token", pf.local_port))
        .context("GET /v1/service-token through the broker")?
        .status()
        .as_u16();
    ensure!(
        status == 405,
        "PRECONDITION: GET /kubeclaw-gateway/v1/service-token answered {status}, want 405: the deployed coordinator image predates G6a -- `cd e2e && ./cluster-up.sh`"
    );
    Ok(())
}

/// Finds the `user` row JIT-provisioned (`identity::resolve_or_provision_oidc`)
/// for a subject verified against `DEX_ISSUER` -- its username is always
/// `oidc:<issuer>:<subject>` (never the raw subject alone, and never linked
/// to any pre-existing account by email). Not hardcoded to Dex's own known
/// mock-connector subject encoding: reading it back from whatever this run
/// actually provisioned is what makes this a real assertion about JIT
/// provisioning having happened, rather than an assumption about Dex
/// internals this test doesn't own.
pub fn find_oidc_provisioned_user() -> Result<(String, String)> {
    let username = psql_scalar(&format!(
        "SELECT username FROM \"user\" WHERE username LIKE 'oidc:{DEX_ISSUER}:%' ORDER BY username LIMIT 1"
    ))?;
    if username.is_empty() {
        bail!("no JIT-provisioned user found for issuer {DEX_ISSUER} -- did the first login actually verify?");
    }
    let id = psql_scalar(&format!(
        "SELECT id FROM \"user\" WHERE username = '{username}'"
    ))?;
    if id.is_empty() {
        bail!("HARNESS_BROKEN: found username {username} but no matching id");
    }
    Ok((id, username))
}

/// Grants `invoke <resource>` for each resource to the OIDC principal AND to the web channel's
/// ceiling (both halves of the intersection `authorize()` requires), under `e2e-claims-grant-*` roles.
pub fn grant_resources_to_oidc_principal(user_id: &str, resources: &[&str]) -> Result<()> {
    psql_scalar("DELETE FROM role WHERE name LIKE 'e2e-claims-grant-%'")?;
    for resource in resources {
        psql_scalar(&format!(
            "WITH r AS ( \
                 INSERT INTO role (name) VALUES ('e2e-claims-grant-' || gen_random_uuid()) RETURNING id \
             ), rp AS ( \
                 INSERT INTO role_permission (role_id, verb, resource) \
                 SELECT id, 'invoke', '{resource}' FROM r RETURNING role_id \
             ), rb1 AS ( \
                 INSERT INTO role_binding (role_id, subject_kind, subject_id) \
                 SELECT id, 'user', '{user_id}' FROM r RETURNING role_id \
             ) \
             INSERT INTO role_binding (role_id, subject_kind, subject_id) \
             SELECT id, 'channel_instance', 'web-e2e' FROM r"
        ))?;
    }
    Ok(())
}

/// Fails if `needle` occurs in a full `pg_dump` of the e2e database. Non-vacuous: the dump must be large (a failed `pg_dump` would
/// otherwise count zero matches and "prove" the value is absent).
pub fn assert_absent_from_postgres(needle: &str) -> Result<()> {
    ensure!(
        !needle.is_empty() && !needle.contains('\''),
        "the needle must be non-empty and free of single quotes"
    );
    let pod = kubectl(&["get", "pod", "-n", NAMESPACE, "-l", "app=postgres", "-o", "jsonpath={.items[0].metadata.name}"])?;
    let pod = pod.trim().to_string();
    ensure!(!pod.is_empty(), "no postgres pod found in {NAMESPACE}");
    let script = format!(
        "set -e; pg_dump -U kubeclaw -d kubeclaw > /tmp/ssb-dump; echo SIZE=$(wc -c < /tmp/ssb-dump); \
         echo COUNT=$(grep -c -F -- '{needle}' /tmp/ssb-dump || true); rm -f /tmp/ssb-dump"
    );
    let out = kubectl(&["exec", "-n", NAMESPACE, &pod, "--", "sh", "-c", &script])?;
    let field = |name: &str| -> Result<u64> {
        out.lines()
            .find_map(|l| l.strip_prefix(name))
            .and_then(|v| v.trim().parse().ok())
            .with_context(|| format!("pg_dump probe produced no {name} line: {out:?}"))
    };
    let (size, count) = (field("SIZE=")?, field("COUNT=")?);
    ensure!(size > 10_000, "the pg_dump is only {size} bytes; the absence check would be vacuous");
    ensure!(count == 0, "the value occurs {count} time(s) in a pg_dump of the e2e database");
    Ok(())
}

/// Fails if `needle` occurs in the current log of any named Deployment. Non-vacuous: each log must be non-empty.
pub fn assert_absent_from_logs(needle: &str, deployments: &[&str]) -> Result<()> {
    for d in deployments {
        let logs = deployment_logs(d)?;
        ensure!(!logs.trim().is_empty(), "deployment/{d} has an empty log; the absence check would be vacuous");
        ensure!(!logs.contains(needle), "deployment/{d} logged the value");
    }
    Ok(())
}

/// The approval code in an approval prompt (`To allow it, reply: /approve <code>`), or empty when `text` has none.
pub fn approval_prompt_code(text: &str) -> String {
    text.split_once("To allow it, reply: /approve ")
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .unwrap_or_default()
        .to_string()
}

/// A long-lived SSE response read on a background thread: every event arrives as `(event name, data)`, where the name is
/// empty for an event without an `event:` line and the data is the JSON of its `data:` line (a non-JSON data line is kept
/// as a string). Comments (`: keepalive`) are skipped. The thread ends when the server closes the stream; a stream the
/// test abandons is closed with its port-forward.
pub struct SseCollector {
    events: std::sync::Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>,
    status: std::sync::Arc<std::sync::Mutex<Option<u16>>>,
    closed: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl SseCollector {
    /// Sends `request` on a background thread and collects its SSE body. Give the request a timeout longer than the test.
    pub fn start(request: reqwest::blocking::RequestBuilder) -> SseCollector {
        use std::io::BufRead;
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let status = std::sync::Arc::new(std::sync::Mutex::new(None));
        let closed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (ev, st, cl) = (events.clone(), status.clone(), closed.clone());
        std::thread::spawn(move || {
            if let Ok(resp) = request.send() {
                *st.lock().unwrap() = Some(resp.status().as_u16());
                let (mut name, mut data) = (String::new(), String::new());
                for line in std::io::BufReader::new(resp).lines() {
                    let Ok(line) = line else { break };
                    if let Some(v) = line.strip_prefix("event:") {
                        name = v.trim().to_string();
                    } else if let Some(v) = line.strip_prefix("data:") {
                        let v = v.strip_prefix(' ').unwrap_or(v);
                        if !data.is_empty() {
                            data.push('\n');
                        }
                        data.push_str(v);
                    } else if line.is_empty() && !data.is_empty() {
                        let value = serde_json::from_str(&data).unwrap_or(serde_json::Value::String(data.clone()));
                        ev.lock().unwrap().push((std::mem::take(&mut name), value));
                        data.clear();
                    }
                }
            }
            cl.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        SseCollector { events, status, closed }
    }

    /// Every event read so far, oldest first.
    pub fn events(&self) -> Vec<(String, serde_json::Value)> {
        self.events.lock().unwrap().clone()
    }

    /// The HTTP status once the response headers have arrived.
    pub fn status(&self) -> Option<u16> {
        *self.status.lock().unwrap()
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Waits for the first event named `name` at index `skip` or later; returns its data and the index after it.
    pub fn wait_event(&self, name: &str, skip: usize, budget: Duration) -> Result<(serde_json::Value, usize)> {
        wait_until(
            &format!("an SSE event {name:?}"),
            budget,
            Duration::from_millis(200),
            || {
                Ok(self
                    .events()
                    .into_iter()
                    .enumerate()
                    .skip(skip)
                    .find(|(_, (n, _))| n == name)
                    .map(|(i, (_, d))| (d, i + 1)))
            },
            || format!("{:?} (closed: {}, status: {:?})", self.events(), self.is_closed(), self.status()),
        )
    }
}

/// Fails unless every field of a manifest that Kubernetes types as an integer, boolean or string has that JSON type in `v`.
///
/// Manifests the tests read with `serde_yaml` (YAML 1.2 rules) and re-serialise as JSON for `kubectl apply` are not read the way
/// kubectl reads them (YAML 1.1): `defaultMode: 0444` is an octal integer to kubectl but a string (or a decimal 444) to serde_yaml,
/// and the apiserver then rejects the object. This catches that without a cluster.
pub fn check_k8s_field_types(v: &serde_json::Value) -> Result<()> {
    use serde_json::Value;
    const INTS: [&str; 6] = [
        "defaultMode",
        "runAsUser",
        "runAsGroup",
        "fsGroup",
        "backoffLimit",
        "activeDeadlineSeconds",
    ];
    const BOOLS: [&str; 5] = [
        "runAsNonRoot",
        "allowPrivilegeEscalation",
        "readOnlyRootFilesystem",
        "automountServiceAccountToken",
        "readOnly",
    ];
    fn walk(path: &str, v: &Value) -> Result<()> {
        match v {
            Value::Object(m) => {
                for (k, child) in m {
                    let here = format!("{path}.{k}");
                    if INTS.contains(&k.as_str()) {
                        ensure!(
                            child.is_i64() || child.is_u64(),
                            "{here} must be an integer, got {child}"
                        );
                    }
                    if BOOLS.contains(&k.as_str()) {
                        ensure!(child.is_boolean(), "{here} must be a boolean, got {child}");
                    }
                    if k == "labels" || k == "annotations" {
                        for (lk, lv) in child.as_object().into_iter().flatten() {
                            ensure!(lv.is_string(), "{here}.{lk} must be a string, got {lv}");
                        }
                    }
                    if k == "env" {
                        for e in child.as_array().into_iter().flatten() {
                            if let Some(val) = e.get("value") {
                                ensure!(
                                    val.is_string(),
                                    "{here}: env {} value must be a string, got {val}",
                                    e["name"]
                                );
                            }
                        }
                    }
                    walk(&here, child)?;
                }
            }
            Value::Array(a) => {
                for (i, child) in a.iter().enumerate() {
                    walk(&format!("{path}[{i}]"), child)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
    walk("$", v)
}
