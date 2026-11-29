//! The real `JobRunner`: mints a capability token, submits a Kubernetes
//! `Job`, attaches to feed the tool its stdin JSON (the same contract
//! `conformance/tool/src/lib.rs` exercises over a Docker pipe — this is
//! that same contract over a real cluster), waits for the pod to finish,
//! reads its output back via `pods/log`, and reaps the Job. No warm pod
//! pool: architecture spec §7.1 accepts the 2-10s+ Job-start latency this
//! implies and explicitly defers a pool "until a real workload demands it
//! measured, not guessed".

use super::{
    credential_ids_skipping, tail, BackgroundStart, BgObservation, DeleteOutcome, JobResult,
    JobRunner, ServiceGrant, StartOutcome, ToolInvocation, ToolManifestRow, WorkspaceAttachment,
    KILLED_EVICTED_PREFIX, OOM_KILLED_REASON, TOOL_OUTPUT_NOT_UTF8, WORKSPACE_NOT_PREPARED,
    TOOL_DELEGATION_MOUNT_PATH, TOOL_IDENTITY_MOUNT_PATH, TOOL_TOKEN_MOUNT_PATH,
};
use anyhow::Context;
use async_trait::async_trait;
use k8s_openapi::api::batch::v1::Job as K8sJob;
use k8s_openapi::api::core::v1::{Event, PersistentVolumeClaim, Pod, Secret};
use k8s_openapi::api::networking::v1::NetworkPolicy;
use kube::api::{
    Api, AttachParams, DeleteParams, ListParams, LogParams, Patch, PatchParams, PostParams,
};
use kube::core::params::PropagationPolicy;
use kubeclaw_broker::{Catalog, CredentialId, KeyRing};
use kubeclaw_proto::GATEWAY_CATALOG_ID;
use kubeclaw_store::task::TaskId;
use kubeclaw_store::PrincipalId;
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::time::{sleep, timeout};

/// Bounded wait for `activeDeadlineSeconds` plus this much slack, so the
/// coordinator's own timeout always fires strictly after Kubernetes' own
/// deadline enforcement would have — two independent backstops (ours and
/// the cluster's `activeDeadlineSeconds` set in `build_job_spec`) rather
/// than relying on either alone.
pub(crate) const TIMEOUT_SLACK: Duration = Duration::from_secs(15);
const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Env names the scratch volume owns; a catalog entry with either name is dropped from the Job's env.
const SCRATCH_ENVS: [&str; 2] = ["HOME", "TMPDIR"];

/// H13/H14/T11: the env the proxy injection owns; a same-named catalog `base_url_envs` entry is dropped from a Job
/// that gets the injection (and only from such a Job).
pub(crate) const PROXY_TOKEN_ENV: &str = "KUBECLAW_PROXY_TOKEN";
/// T11: the broker's `host:port`, for clients that cannot read `HTTPS_PROXY` (socat, ncat, ssh `ProxyCommand`).
/// Carries no secret.
pub(crate) const PROXY_HOSTPORT_ENV: &str = "KUBECLAW_PROXY_HOSTPORT";
const PROXY_ENVS: [&str; 4] = [PROXY_TOKEN_ENV, "HTTPS_PROXY", "https_proxy", PROXY_HOSTPORT_ENV];

/// P6: the pod- and container-level changes of a bound profile. The init container, the user, seccomp, the read-only
/// root, the volumes and the env are never touched; `allowPrivilegeEscalation` becomes true only with `NET_RAW`.
fn apply_egress_profile(pod_spec: &mut serde_json::Value, p: &crate::egress::Profile) {
    if p.dns == crate::egress::DnsMode::Cluster {
        if let Some(o) = pod_spec.as_object_mut() {
            o.remove("dnsConfig");
        }
        pod_spec["dnsPolicy"] = serde_json::json!("ClusterFirst");
    }
    if p.ping {
        pod_spec["securityContext"]["sysctls"] =
            serde_json::json!([{ "name": "net.ipv4.ping_group_range", "value": "0 2147483647" }]);
    }
    if p.net_raw() {
        let sc = &mut pod_spec["containers"][0]["securityContext"];
        sc["capabilities"] = serde_json::json!({ "drop": ["ALL"], "add": ["NET_RAW"] });
        sc["allowPrivilegeEscalation"] = serde_json::json!(true);
    }
}

/// H12/T11: the `host:port` to inject, or `None`. The Job must name a `Public` or `Tcp` catalog entry among its
/// token's `creds` AND the operator must have set `KUBECLAW_BROKER_PROXY_URL`.
fn proxy_for<'a>(
    runner_proxy: &'a Option<String>,
    creds: &[CredentialId],
    catalog: &Catalog,
) -> Option<&'a str> {
    runner_proxy
        .as_deref()
        .filter(|_| crate::jobs::has_connect_cred(creds, catalog))
}

/// S6: a sandbox row with `network: none` gets no broker token, no token Secret and no workload label.
fn sandbox_no_network(tool: &ToolManifestRow) -> bool {
    tool.sandbox
        .as_ref()
        .is_some_and(|s| s.network == crate::jobs::SandboxNetwork::None)
}

/// S6/S18: the name an egress profile binding is resolved under, or `None` when no profile may apply. A registry tool resolves
/// by its own name; a sandbox row only for `network: profile`, by `sandbox:<name>` (never by the row name `sandbox-<name>`).
fn egress_key(tool: &ToolManifestRow) -> Option<&str> {
    match &tool.sandbox {
        None => Some(&tool.name),
        Some(s) if s.network == crate::jobs::SandboxNetwork::Profile => Some(&s.egress_name),
        Some(_) => None,
    }
}

/// P9 + S6: the egress gate of a row, shared by the real and the fake runner.
pub(crate) fn egress_gate_of(profiles: &crate::egress::EgressProfiles, tool: &ToolManifestRow) -> crate::egress::EgressGate {
    match egress_key(tool) {
        Some(k) => profiles.gate(k, &tool.image),
        None => crate::egress::EgressGate::Unbound,
    }
}

/// S8: the sandbox working directory volume and its mount path (also `HOME`).
const SANDBOX_WORK_VOLUME_NAME: &str = "work";
const SANDBOX_WORK_PATH: &str = "/work";

/// The size of a tool Job's `/tmp` when the manifest does not ask (docs/specs/2026-10-25-v2-tool-scratch.md S3).
pub(crate) const DEFAULT_SCRATCH_MIB: u32 = 256;

/// The ids a tool Job runs as when its manifest declares no `run_as` (docs/specs/2026-10-27-v2-tool-pod-small.md M5).
pub(crate) const DEFAULT_RUN_AS_ID: u32 = 65532;

/// M7/M8: `None` when the manifest asks for no `/dev/shm`; else `Some(min(shm_mib, ceiling))`. Zero and negative
/// cannot be stored (the column CHECK); they read as "absent" rather than producing a `0Mi` volume.
pub(crate) fn effective_shm_mib(requested: Option<i32>, ceiling: u32) -> Option<u32> {
    let want = requested.and_then(|n| u32::try_from(n).ok()).filter(|n| *n >= 1)?;
    Some(want.min(ceiling))
}

/// S5: `min(scratch_mib.unwrap_or(256), ceiling)`. A ceiling below 256 clamps the default too. Zero and negative cannot be
/// stored (the column CHECK); they read as "absent" rather than producing a `0Mi` limit.
pub(crate) fn effective_scratch_mib(requested: Option<i32>, ceiling: u32) -> u32 {
    let want = requested
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| *n >= 1)
        .unwrap_or(DEFAULT_SCRATCH_MIB);
    want.min(ceiling)
}

/// The log read cap (spec §11): 8 MiB deliberately stays under kubelet's default `containerLogMaxSize` (10 Mi).
pub(crate) const BACKGROUND_LOG_LIMIT_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const BACKGROUND_JOB_TTL_SECONDS: i64 = 3600;
/// Set (merge PATCH) on the Job once its invocation was written to stdin. "fed" is exactly the string `true`.
pub(crate) const FED_ANNOTATION: &str = "kubeclaw.io/fed";

pub(crate) fn bg_job_name(task: TaskId) -> String {
    format!("kubeclaw-bg-{}", task.0)
}

pub(crate) fn bg_secret_name(task: TaskId) -> String {
    format!("kubeclaw-bg-token-{}", task.0)
}

/// `deadline + 60 s`, NO clamp (D10): the pod's `activeDeadlineSeconds` is the kill switch if the coordinator is down.
pub(crate) fn background_token_ttl(deadline_seconds: u64) -> Duration {
    Duration::from_secs(deadline_seconds) + crate::config::BACKGROUND_TOKEN_SLACK
}

/// The two lifecycle inputs `build_job_spec_with` needs for a background Job.
pub struct BackgroundSpec {
    pub task_id: String,
    pub deadline_seconds: u64,
}

/// A11: bounds the attach+feed step for the workspace init container
/// specifically, independent of the per-attempt outer timeout -- a
/// hang here (as opposed to Kubernetes simply never scheduling the
/// pod, still bounded only by the outer timeout, unchanged) gets its
/// own clearly-attributable failure rather than silently consuming the
/// whole attempt's budget.
const WORKSPACE_FEED_TIMEOUT: Duration = Duration::from_secs(30);

/// Whether this Pod's tool container has genuinely started running (or ran
/// and finished), as opposed to never having started at all.
///
/// Split out of `wait_for_pod` purely so it can be unit-tested against the
/// exact Pod JSON a live cluster produces -- the distinguishing case is a
/// sub-second transient that is impractical to reproduce in a test any
/// other way. See `wait_for_pod` for why the distinction matters.
fn container_has_really_run(pod: &k8s_openapi::api::core::v1::Pod) -> bool {
    pod.status
        .as_ref()
        .and_then(|s| s.container_statuses.as_ref())
        .and_then(|cs| cs.first())
        .and_then(|cs| cs.state.as_ref())
        .is_some_and(|s| {
            s.running.is_some()
                || s.terminated
                    .as_ref()
                    .is_some_and(|t| t.started_at.is_some())
        })
}

/// The terminated tool container's exit code and Kubernetes' own
/// `reason` for that termination (e.g. `"OOMKilled"`, `"Completed"`,
/// `"Error"`), read off a Pod's status. Split out of `wait_for_exit_code`
/// for the same testability reason as `container_has_really_run`: the
/// exact terminated-state shape a live cluster produces after a container
/// exceeds its memory limit (architecture spec §7.2's "Job timeout / OOM")
/// is otherwise impractical to reproduce in a test.
fn terminated_exit(pod: &k8s_openapi::api::core::v1::Pod) -> Option<(i32, Option<String>)> {
    pod.status
        .as_ref()
        .and_then(|s| s.container_statuses.as_ref())
        .and_then(|cs| cs.first())
        .and_then(|cs| cs.state.as_ref())
        .and_then(|s| s.terminated.as_ref())
        .map(|t| (t.exit_code, t.reason.clone()))
}

/// `Some(kubelet message)` when the kubelet evicted the pod (docs/specs/2026-10-25-v2-tool-scratch.md 4.5): `status.phase`
/// is `Failed` and `status.reason` is `Evicted`. An overrun `emptyDir` `sizeLimit` is reported this way, NOT as an ENOSPC
/// write error, and the evicted container may still show a clean exit (a tool that traps SIGTERM exits 0), so the exit code
/// and stdout can never be trusted once this is `Some`.
pub(crate) fn pod_evicted(pod: &Pod) -> Option<String> {
    let s = pod.status.as_ref()?;
    (s.phase.as_deref() == Some("Failed") && s.reason.as_deref() == Some("Evicted"))
        .then(|| s.message.clone().unwrap_or_default())
}

/// `Some(kubelet message)` when `events` holds a kubelet `Evicted` Event for the pod named `pod_name`. A tool that traps
/// SIGTERM and exits 0 leaves an evicted pod `Succeeded` with no reason (verified on v1.35), so this Event is the only
/// reliable record of the eviction.
pub(crate) fn eviction_event_message(events: &[Event], pod_name: &str) -> Option<String> {
    events
        .iter()
        .find(|e| {
            e.reason.as_deref() == Some("Evicted")
                && e.involved_object.kind.as_deref() == Some("Pod")
                && e.involved_object.name.as_deref() == Some(pod_name)
        })
        .map(|e| e.message.as_deref().unwrap_or_default().trim_end().to_string())
}

/// An `Exited` pod that the kubelet's Event says was evicted is an eviction (keeps the observed exit code).
fn with_eviction_event(exit: PodExit, event: Option<String>) -> PodExit {
    match (exit, event) {
        (PodExit::Exited { exit_code, .. }, Some(message)) => PodExit::Evicted { exit_code, message },
        (exit, _) => exit,
    }
}

/// A `Finished` observation whose pod the kubelet's Event says was evicted is a lost pod.
fn finished_but_evicted(obs: BgObservation, event: Option<&str>) -> BgObservation {
    match (obs, event) {
        (BgObservation::Finished { .. }, Some(_)) => BgObservation::PodLost,
        (obs, _) => obs,
    }
}

/// How long the foreground wait keeps re-reading a pod whose container has terminated but whose phase is not final yet:
/// the kubelet can write the container's terminated state before the pod's `Evicted` reason.
const EVICTION_SETTLE: Duration = Duration::from_secs(3);
/// The exit code reported for an eviction that left no terminated container state (SIGKILL).
const EVICTED_DEFAULT_EXIT: i32 = 137;

#[derive(Debug, PartialEq)]
enum PodExit {
    Exited {
        exit_code: i32,
        reason: Option<String>,
    },
    Evicted {
        exit_code: i32,
        message: String,
    },
}

fn pod_phase_is_final(pod: &Pod) -> bool {
    matches!(
        pod.status.as_ref().and_then(|s| s.phase.as_deref()),
        Some("Succeeded") | Some("Failed")
    )
}

/// Polls `get` until the tool container has terminated or the pod was evicted. On every read `pod_evicted` is checked BEFORE
/// `terminated_exit`. When the container has terminated but the phase is not yet `Succeeded`/`Failed`, the pod is re-read
/// every `interval` for up to `settle`, looking for a late `Evicted`; a pod still not final after that is a normal exit.
async fn wait_for_pod_exit<F, Fut>(
    mut get: F,
    interval: Duration,
    settle: Duration,
) -> anyhow::Result<PodExit>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Pod, kube::Error>>,
{
    loop {
        let pod = get().await?;
        if let Some(message) = pod_evicted(&pod) {
            let exit_code = terminated_exit(&pod).map_or(EVICTED_DEFAULT_EXIT, |(c, _)| c);
            return Ok(PodExit::Evicted { exit_code, message });
        }
        if let Some((exit_code, reason)) = terminated_exit(&pod) {
            let deadline = std::time::Instant::now() + settle;
            let mut last = pod;
            while !pod_phase_is_final(&last) && std::time::Instant::now() < deadline {
                sleep(interval).await;
                last = get().await?;
                if let Some(message) = pod_evicted(&last) {
                    return Ok(PodExit::Evicted { exit_code, message });
                }
            }
            return Ok(PodExit::Exited { exit_code, reason });
        }
        sleep(interval).await;
    }
}

/// A `PodExit` as the `JobResult` the turn loop sees: an eviction is ALWAYS an error (whatever the exit code and stdout), with
/// the kubelet's message and the stderr tail; an ordinary exit is `interpret_completion` unchanged.
fn interpret_pod_exit(exit: PodExit, output: &str) -> JobResult {
    match exit {
        PodExit::Exited { exit_code, reason } => {
            interpret_completion(exit_code, reason.as_deref(), output, output)
        }
        PodExit::Evicted { exit_code, message } => JobResult::Error {
            exit_code,
            stderr_tail: format!("{KILLED_EVICTED_PREFIX} ({message})\n{}", tail(output, 50)),
        },
    }
}

/// Looks up `name` in `status.initContainerStatuses` -- the init
/// equivalent of `container_statuses[0]` above, but by NAME rather than
/// position, since a pod may one day carry more than one init
/// container (today it carries at most this one).
fn init_container_status<'a>(
    pod: &'a k8s_openapi::api::core::v1::Pod,
    name: &str,
) -> Option<&'a k8s_openapi::api::core::v1::ContainerStatus> {
    pod.status
        .as_ref()?
        .init_container_statuses
        .as_ref()?
        .iter()
        .find(|cs| cs.name == name)
}

/// Kubelet waiting reasons that mean the executor install container will not start (a malformed image name, or one whose
/// `/usr/local/bin/kubeclaw-exec` cannot be run); they fail fast like a terminated init container. A pull failure
/// (`ErrImagePull`, `ImagePullBackOff`) is NOT here: the kubelet retries pulls, so the call times out as for any other image.
const INSTALL_WAITING_FAILURES: &[&str] = &[
    "InvalidImageName",
    "CreateContainerError",
    "CreateContainerConfigError",
    "RunContainerError",
];

/// E1: why the `kubeclaw-exec-install` init container failed, or `None` (absent, still going, or succeeded). Only an exec tool's pod
/// has this container.
fn install_failure(pod: &k8s_openapi::api::core::v1::Pod) -> Option<String> {
    let state = init_container_status(pod, super::EXEC_INSTALL_CONTAINER_NAME)?
        .state
        .as_ref()?;
    if let Some(t) = &state.terminated {
        // `started_at` discriminates a container that ran from one killed before it started (a synthetic `ContainerStatusUnknown`/137 at
        // the Job deadline): that one is a timeout for `run()`, not an install failure (see `classify_pod_wait`).
        if t.exit_code != 0 && t.started_at.is_some() {
            return Some(match &t.reason {
                Some(r) => format!("{r}, exit code {}", t.exit_code),
                None => format!("exit code {}", t.exit_code),
            });
        }
    }
    let reason = state.waiting.as_ref()?.reason.as_deref()?;
    INSTALL_WAITING_FAILURES.contains(&reason).then(|| reason.to_string())
}

/// E1: the model-visible result of an install failure (`tool exited 1: ...`).
fn install_failed(job_name: &str, tool: &ToolManifestRow, inv: &ToolInvocation, reason: &str) -> JobResult {
    tracing::error!(
        job = %job_name,
        tool = %tool.name,
        turn_id = %inv.turn_id,
        reason = %reason,
        "the command-template executor could not be installed"
    );
    JobResult::Error {
        exit_code: 1,
        stderr_tail: format!("{} ({reason})", super::EXEC_NOT_INSTALLED_PREFIX),
    }
}

/// The document the tool container reads on stdin: the executor spec for a command-template tool, the invocation otherwise.
fn stdin_document(tool: &ToolManifestRow, inv: &ToolInvocation) -> anyhow::Result<Vec<u8>> {
    match (&tool.exec, &inv.exec_spec) {
        (Some(_), Some(spec)) => Ok(serde_json::to_vec(spec)?),
        (Some(_), None) => anyhow::bail!("a command-template tool was dispatched without its executor spec"),
        (None, _) if tool.sandbox.is_some() => anyhow::bail!("a sandbox row without its executor marker cannot be fed"),
        (None, _) => Ok(serde_json::to_vec(inv)?),
    }
}

/// True once `name` has reached `Running` -- the point at which
/// `attach_and_feed_stdin` can succeed (a blocking stdin read in the
/// container's own process simply blocks until a client attaches,
/// per the coherence review's verified kube-rs/kubelet semantics).
fn init_container_running(pod: &k8s_openapi::api::core::v1::Pod, name: &str) -> bool {
    init_container_status(pod, name)
        .and_then(|cs| cs.state.as_ref())
        .is_some_and(|s| s.running.is_some())
}

/// `Some((exit_code, reason))` once `name` has a `terminated` state --
/// UNLIKE `container_has_really_run`'s `started_at` discriminator, this
/// does NOT distinguish a synthetic "killed before it ever ran" state
/// from a genuine run-then-exit: for the init-container wait (A11,
/// r2 concern 1), BOTH mean "this is never going to reach Running," so
/// both must fail fast rather than loop out the full outer timeout.
fn init_container_terminated(
    pod: &k8s_openapi::api::core::v1::Pod,
    name: &str,
) -> Option<(i32, Option<String>)> {
    init_container_status(pod, name)?
        .state
        .as_ref()?
        .terminated
        .as_ref()
        .map(|t| (t.exit_code, t.reason.clone()))
}

/// The result of waiting for the workspace init container: either it
/// reached `Running` (ready to attach-and-feed), or it reached
/// `Terminated` before ever running -- a fast-fail case this wait exists
/// specifically to distinguish from "still starting."
enum InitWait {
    Running(String),
    /// E1: the executor install init container failed (it runs before the workspace init container).
    InstallFailed(String),
    Terminated {
        pod_name: String,
        exit_code: i32,
        reason: Option<String>,
    },
}

/// The result of waiting for the Job's pod, post-feed (final-review
/// finding 1): either the main "tool" container reached `Running`
/// (ready to attach-and-feed, the ordinary case), or the workspace init
/// container was observed `Terminated` with a NON-ZERO exit AFTER it had
/// already been successfully fed -- e.g. an OS/fs-level fault inside
/// `unpack-workspace` after accepting the stream. Distinct from the two
/// cases `feed_workspace`/`wait_for_init_container` already fast-fail
/// (Terminated-before-Running, or the feed itself timing out/erroring):
/// this one happens strictly after `feed_workspace` already returned
/// success, at which point the main container's own `container_statuses`
/// (what the pre-existing wait loop matches on) has nothing to match --
/// without this, the pod would silently poll until the full outer
/// per-attempt timeout elapsed and surface as an unattributable
/// `JobResult::Timeout` instead of the real init-container exit/log.
enum PodWait {
    Running(String),
    /// E1: the executor install init container failed.
    InstallFailed(String),
    InitFailedAfterFeed {
        pod_name: String,
        exit_code: i32,
        reason: Option<String>,
    },
}

/// Pure classification for `wait_for_pod`'s polling loop, split out for
/// testability exactly like `container_has_really_run`/`terminated_exit`
/// above: `Ok(None)` means "keep polling" (the common case); `Ok(Some(_))`
/// is a terminal `PodWait` the loop should return immediately;
/// `Err` only if a terminal state was reached but the pod inexplicably
/// has no name (mirrors the pre-existing `.context("pod had no name")`
/// behavior for the Running case, now shared with the new
/// `InitFailedAfterFeed` case).
///
/// A Terminated init container with exit code `0` (success) is NOT a
/// terminal state here -- it's the expected, ordinary outcome of a
/// successful feed while the main container is still waiting on init
/// containers to finish, so this function falls through to "keep
/// polling" for it, exactly as it did before this init-container check
/// existed at all.
fn classify_pod_wait(
    pod: &k8s_openapi::api::core::v1::Pod,
    init_container_name: &str,
) -> anyhow::Result<Option<PodWait>> {
    let phase = pod
        .status
        .as_ref()
        .and_then(|s| s.phase.clone())
        .unwrap_or_default();
    // Task 10 fix, found by actually running this against a live
    // cluster: a Pod stuck `Pending` on a stuck image pull doesn't
    // always stay `Pending` until this runner's own outer timeout --
    // Kubernetes' own `activeDeadlineSeconds` (set in `build_job_spec`,
    // deliberately shorter than this runner's outer timeout; see
    // `TIMEOUT_SLACK`'s doc comment) kills the Job first, flipping the
    // Pod straight to `Failed` with no container ever having run. This
    // runner would then attach to a Pod with nothing to attach to, and
    // the apiserver answers the WebSocket upgrade with a bare `500
    // Internal Server Error` -- surfacing as an ordinary attach failure
    // instead of the `Timeout` this scenario actually is.
    //
    // The subtlety, observed directly on a live cluster: a container
    // killed before it ever started still gets a SYNTHETIC `terminated`
    // state, so testing `terminated.is_some()` does not exclude it. The
    // real transition is
    //
    //     phase=Failed started=false state={"terminated":{
    //       "exitCode":137,"finishedAt":null,"startedAt":null,
    //       "reason":"ContainerStatusUnknown",
    //       "message":"The container could not be located when
    //                  the pod was terminated"}}
    //
    // visible for well under a second before the Pod is deleted
    // outright, which is why a slow poll never sees it and this failed
    // intermittently. `started_at` is the honest discriminator and the
    // one used here: a container that genuinely ran always carries one,
    // and a container killed before it started never does. Preferred
    // over matching `reason == "ContainerStatusUnknown"`, which is a
    // Kubernetes implementation detail rather than a contract.
    //
    // Keeping a killed-before-it-ever-ran Pod indistinguishable from one
    // still stuck `Pending` means both fall through to `run()`'s own
    // outer `tokio::time::timeout`, exactly as `run_and_collect`'s doc
    // comment already promises.
    if phase == "Running" || container_has_really_run(pod) {
        let name = pod.metadata.name.clone().context("pod had no name")?;
        return Ok(Some(PodWait::Running(name)));
    }
    if let Some(reason) = install_failure(pod) {
        return Ok(Some(PodWait::InstallFailed(reason)));
    }
    if let Some((exit_code, reason)) = init_container_terminated(pod, init_container_name) {
        if exit_code != 0 {
            let name = pod.metadata.name.clone().context("pod had no name")?;
            return Ok(Some(PodWait::InitFailedAfterFeed {
                pod_name: name,
                exit_code,
                reason,
            }));
        }
    }
    Ok(None)
}

/// For each credential the tool declares, look up its catalog entry and
/// fold in that entry's `base_url_envs` — the env vars a tool's own SDK
/// reads to find the broker instead of the real upstream (architecture spec
/// §5.1, `crates/broker/src/catalog.rs`). A tool naming a credential with no
/// matching catalog entry is a registry/catalog mismatch — an operator
/// error, not something to silently drop and let the tool discover at
/// runtime via a missing env var it can't explain.
/// `resolve_base_url_envs` for a dispatch where `skip` names the manifest credentials that resolved to services: those have no
/// catalog entry by design and get their env from the `ServiceGrant` instead. Every other id is resolved (and a dangling one still
/// fails) exactly as before.
fn resolve_base_url_envs_skipping(
    catalog: &Catalog,
    tool: &ToolManifestRow,
    skip: &[String],
) -> anyhow::Result<BTreeMap<String, String>> {
    let mut envs = BTreeMap::new();
    for credential in tool.credentials.iter().filter(|c| !skip.contains(c)) {
        let entry = catalog
            .entries
            .iter()
            .find(|e| &e.id == credential)
            .with_context(|| {
                format!(
                    "tool '{}' declares credential '{credential}', which has no catalog entry",
                    tool.name
                )
            })?;
        for (env_name, base_url) in &entry.base_url_envs {
            envs.insert(env_name.clone(), base_url.clone());
        }
    }
    Ok(envs)
}

/// The `pri` a tool token carries: the principal when descriptors are signed in (the broker derives per-user locators from it),
/// empty otherwise so a plain tool token is byte-identical to today's.
fn token_pri(principal: &PrincipalId, services: &ServiceGrant) -> String {
    if services.descriptors.is_empty() {
        String::new()
    } else {
        principal.0.to_string()
    }
}

/// Spec §4.6: the `kubeclaw-gateway` entry's `base_url_envs` (e.g.
/// `ANTHROPIC_BASE_URL`), folded in for a tool that declares `uses.llm`.
fn gateway_base_url_envs(catalog: &Catalog) -> anyhow::Result<BTreeMap<String, String>> {
    let entry = catalog
        .entries
        .iter()
        .find(|e| e.id == GATEWAY_CATALOG_ID)
        .context("tool declares uses.llm but the catalog has no 'kubeclaw-gateway' entry")?;
    Ok(entry.base_url_envs.clone())
}

/// Folds the gateway's env vars into `envs`. Registration checks for an
/// overlap against a startup catalog snapshot, but catalogs can change, so
/// a key set by BOTH a declared credential and the gateway is refused here
/// rather than silently resolved in favour of either.
fn fold_gateway_base_url_envs(
    catalog: &Catalog,
    envs: &mut BTreeMap<String, String>,
) -> anyhow::Result<()> {
    for (k, v) in gateway_base_url_envs(catalog)? {
        if envs.contains_key(&k) {
            anyhow::bail!(
                "env var '{k}' is set by both a declared credential and the 'kubeclaw-gateway' catalog entry"
            );
        }
        envs.insert(k, v);
    }
    Ok(())
}

const LLM_DELEGATION_ENV: &str = "ANTHROPIC_API_KEY";
/// The ONE env entry that carries the delegation token for the OpenAI-shaped operations
/// (embeddings and chat); set once whenever either is declared.
const OPERATION_DELEGATION_ENV: &str = "KUBECLAW_DELEGATION_TOKEN";
const EMBEDDINGS_BASE_URL_ENV: &str = "KUBECLAW_EMBEDDINGS_BASE_URL";
const CHAT_BASE_URL_ENV: &str = "KUBECLAW_CHAT_BASE_URL";
/// The gateway root for a tool that declares uses.attachments or background.reporting (GET /v1/attachments/:handle,
/// POST /v1/tasks/self/*).
const GATEWAY_URL_ENV: &str = "KUBECLAW_GATEWAY_URL";
/// The gateway entry's `base_url_envs` key whose value is the gateway base URL (spec R2).
const GATEWAY_BASE_URL_KEY: &str = "ANTHROPIC_BASE_URL";

/// The delegation token reaches the container by reference, never as a literal.
fn delegation_env(name: &str, secret: &str) -> serde_json::Value {
    serde_json::json!({
        "name": name,
        "valueFrom": { "secretKeyRef": { "name": secret, "key": "delegation" } }
    })
}

/// The gateway base URL for a tool declaring `declared` (the full label: `uses.embeddings`, `background.reporting`, ...), WITHOUT
/// folding the entry's other env keys (an embeddings- or chat-only tool must not receive
/// `ANTHROPIC_BASE_URL`).
fn gateway_operation_base_url(catalog: &Catalog, declared: &str) -> anyhow::Result<String> {
    catalog
        .entries
        .iter()
        .find(|e| e.id == GATEWAY_CATALOG_ID)
        .with_context(|| {
            format!("tool declares {declared} but the catalog has no 'kubeclaw-gateway' entry")
        })?
        .base_url_envs
        .get(GATEWAY_BASE_URL_KEY)
        .cloned()
        .with_context(|| {
            format!("the 'kubeclaw-gateway' catalog entry has no {GATEWAY_BASE_URL_KEY} base_url_envs key")
        })
}

/// V7: the name of the per-call Job a call with `job_id` (`ToolInvocation::job_id`) creates; what `volume_release_barrier` takes.
pub fn tool_job_name(tool_name: &str, turn_id: &str, job_id: uuid::Uuid) -> String {
    job_name(tool_name, turn_id, &job_id.to_string())
}

/// Sanitizes a tool name, a turn id fragment, and the per-attempt `job_id`
/// into a valid Kubernetes object name (`[a-z0-9-]`, max 63 chars, DNS-1123
/// label rules) — `tool.name` is already constrained to `^[a-z0-9_]+$` by
/// `manifest-tool.schema.json`, so the only translation needed there is
/// underscore-to-hyphen.
///
/// `job_id` must be folded in: opted-in (`parallel_safe`) calls of one
/// model reply run concurrently, so
/// two calls to the same tool within one turn are routine, not an edge
/// case. A name derived from `tool_name` + `turn_id` alone is identical for
/// both, and the second `jobs.create()` fails `AlreadyExists` — silently
/// breaking one of the two calls.
///
/// Uniqueness has to survive the 63-char truncation *by construction*, not
/// by luck of tool-name length. `manifest-tool.schema.json`'s pattern
/// (`^[a-z0-9_]+$`) sets no `maxLength`, so a long tool name is accepted by
/// the registry today. A naive "format the whole thing, then truncate the
/// tail" scheme cuts whatever's most recently appended first — here,
/// `job_part`, the one thing that actually distinguishes two parallel
/// calls to the same tool in the same turn — so a tool name of roughly
/// `63 - len("kubeclaw-tool-") = 49` characters or more silently drops
/// both `turn_part` and `job_part`, and the collision this function exists
/// to prevent comes right back. Reserving `turn_part` and `job_part`'s
/// budget first and truncating only `tool_part` to whatever's left makes
/// that impossible: the suffix that guarantees uniqueness is never the
/// part that gets cut.
fn job_name(tool_name: &str, turn_id: &str, job_id: &str) -> String {
    const PREFIX: &str = "kubeclaw-tool-";
    const MAX_LEN: usize = 63;

    let turn_part: String = turn_id
        .chars()
        .filter(|c| c.is_alphanumeric())
        .take(8)
        .collect();
    let job_part: String = job_id
        .chars()
        .filter(|c| c.is_alphanumeric())
        .take(8)
        .collect();

    // Two literal '-' separators plus the two fixed-budget parts above are
    // reserved unconditionally; only `tool_part` gives up length.
    let reserved = PREFIX.len() + 1 + turn_part.len() + 1 + job_part.len();
    let tool_budget = MAX_LEN.saturating_sub(reserved);
    let tool_part: String = tool_name
        .replace('_', "-")
        .chars()
        .take(tool_budget)
        .collect();

    let name = format!("{PREFIX}{tool_part}-{turn_part}-{job_part}").to_lowercase();
    debug_assert!(
        name.len() <= MAX_LEN,
        "job name must fit the 63-char DNS-1123 limit by construction: {name:?} ({} chars)",
        name.len()
    );
    name
}

/// The init containers' fixed resources (requests == limits, so the pod's QoS class never changes).
const WORKSPACE_INIT_CPU: &str = "200m";
const WORKSPACE_INIT_MEMORY: &str = "128Mi";
/// E1: where the executor binary lives in the install image, the emptyDir and its mount, and the copy's destination.
const EXEC_BIN_IN_INIT_IMAGE: &str = "/usr/local/bin/kubeclaw-exec";
const EXEC_VOLUME_NAME: &str = "kubeclaw-exec";
const EXEC_MOUNT_PATH: &str = "/.kubeclaw";
const EXEC_INSTALL_DEST: &str = "/.kubeclaw/exec";

/// Builds the `Job` this tool invocation will run as. Pure and synchronous —
/// no cluster access — which is what makes every T3 posture requirement
/// (Step 6) assertable without a live Kubernetes API. Constructed via
/// `serde_json::json!` and deserialized into the typed `k8s_openapi::Job`
/// rather than built field-by-field with the typed builders: the typed
/// structs are enormous (every field is `Option`-wrapped, several are
/// themselves multi-field structs), and going through JSON keeps this
/// function reading like the manifest YAML an operator would otherwise
/// write by hand, which is exactly what this function exists to make sure
/// no one has to.
// ponytail: 16 positional args (namespace, job_id, tool, inv, token secret,
// base_url_envs, dns_ip, init image, attachment bytes, delegation flag,
// identity flag, `bg`, `scratch_max_mib`, `shm_max_mib`, then the already-decided proxy `host:port`, then the
// profile) is the
// honest shape of "every distinct per-call input this JSON needs" -- a params struct would just
// move the same fields one level out with no behavior change. The production
// callers are `attempt_with` (foreground) and `start_bg` (background); the
// 11-argument `build_job_spec` wrapper (tests; passes
// `DEFAULT_TOOL_SCRATCH_MAX_MIB`) is unchanged. Revisit if a params struct
// becomes worth it.
#[allow(clippy::too_many_arguments)]
fn build_job_json(
    namespace: &str,
    job_id: &str,
    tool: &ToolManifestRow,
    inv: &ToolInvocation,
    token_secret_name: &str,
    base_url_envs: &BTreeMap<String, String>,
    // Task 10 fix: `dnsPolicy`/`dnsConfig` were entirely absent from this
    // spec, which meant every tool Job used Kubernetes' default
    // `ClusterFirst` policy -- resolving hostnames via kube-system's
    // kube-dns. `e2e/manifests/networkpolicy.yaml`'s egress allow-list
    // (matched by `kubeclaw.io/workload: "true"`, set below) only permits
    // DNS to the `restricted-dns` Pod, never to kube-dns, so every tool's
    // attempt to resolve `TOOL_BASE_URL`'s hostname would silently time
    // out -- a gap invisible to `spec_tests` below (they never run a real
    // pod) and only surfaced by actually driving a tool call through a
    // real cluster (this task). `dns_ip` is the restricted-dns Service's
    // ClusterIP, pinned by the operator's install (e2e/manifests/
    // restricted-dns.yaml pins it to 10.96.0.53 for minikube's default
    // service CIDR) -- exactly the same pinned-IP escape hatch
    // e2e/manifests/coordinator.yaml's own NetworkPolicy already uses for
    // the Kubernetes API server, for the identical reason: a pod that
    // cannot resolve names via kube-dns cannot discover this address any
    // other way.
    dns_ip: &str,
    // A14: threaded like dns_ip -- the coordinator's own image
    // reference for the new init container (A5). Unused when
    // `workspace_attachments_total_bytes` is None, so a tool with no
    // attachments this call never references it.
    workspace_init_image: &str,
    // A7: None when this call has nothing to deliver (no attachments,
    // or needs_workspace: false) -- the Job spec then has no initContainers
    // key and no workspace sizeLimit (every spec now also carries the scratch
    // volume, spec 4.4; this supersedes the old byte-identical-to-today claim).
    // Some(total) is the SUMMED DECODED byte size of every attachment
    // this call will feed (already capped by
    // turn::workspace::build_workspace_attachments before this is
    // ever called).
    workspace_attachments_total_bytes: Option<u64>,
    // Spec §4.6: true when the per-job Secret carries a `delegation` key.
    delegation_mounted: bool,
    // Spec §3.5: true when the per-job Secret carries an `identity` key.
    identity_mounted: bool,
    // G5c: `Some` makes this a background Job (deterministic name, labels, TTL, the effective deadline).
    bg: Option<&BackgroundSpec>,
    // Spec S4/S5: the operator ceiling on this Job's `/tmp` scratch; the manifest's `scratch_mib` (default 256) is clamped to it.
    scratch_max_mib: u32,
    // M7: the operator ceiling on this Job's `/dev/shm`; the manifest's `shm_mib` is clamped to it.
    // No `shm_mib`, no volume.
    shm_max_mib: u32,
    // H12/T11: `Some("host:port")` when the caller decided to inject the proxy env (see `proxy_for`).
    broker_proxy: Option<&str>,
    // P6: the operator's egress profile for this tool, already resolved (None = today's spec, byte for byte).
    egress: Option<&crate::egress::Profile>,
    // W14: where a sandbox's `/work` comes from.
    work: &crate::jobs::WorkSource,
    // W3: a warm pod carries no token (no credentials with warm, no long-lived tokens), whatever the network mode.
    omit_token: bool,
) -> anyhow::Result<serde_json::Value> {
    let name = match bg {
        Some(b) => format!("kubeclaw-bg-{}", b.task_id),
        None => job_name(&tool.name, &inv.turn_id, job_id),
    };
    let active_deadline = bg.map_or(i64::from(tool.timeout_seconds), |b| {
        b.deadline_seconds as i64
    });
    // S6: a `network: none` sandbox has no token at all (no volume, mounts or env), and only `network: profile` may run under a
    // profile. Decided here too, so a caller that passes more than a sandbox may have is ignored, never obeyed.
    let no_token = sandbox_no_network(tool) || omit_token;
    let (delegation_mounted, identity_mounted, broker_proxy) = if no_token {
        (false, false, None)
    } else {
        (delegation_mounted, identity_mounted, broker_proxy)
    };
    // ... and no gateway or service env either, whatever the caller resolved.
    let no_envs = BTreeMap::new();
    let base_url_envs = if no_token { &no_envs } else { base_url_envs };
    let egress = if tool.sandbox.as_ref().is_some_and(|s| s.network != crate::jobs::SandboxNetwork::Profile) { None } else { egress };

    let mut volumes = if no_token { Vec::new() } else { vec![serde_json::json!({
        "name": "token",
        // Kubernetes Secret volumes are always root:root-owned; there is no
        // way to change the owning UID, only the *group*, via the pod's
        // `fsGroup` below. 0440 (group-readable) plus `fsGroup` equal
        // to the running gid (`run_as.gid`, default 65532) is the exact combination the broker's
        // own signing-key mount already proved works against a live cluster
        // (e2e/manifests/broker.yaml) — `defaultMode: 0400` here would leave
        // a non-root tool unable to read its own token at all.
        "secret": { "secretName": token_secret_name, "defaultMode": 0o440 }
    })] };
    let mut volume_mounts = if no_token { Vec::new() } else { vec![serde_json::json!({
        "name": "token",
        "mountPath": TOOL_TOKEN_MOUNT_PATH,
        "subPath": "token",
        "readOnly": true
    })] };
    let mut init_containers: Vec<serde_json::Value> = Vec::new();
    // E1: a command-template tool gets the executor installed by an init container that runs FIRST. Same hardened security context
    // and fixed requests == limits as the workspace init container (the pod's QoS class is unchanged); no stdin.
    if tool.exec.is_some() {
        init_containers.push(serde_json::json!({
            "name": super::EXEC_INSTALL_CONTAINER_NAME,
            "image": workspace_init_image,
            "command": [EXEC_BIN_IN_INIT_IMAGE],
            "args": ["install", EXEC_INSTALL_DEST],
            "securityContext": {
                "readOnlyRootFilesystem": true,
                "allowPrivilegeEscalation": false,
                "capabilities": { "drop": ["ALL"] }
            },
            "resources": {
                "requests": { "cpu": WORKSPACE_INIT_CPU, "memory": WORKSPACE_INIT_MEMORY },
                "limits": { "cpu": WORKSPACE_INIT_CPU, "memory": WORKSPACE_INIT_MEMORY }
            },
            "volumeMounts": [
                { "name": EXEC_VOLUME_NAME, "mountPath": EXEC_MOUNT_PATH }
            ]
        }));
    }
    if tool.needs_workspace {
        let mut workspace_volume = serde_json::json!({ "name": "workspace", "emptyDir": {} });
        if let Some(total_bytes) = workspace_attachments_total_bytes {
            // A7: a backstop, not the authoritative bound -- the
            // coordinator's own pre-Job cap (WORKSPACE_MAX_BYTES) is
            // what's actually enforced before any byte is sent; this
            // is kubelet's own periodic eviction check, insurance on
            // top.
            const SIZE_LIMIT_HEADROOM_BYTES: u64 = 1024 * 1024;
            workspace_volume["emptyDir"]["sizeLimit"] =
                serde_json::json!((total_bytes + SIZE_LIMIT_HEADROOM_BYTES).to_string());
            // R-TA3 (task-2-quality-review.md finding 1): requests == limits
            // on both fields so this container can never downgrade a tool
            // pod's QoS class. Kubernetes computes QoS over EVERY container
            // in the pod, init containers included -- `Guaranteed` requires
            // every one of them to set equal cpu+memory requests/limits. A
            // tool whose own `resources` are deliberately set for
            // `Guaranteed` QoS (the only documented way in this codebase to
            // protect a workload from eviction under memory pressure --
            // e2e/manifests/conduit.yaml's own comment) would otherwise be
            // silently downgraded to `Burstable` the moment this init
            // container is added. Fixed, not derived from `tool.resources`:
            // this container's own workload (decode a stream the
            // coordinator already caps at WORKSPACE_MAX_BYTES, plus a fixed
            // coordinator-binary footprint) has nothing to do with whatever
            // the tool itself declares.
            init_containers.push(serde_json::json!({
                "name": super::WORKSPACE_INIT_CONTAINER_NAME,
                "image": workspace_init_image,
                "args": ["unpack-workspace", format!("{}/attachments", inv.workspace)],
                "stdin": true,
                "stdinOnce": true,
                "tty": false,
                "securityContext": {
                    "readOnlyRootFilesystem": true,
                    "allowPrivilegeEscalation": false,
                    "capabilities": { "drop": ["ALL"] }
                },
                "resources": {
                    "requests": { "cpu": WORKSPACE_INIT_CPU, "memory": WORKSPACE_INIT_MEMORY },
                    "limits": { "cpu": WORKSPACE_INIT_CPU, "memory": WORKSPACE_INIT_MEMORY }
                },
                "volumeMounts": [
                    { "name": "workspace", "mountPath": inv.workspace }
                ]
            }));
        }
        volumes.push(workspace_volume);
        volume_mounts.push(serde_json::json!({ "name": "workspace", "mountPath": inv.workspace }));
    }

    let mut env: Vec<serde_json::Value> = base_url_envs
        .iter()
        .map(|(k, v)| serde_json::json!({ "name": k, "value": v }))
        .collect();
    if delegation_mounted {
        // The `token` Secret volume already carries the `delegation` key
        // (same Secret object); mount it as its own file.
        volume_mounts.push(serde_json::json!({
            "name": "token",
            "mountPath": TOOL_DELEGATION_MOUNT_PATH,
            "subPath": "delegation",
            "readOnly": true
        }));
        // By reference, never a literal: the token must not appear in the Job spec.
        if tool.uses.llm {
            env.push(delegation_env(LLM_DELEGATION_ENV, token_secret_name));
        }
        if tool.uses.embeddings || tool.uses.chat || tool.uses.attachments || tool.background_reporting {
            env.push(delegation_env(OPERATION_DELEGATION_ENV, token_secret_name));
        }
    }

    if identity_mounted {
        // The same `token` Secret volume carries the `identity` key; mounted as its
        // own file, never as an env var (the file is the contract, spec §3.5).
        volume_mounts.push(serde_json::json!({
            "name": "token",
            "mountPath": TOOL_IDENTITY_MOUNT_PATH,
            "subPath": "identity",
            "readOnly": true
        }));
    }

    // H13/H14/T11: the standard proxy env plus KUBECLAW_PROXY_HOSTPORT. The caller decided the precondition (operator
    // variable AND a public or tcp credential).
    // The token comes from the Job's own token Secret by reference; `$(KUBECLAW_PROXY_TOKEN)` is Kubernetes dependent-
    // variable expansion, which only sees variables defined EARLIER in the same list, so the token var comes first.
    // Ordering invariant: every operator-supplied env entry (catalog `base_url_envs`) precedes the token var, so a value
    // of `$(KUBECLAW_PROXY_TOKEN)` under another name stays literal and cannot copy the token; pinned by
    // `operator_env_precedes_the_proxy_token_var`.
    if let Some(authority) = broker_proxy {
        env.retain(|e| !PROXY_ENVS.iter().any(|n| e["name"] == *n));
        env.push(serde_json::json!({
            "name": PROXY_TOKEN_ENV,
            "valueFrom": { "secretKeyRef": { "name": token_secret_name, "key": "token" } }
        }));
        let url = format!("http://kubeclaw:$({PROXY_TOKEN_ENV})@{authority}");
        for n in ["HTTPS_PROXY", "https_proxy"] {
            env.push(serde_json::json!({ "name": n, "value": url }));
        }
        // T11: the broker's bare host:port, last of the four. No secret, so no ordering constraint beyond "after the
        // token var".
        env.push(serde_json::json!({ "name": PROXY_HOSTPORT_ENV, "value": authority }));
    }

    // Spec 4.4 (S1, S2, S7, S8): a private disk-backed emptyDir at /tmp for EVERY tool Job. Appended last so volumes[0] is still
    // the token and the workspace volume keeps its place; HOME/TMPDIR are the LAST env entries so they win over a same-named
    // catalog env (Kubernetes uses the last duplicate). No `medium`: tmpfs would count against the memory limit.
    volumes.push(serde_json::json!({
        "name": "scratch",
        "emptyDir": { "sizeLimit": format!("{}Mi", effective_scratch_mib(tool.scratch_mib, scratch_max_mib)) }
    }));
    volume_mounts.push(serde_json::json!({ "name": "scratch", "mountPath": "/tmp" }));
    // M8: a memory-backed emptyDir at /dev/shm, only when declared. Appended after scratch so volumes[0] is still
    // the token.
    // tmpfs pages count against the container's memory limit (M9 warns at registration when there is none).
    if let Some(shm) = effective_shm_mib(tool.shm_mib, shm_max_mib) {
        volumes.push(serde_json::json!({
            "name": "shm",
            "emptyDir": { "medium": "Memory", "sizeLimit": format!("{shm}Mi") }
        }));
        volume_mounts.push(serde_json::json!({ "name": "shm", "mountPath": "/dev/shm" }));
    }
    // E1: the executor volume, last, so every existing index is unchanged; the tool container sees it read-only.
    if tool.exec.is_some() {
        volumes.push(serde_json::json!({
            "name": EXEC_VOLUME_NAME,
            "emptyDir": { "sizeLimit": "16Mi" }
        }));
        volume_mounts.push(serde_json::json!({ "name": EXEC_VOLUME_NAME, "mountPath": EXEC_MOUNT_PATH, "readOnly": true }));
    }
    // V12: `inv.mounts` is the single source of truth for PVCs. Duplicate paths are refused; `/work` is only for a sandbox.
    {
        let mut seen = std::collections::BTreeSet::new();
        for m in &inv.mounts {
            anyhow::ensure!(seen.insert(m.path.as_str()), "two volume mounts share the path '{}'", m.path);
        }
    }
    let work_mounted = inv.mounts.iter().any(|m| m.path == SANDBOX_WORK_PATH);
    anyhow::ensure!(tool.sandbox.is_some() || !work_mounted, "only a sandbox may mount a volume at {SANDBOX_WORK_PATH}");
    // S8: a sandbox's `/work` (disk-backed emptyDir, read-write; clamped to the operator scratch ceiling like `/tmp`), after every existing volume so no index moves.
    // A mount at `/work` replaces the emptyDir (and its mount) with that volume, named `work` (below); `HOME=/work` stays.
    if let Some(sb) = &tool.sandbox {
        if !work_mounted {
            volumes.push(work_volume_json(work, sb.work_mib.min(scratch_max_mib)));
            volume_mounts.push(serde_json::json!({ "name": SANDBOX_WORK_VOLUME_NAME, "mountPath": SANDBOX_WORK_PATH }));
        }
    }
    // V12: managed/deployment PVC mounts, after every other volume so no existing index moves (`vol-<n>`, n = position in `mounts`).
    for (n, m) in inv.mounts.iter().enumerate() {
        // The label index `n` is always the position in `mounts`; a sandbox's `/work` volume keeps the name `work`.
        let vname = if tool.sandbox.is_some() && m.path == SANDBOX_WORK_PATH { SANDBOX_WORK_VOLUME_NAME.to_string() } else { format!("vol-{n}") };
        volumes.push(serde_json::json!({
            "name": vname,
            "persistentVolumeClaim": { "claimName": m.claim, "readOnly": m.read_only }
        }));
        volume_mounts.push(serde_json::json!({ "name": vname, "mountPath": m.path, "readOnly": m.read_only }));
    }
    // Drop a same-named catalog entry rather than emit a duplicate name (admission policies may reject duplicates).
    env.retain(|e| !SCRATCH_ENVS.iter().any(|n| e["name"] == *n));
    for n in SCRATCH_ENVS {
        env.push(serde_json::json!({ "name": n, "value": "/tmp" }));
    }
    if tool.sandbox.is_some() {
        // S8: HOME is the LAST entry, so it wins over the scratch HOME above (Kubernetes uses the last duplicate).
        env.retain(|e| e["name"] != "HOME");
        env.push(serde_json::json!({ "name": "HOME", "value": SANDBOX_WORK_PATH }));
    }

    let (run_uid, run_gid) = tool.run_as.map_or((DEFAULT_RUN_AS_ID, DEFAULT_RUN_AS_ID), |r| (r.uid, r.gid));
    let mut pod_spec = serde_json::json!({
        "automountServiceAccountToken": false,
        "restartPolicy": "Never",
        "dnsPolicy": "None",
        "dnsConfig": { "nameservers": [dns_ip] },
        "securityContext": {
            "runAsNonRoot": true,
            "runAsUser": run_uid,
            "runAsGroup": run_gid,
            // Must equal runAsGroup (`run_as.gid`, default 65532): this is what
            // lets the non-root container actually read the
            // root:root-owned Secret volume mounted below (see
            // the token volume's comment).
            "fsGroup": run_gid,
            "seccompProfile": { "type": "RuntimeDefault" }
        },
        "containers": [{
            "name": super::TOOL_CONTAINER_NAME,
            "image": tool.image,
            "stdin": true,
            "stdinOnce": true,
            "tty": false,
            "env": env,
            "resources": tool.resources,
            "securityContext": {
                "readOnlyRootFilesystem": true,
                "allowPrivilegeEscalation": false,
                "capabilities": { "drop": ["ALL"] }
            },
            "volumeMounts": volume_mounts
        }],
        "volumes": volumes
    });
    // Omit the key entirely when there's nothing to add: an explicit
    // empty Vec would still serialize as "initContainers": [], which is
    // NOT byte-identical to today's spec (A7's explicit requirement).
    if !init_containers.is_empty() {
        pod_spec["initContainers"] = serde_json::json!(init_containers);
    }
    let mount_labels = crate::jobs::mount_pod_labels(&inv.mounts);
    if !mount_labels.is_empty() {
        // V16: no recursive chown on every mount of a managed PVC.
        pod_spec["securityContext"]["fsGroupChangePolicy"] = serde_json::json!("OnRootMismatch");
    }
    if tool.exec.is_some() {
        // The executor is the container's process (E1); its argv comes from the spec fed on stdin.
        pod_spec["containers"][0]["command"] = serde_json::json!([format!("{EXEC_MOUNT_PATH}/exec")]);
        pod_spec["containers"][0]["args"] = serde_json::json!([]);
    }
    if let Some(rc) = tool.sandbox.as_ref().and_then(|s| s.runtime_class.as_deref()) {
        pod_spec["runtimeClassName"] = serde_json::json!(rc);
    }
    if tool.sandbox.is_some() {
        // No `*_SERVICE_HOST`/`*_PORT` env of the broker, gateway or any other Service in the namespace.
        pod_spec["enableServiceLinks"] = serde_json::json!(false);
    }
    if let Some(p) = egress {
        apply_egress_profile(&mut pod_spec, p);
    }

    let mut job_json = serde_json::json!({
        "apiVersion": "batch/v1",
        "kind": "Job",
        "metadata": { "name": name, "namespace": namespace },
        "spec": {
            "backoffLimit": 0,
            "activeDeadlineSeconds": active_deadline,
            "template": {
                "metadata": {
                    // `kubeclaw.io/workload: "true"` is load-bearing, not
                    // decorative: it is the exact podSelector the single
                    // static NetworkPolicy (e2e/manifests/networkpolicy.yaml)
                    // matches on. A pod selected by *no* NetworkPolicy has
                    // unrestricted egress in Kubernetes — not blocked — so
                    // omitting this label would leave the untrusted tier
                    // with no egress restriction at all. `tier` and `tool`
                    // are observability-only; if either file changes its
                    // selector, the other must change too.
                    "labels": {
                        "kubeclaw.io/workload": "true",
                        "kubeclaw.io/tier": "t3",
                        "kubeclaw.io/tool": tool.name
                    }
                },
                "spec": pod_spec
            }
        }
    });

    // V7: the release barrier finds a Job's pods through these (absent without a managed mount, so goldens are unchanged).
    for (k, v) in &mount_labels {
        job_json["spec"]["template"]["metadata"]["labels"][k.as_str()] = serde_json::json!(v);
    }
    if let Some(p) = egress {
        job_json["spec"]["template"]["metadata"]["labels"]["kubeclaw.io/egress-profile"] =
            serde_json::json!(p.name);
    }
    if let Some(sb) = &tool.sandbox {
        // S6/S18: a registry tool could be named `sandbox-x`, so the source label is the discriminator. The base
        // `kubeclaw-sandbox-deny` policy selects `kubeclaw.io/sandbox: "none"`; such a pod must NOT carry the workload label.
        let labels = &mut job_json["spec"]["template"]["metadata"]["labels"];
        labels["kubeclaw.io/source"] = serde_json::json!("sandbox");
        labels["kubeclaw.io/sandbox"] = serde_json::json!(sb.network.as_str());
        if sb.network == crate::jobs::SandboxNetwork::None {
            labels.as_object_mut().expect("labels is an object").remove("kubeclaw.io/workload");
        }
    }

    if let Some(b) = bg {
        job_json["metadata"]["labels"] = serde_json::json!({
            "kubeclaw.io/source": "background",
            "kubeclaw.io/task-id": b.task_id,
            "kubeclaw.io/tool": tool.name,
        });
        job_json["spec"]["ttlSecondsAfterFinished"] = serde_json::json!(BACKGROUND_JOB_TTL_SECONDS);
    }

    Ok(job_json)
}

/// S8/W14: the `work` volume of a sandbox pod.
fn work_volume_json(work: &crate::jobs::WorkSource, size_mib: u32) -> serde_json::Value {
    match work {
        crate::jobs::WorkSource::EmptyDir => serde_json::json!({
            "name": SANDBOX_WORK_VOLUME_NAME,
            "emptyDir": { "sizeLimit": format!("{size_mib}Mi") }
        }),
    }
}

/// The per-call Job spec (foreground or background): `build_job_json` as a typed `Job`, `/work` an emptyDir.
#[allow(clippy::too_many_arguments)]
pub fn build_job_spec_with(
    namespace: &str,
    job_id: &str,
    tool: &ToolManifestRow,
    inv: &ToolInvocation,
    token_secret_name: &str,
    base_url_envs: &BTreeMap<String, String>,
    dns_ip: &str,
    workspace_init_image: &str,
    workspace_attachments_total_bytes: Option<u64>,
    delegation_mounted: bool,
    identity_mounted: bool,
    bg: Option<&BackgroundSpec>,
    scratch_max_mib: u32,
    shm_max_mib: u32,
    broker_proxy: Option<&str>,
    egress: Option<&crate::egress::Profile>,
) -> anyhow::Result<k8s_openapi::api::batch::v1::Job> {
    let json = build_job_json(
        namespace,
        job_id,
        tool,
        inv,
        token_secret_name,
        base_url_envs,
        dns_ip,
        workspace_init_image,
        workspace_attachments_total_bytes,
        delegation_mounted,
        identity_mounted,
        bg,
        scratch_max_mib,
        shm_max_mib,
        broker_proxy,
        egress,
        &crate::jobs::WorkSource::EmptyDir,
        false,
    )?;
    serde_json::from_value(json).context("building Job spec")
}

/// W3: the warm sandbox Pod for `spec`: the per-call sandbox Job's pod template (same builder, so the two cannot drift) as an
/// ownerless Pod. Differences from the per-call template: the main container runs `/.kubeclaw/exec serve` with no stdin, the pod has
/// `activeDeadlineSeconds = lifetime`, the labels `kubeclaw.io/warm` and `kubeclaw.io/warm-id`, and NO token volume, env or proxy
/// in any network mode (a warm pod holds no credential; the per-call template mounts a token for `broker` and `profile`).
#[allow(clippy::too_many_arguments)]
pub fn build_warm_pod(
    namespace: &str,
    spec: &crate::jobs::WarmPodSpec,
    dns_ip: &str,
    workspace_init_image: &str,
    scratch_max_mib: u32,
    shm_max_mib: u32,
    egress: Option<&crate::egress::Profile>,
) -> anyhow::Result<Pod> {
    anyhow::ensure!(spec.tool.sandbox.is_some(), "a warm pod is built from a sandbox row");
    anyhow::ensure!(spec.lifetime >= Duration::from_secs(1), "a warm pod's lifetime must be at least 1 second");
    let inv = ToolInvocation {
        tool: spec.tool.name.clone(),
        arguments: serde_json::json!({}),
        turn_id: "warm".into(),
        workspace: "/workspace".into(),
        exec_spec: None,
        mounts: Vec::new(),
        job_id: None,
    };
    let mut job = build_job_json(
        namespace,
        &spec.warm_id.to_string(),
        &spec.tool,
        &inv,
        "",
        &BTreeMap::new(),
        dns_ip,
        workspace_init_image,
        None,
        false,
        false,
        None,
        scratch_max_mib,
        shm_max_mib,
        None,
        egress,
        &spec.work,
        true,
    )?;
    let mut template = job["spec"]["template"].take();
    let mut pod_spec = template["spec"].take();
    let mut labels = template["metadata"]["labels"].take();
    // No stdin: nothing attaches to a warm pod; the calls come through `pods/exec`.
    let main = &mut pod_spec["containers"][0];
    main["command"] = serde_json::json!([format!("{EXEC_MOUNT_PATH}/exec"), "serve"]);
    main["args"] = serde_json::json!([]);
    let m = main.as_object_mut().context("container is an object")?;
    m.remove("stdin");
    m.remove("stdinOnce");
    m.remove("tty");
    pod_spec["activeDeadlineSeconds"] = serde_json::json!(spec.lifetime.as_secs());
    labels["kubeclaw.io/warm"] = serde_json::json!("true");
    labels["kubeclaw.io/warm-id"] = serde_json::json!(spec.warm_id.to_string());
    let pod = serde_json::json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": { "name": spec.pod_name, "namespace": namespace, "labels": labels },
        "spec": pod_spec
    });
    serde_json::from_value(pod).context("building warm Pod")
}

/// The foreground Job spec: `build_job_spec_with` without a background part.
#[allow(clippy::too_many_arguments)]
pub fn build_job_spec(
    namespace: &str,
    job_id: &str,
    tool: &ToolManifestRow,
    inv: &ToolInvocation,
    token_secret_name: &str,
    base_url_envs: &BTreeMap<String, String>,
    dns_ip: &str,
    workspace_init_image: &str,
    workspace_attachments_total_bytes: Option<u64>,
    delegation_mounted: bool,
    identity_mounted: bool,
) -> anyhow::Result<k8s_openapi::api::batch::v1::Job> {
    build_job_spec_with(
        namespace,
        job_id,
        tool,
        inv,
        token_secret_name,
        base_url_envs,
        dns_ip,
        workspace_init_image,
        workspace_attachments_total_bytes,
        delegation_mounted,
        identity_mounted,
        None,
        crate::config::DEFAULT_TOOL_SCRATCH_MAX_MIB,
        crate::config::DEFAULT_TOOL_SHM_MAX_MIB,
        None,
        None,
    )
}

/// The Secret's `stringData`: the broker token, plus the delegation and identity tokens when the tool has them. Shared
/// by the foreground `attempt` and the background `start_bg`.
fn secret_string_data(
    token: &str,
    delegation: Option<&str>,
    identity: Option<&str>,
) -> serde_json::Value {
    let mut string_data = serde_json::json!({ "token": token });
    if let Some(d) = delegation {
        string_data["delegation"] = serde_json::Value::String(d.to_string());
    }
    if let Some(i) = identity {
        string_data["identity"] = serde_json::Value::String(i.to_string());
    }
    string_data
}

/// The token Secret of a background Job: garbage-collected with the Job. NO `blockOwnerDeletion`: it would need
/// `jobs/finalizers` permission under OwnerReferencesPermissionEnforcement (SD7).
pub(crate) fn bg_secret_json(
    namespace: &str,
    secret: &str,
    job: &str,
    job_uid: &str,
    string_data: serde_json::Value,
) -> serde_json::Value {
    serde_json::json!({
        "apiVersion": "v1", "kind": "Secret",
        "metadata": {
            "name": secret, "namespace": namespace,
            "ownerReferences": [{"apiVersion": "batch/v1", "kind": "Job", "name": job, "uid": job_uid, "controller": false}]
        },
        "stringData": string_data
    })
}

enum MainState {
    NotStarted,
    Running,
    Terminated {
        exit_code: i32,
        reason: Option<String>,
    },
}

/// The main `tool` container's state. A terminated state with no `started_at` is the SYNTHETIC "killed before it ever
/// ran" record (`ContainerStatusUnknown`), not a result (same discriminator as `container_has_really_run`).
fn main_state(pod: &Pod) -> MainState {
    let state = pod
        .status
        .as_ref()
        .and_then(|s| s.container_statuses.as_ref())
        .and_then(|cs| cs.iter().find(|c| c.name == super::TOOL_CONTAINER_NAME))
        .and_then(|c| c.state.as_ref());
    match state {
        Some(s) if s.running.is_some() => MainState::Running,
        Some(s) => match s.terminated.as_ref() {
            Some(t) if t.started_at.is_some() => MainState::Terminated {
                exit_code: t.exit_code,
                reason: t.reason.clone(),
            },
            _ => MainState::NotStarted,
        },
        None => MainState::NotStarted,
    }
}

/// ONE pure classifier shared by the supervisor and the reconciler (SD4). `pods` is the Job's pod list (backoffLimit 0:
/// at most one; the first is used).
pub(crate) fn classify_background(job: Option<&K8sJob>, pods: &[Pod]) -> BgObservation {
    let Some(job) = job else {
        return BgObservation::Missing;
    };
    let fed = job
        .metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get(FED_ANNOTATION))
        .is_some_and(|v| v == "true");
    let conditions = job
        .status
        .as_ref()
        .and_then(|s| s.conditions.as_deref())
        .unwrap_or(&[]);
    let cond = |t: &str| {
        conditions
            .iter()
            .find(|c| c.type_ == t && c.status == "True")
    };
    // Row 3: a deadline kill is NOT reported as "tool exited 137": checked before everything else.
    if cond("Failed").is_some_and(|c| c.reason.as_deref() == Some("DeadlineExceeded")) {
        return BgObservation::DeadlineExceeded;
    }
    let terminal = cond("Complete").is_some() || cond("Failed").is_some();
    if !terminal && job.metadata.deletion_timestamp.is_some() {
        return BgObservation::Terminating;
    }
    let Some(pod) = pods.first() else {
        return if terminal || fed {
            BgObservation::PodLost
        } else {
            BgObservation::Pending { fed: false }
        };
    };
    let phase = pod
        .status
        .as_ref()
        .and_then(|s| s.phase.as_deref())
        .unwrap_or("");
    // An evicted pod is lost whatever its containers say (a scratch overrun can leave a clean exit 0). DeadlineExceeded and
    // Terminating were decided above and keep precedence.
    if pod_evicted(pod).is_some() {
        return BgObservation::PodLost;
    }
    match main_state(pod) {
        MainState::Terminated { exit_code, reason } => BgObservation::Finished {
            exit_code,
            reason,
            fed,
        },
        MainState::Running => BgObservation::Running { fed },
        MainState::NotStarted if terminal || phase == "Failed" => BgObservation::PodLost,
        // Row 15 (P4): an unreachable node is not a lost pod by itself; the deadline bounds it.
        MainState::NotStarted if phase == "Unknown" => {
            if fed {
                BgObservation::Running { fed: true }
            } else {
                BgObservation::Pending { fed: false }
            }
        }
        MainState::NotStarted => BgObservation::Pending { fed },
    }
}

pub(crate) fn log_read_to_result(
    exit_code: i32,
    reason: Option<&str>,
    read: Result<String, kube::Error>,
    limit: usize,
) -> anyhow::Result<JobResult> {
    use crate::task::background_text::{TOOL_COULD_NOT_BE_RUN, TOOL_OUTPUT_TOO_LARGE};
    // The process's own exit code, so exit 0 with an unusable log can be told from a crash (spec 4.6).
    let too_large = || JobResult::Error {
        exit_code,
        stderr_tail: TOOL_OUTPUT_TOO_LARGE.to_string(),
    };
    match read {
        Ok(log) if log.len() > limit => Ok(too_large()),
        Ok(log) => Ok(interpret_completion(exit_code, reason, &log, &log)),
        // The log is gone with its pod: definitive.
        Err(kube::Error::Api(e)) if e.code == 404 => Ok(JobResult::Error {
            exit_code: 1,
            stderr_tail: TOOL_COULD_NOT_BE_RUN.to_string(),
        }),
        // `limit_bytes` can cut inside a multi-byte character: the read then fails with the RAW bytes (P3). If those
        // exceed the limit the log was too large; otherwise it is genuinely not UTF-8 (definitive, not a retry loop).
        Err(kube::Error::FromUtf8(e)) if e.as_bytes().len() > limit => {
            Ok(too_large())
        }
        Err(kube::Error::FromUtf8(_)) => Ok(JobResult::Error {
            exit_code,
            stderr_tail: TOOL_OUTPUT_NOT_UTF8.to_string(),
        }),
        Err(e) => Err(anyhow::Error::new(e).context("reading the tool Job's log")),
    }
}

/// A foreground tool Job's outcome from how its pod ended and its (capped) log read. An ordinary exit maps through
/// `log_read_to_result` (too large, not UTF-8, gone, or `interpret_completion`), except that a non-zero OOM kill with an unusable
/// read (oversized, 404, errored, not UTF-8) takes the OOM diagnosis, not the read's mapping; an eviction is ALWAYS an error carrying the
/// kubelet's message, whatever the read did: the log's tail is kept only when the read succeeded within `cap`.
fn foreground_result(exit: PodExit, read: Result<String, kube::Error>, cap: usize) -> anyhow::Result<JobResult> {
    match exit {
        // A non-zero OOM kill whose log is unusable (oversized, errored, not UTF-8) wins over the read (unlike the background path,
        // which maps the read first): the model must see the resource-limit diagnosis, not "too large" or a read error. A usable
        // log falls through, so the diagnosis keeps its tail.
        PodExit::Exited { exit_code, reason }
            if exit_code != 0
                && reason.as_deref() == Some(OOM_KILLED_REASON)
                && !matches!(&read, Ok(log) if log.len() <= cap) =>
        {
            Ok(interpret_completion(exit_code, reason.as_deref(), "", ""))
        }
        PodExit::Exited { exit_code, reason } => log_read_to_result(exit_code, reason.as_deref(), read, cap),
        exit @ PodExit::Evicted { .. } => {
            let text = match read {
                Ok(log) if log.len() <= cap => log,
                _ => String::new(),
            };
            Ok(interpret_pod_exit(exit, &text))
        }
    }
}

/// Turns a finished attempt's raw exit code, termination reason, and
/// captured stdio into the `JobResult` the turn loop sees. Never called for
/// a Job that timed out — that path in `run()` returns `JobResult::Timeout`
/// directly, without ever reaching this function, which is what keeps the
/// two states distinct at the type level rather than by convention.
///
/// `reason` is folded into `stderr_tail` only for the OOM case (spec §7.2:
/// "Tool error to the model with stderr tail") — an OOM-killed container's
/// own log tail rarely says anything about *why* it died (the kernel's OOM
/// killer sends `SIGKILL`; there is no chance for the tool to log a last
/// word), so without this the model would see a bare "tool exited 137: "
/// with no way to tell an out-of-memory kill apart from any other signal.
fn interpret_completion(
    exit_code: i32,
    reason: Option<&str>,
    stdout: &str,
    stderr: &str,
) -> JobResult {
    let stderr_tail = tail(stderr, 50);
    if exit_code != 0 {
        let stderr_tail = if reason == Some(OOM_KILLED_REASON) {
            format!("killed: {OOM_KILLED_REASON} (exceeded its memory limit)\n{stderr_tail}")
        } else {
            stderr_tail
        };
        return JobResult::Error {
            exit_code,
            stderr_tail,
        };
    }
    match serde_json::from_str::<serde_json::Value>(stdout.trim()) {
        Ok(value) => JobResult::Ok(value),
        Err(_) => JobResult::Error {
            exit_code: 0,
            stderr_tail,
        },
    }
}

/// R-TA4: the fixed, opaque `JobResult` for a workspace-prep failure
/// that has no real container exit code to report -- `wait_for_init_
/// container` itself erroring, `WORKSPACE_FEED_TIMEOUT` elapsing, or
/// `attach_and_feed_stdin` failing outright (the init container's own
/// `Terminated` state is handled separately in `feed_workspace`, via
/// `interpret_completion`, since that DOES have a real exit code/log).
/// `exit_code: 1` is a fixed placeholder, matching A6's `"tool exited
/// N: <stderr tail>"` shape with this opaque text standing in for the
/// stderr tail. The real cause is Debug-escaped to the server log here,
/// never shown to the model.
fn workspace_failed(
    job_name: &str,
    tool: &ToolManifestRow,
    inv: &ToolInvocation,
    cause: anyhow::Error,
) -> JobResult {
    tracing::error!(
        job = %job_name,
        tool = %tool.name,
        turn_id = %inv.turn_id,
        error = ?cause,
        "preparing the tool's workspace failed"
    );
    JobResult::Error {
        exit_code: 1,
        stderr_tail: WORKSPACE_NOT_PREPARED.to_string(),
    }
}

/// Task 1 (gap/followups-g1b, review finding: "the main-container path
/// still ends the whole turn on an infra failure, inconsistently with
/// `workspace_failed` above"): the same fixed, opaque `JobResult` shape
/// as `workspace_failed`, for the main "tool" container's own analogous
/// infrastructure failures -- none of which have a real container exit
/// code/log to show the model:
///
///   - `jobs.create` failing in `attempt` (the Job this call's main
///     container will run never gets created at all);
///   - `wait_for_pod` erroring (an apiserver list/watch failure while
///     waiting for the main container to reach `Running`);
///   - `attach_and_feed_stdin` to the MAIN container failing outright
///     (attach, or the stdin write);
///   - `wait_for_exit_code` erroring (an apiserver `get` failure while
///     polling for the main container's exit code).
///
/// Deliberately NOT used for `attempt`'s earlier, pre-Job steps
/// (`credential_ids`, `KeyRing::mint`, the capability token Secret's own
/// `create`, `resolve_base_url_envs`, `build_job_spec`) -- see each call
/// site's own comment, but in short: those concern identity, credential
/// scope, and catalog consistency (security/config-sensitive, and in
/// `credential_ids`'s case a second, independent authorization gate --
/// T13(i)) rather than Kubernetes Job/Pod orchestration mechanics, and
/// stay turn-ending exactly as the review's own preservation list
/// requires ("authorization denials; caps refusals ... do not touch
/// those"). Everything from `jobs.create` onward is ordinary cluster
/// infrastructure, identical in kind to `workspace_failed`'s own
/// init-container wait/attach/timeout handling.
pub(crate) fn tool_job_failed(
    job_name: &str,
    tool: &ToolManifestRow,
    inv: &ToolInvocation,
    cause: anyhow::Error,
) -> JobResult {
    tracing::error!(
        job = %job_name,
        tool = %tool.name,
        turn_id = %inv.turn_id,
        error = ?cause,
        "running the tool's main container failed before it produced a result"
    );
    JobResult::Error {
        exit_code: 1,
        stderr_tail: "the tool could not be run".to_string(),
    }
}

/// A sandbox row the runner itself refuses (its second lock: a row that fails `check_sandbox_row`, the deny policy not ready, an unbound
/// profile at spawn). Same opaque shape as `tool_job_failed`, but with one of the two fixed texts the sandbox metrics recognise, so a
/// refusal counts as `refused` and not as a `nonzero` exit.
fn sandbox_refused(job_name: &str, tool: &ToolManifestRow, inv: &ToolInvocation, cause: anyhow::Error, text: &'static str) -> JobResult {
    tracing::error!(job = %job_name, tool = %tool.name, turn_id = %inv.turn_id, error = ?cause, "the runner refused a sandbox Job");
    JobResult::Error { exit_code: 1, stderr_tail: text.to_string() }
}

/// True when `e` is (or wraps) an API 409.
fn is_conflict(e: &anyhow::Error) -> bool {
    e.chain().any(|c| matches!(c.downcast_ref::<kube::Error>(), Some(kube::Error::Api(a)) if a.code == 409))
}

/// V7: Foreground propagation: the Job object stays until its pods are gone.
fn foreground_delete_params() -> DeleteParams {
    DeleteParams { propagation_policy: Some(PropagationPolicy::Foreground), ..DeleteParams::default() }
}

/// Guarantees the Job and its token Secret are reaped no matter how
/// `attempt()` exits — success, an early `?` (a catalog mismatch, a bad
/// spec), an early `Ok(tool_job_failed(..))` return (Task 1: a failed
/// `create`), or the pod's whole future being dropped
/// mid-flight when `run()`'s outer `timeout` elapses. A plain "reap at the
/// end of the function" sequence only runs on the paths that reach it: an
/// early return skips it, and a future that is cancelled by `tokio::time::
/// timeout` is dropped without running anything sequenced after its next
/// await point, so nothing "at the end" ever executes at all. `Drop` runs
/// on every one of those paths, so it's the only place this can live.
/// `Drop::drop` can't `.await`, so it hands the actual deletes to a
/// detached task — best-effort, same as the reap this replaces (both
/// discard the `Result`), but now unconditional rather than
/// happy-path-only. Architecture spec §7.2 requires a timed-out attempt to
/// end in "Job reaped"; this is what makes that true.
struct JobCleanupGuard {
    jobs: Api<K8sJob>,
    secrets: Api<Secret>,
    job_name: Option<String>,
    /// `None` for a Job with no token Secret (a `network: none` sandbox).
    secret_name: Option<String>,
    /// V7: a Job with a managed mount is deleted with Foreground propagation (the Job object stays until its pods are gone, so
    /// "Job 404" in the release barrier means the pods are gone); never a Background delete for these.
    foreground: bool,
}

impl Drop for JobCleanupGuard {
    fn drop(&mut self) {
        let reap_params = DeleteParams {
            propagation_policy: Some(PropagationPolicy::Background),
            ..DeleteParams::default()
        };
        let job_params = if self.foreground { foreground_delete_params() } else { reap_params.clone() };
        let jobs = self.jobs.clone();
        let secrets = self.secrets.clone();
        let job_name = self.job_name.take();
        let secret_name = self.secret_name.take();
        tokio::spawn(async move {
            if let Some(job_name) = job_name {
                let _ = jobs.delete(&job_name, &job_params).await;
            }
            if let Some(secret_name) = secret_name {
                let _ = secrets.delete(&secret_name, &reap_params).await;
            }
        });
    }
}

pub struct K8sJobRunner {
    client: kube::Client,
    namespace: String,
    keyring: KeyRing,
    catalog: Catalog,
    /// The restricted-DNS Service's ClusterIP -- see `build_job_spec`'s
    /// `dns_ip` parameter doc comment for why every tool Job needs this
    /// pinned rather than discovered.
    dns_ip: String,
    /// A14: the coordinator's own image reference for the init
    /// container `build_job_spec` adds (A5) -- see
    /// `CoordinatorConfig::workspace_init_image`'s doc comment.
    workspace_init_image: String,
    /// The operator ceiling on a tool Job's `/tmp`; see `with_scratch_max_mib`.
    scratch_max_mib: u32,
    /// The operator ceiling on a tool Job's `/dev/shm`; see `with_shm_max_mib`.
    shm_max_mib: u32,
    /// The most log bytes a foreground tool Job's output may take; see `with_tool_output_max_bytes`.
    tool_output_max_bytes: usize,
    /// `KUBECLAW_BROKER_PROXY_URL`'s `host:port`; `None` = no proxy injection.
    broker_proxy: Option<String>,
    /// P3: the operator's profiles; empty = no profile applies to any tool.
    egress: std::sync::Arc<crate::egress::EgressProfiles>,
    /// S18: the cached existence check of the base `kubeclaw-sandbox-deny` NetworkPolicy.
    sandbox_ready: ReadyCache,
    /// W4: the `create pods/exec` probe's answer; see `AccessProbe`.
    warm_probe: std::sync::Arc<AccessProbe>,
    /// V13: the `create persistentvolumeclaims` probe's answer (same cache rules as `warm_probe`).
    volume_probe: std::sync::Arc<AccessProbe>,
}

/// W4/V13: the cached `create <resource>` access answer (pods/exec for warm sandboxes, persistentvolumeclaims for volumes). Only a definitive answer from the review's status is kept
/// (allowed or denied); a timeout or API error leaves it unknown, and `warm_available` then re-probes in the
/// background at most every `WARM_REPROBE_EVERY`.
#[derive(Default)]
struct AccessProbe {
    /// 0 = unknown, 1 = allowed, 2 = denied.
    state: std::sync::atomic::AtomicU8,
    last_attempt: std::sync::Mutex<Option<std::time::Instant>>,
}

const WARM_CREATE_TIMEOUT: Duration = Duration::from_secs(10);

/// True when `e` (from `warm_start`) is the API server refusing the pod create with 403: the `warm-sandboxes`
/// component is not installed. The turn layer maps it to "warm sandboxes are not enabled on this install".
pub fn warm_forbidden(e: &anyhow::Error) -> bool {
    e.chain().any(|c| matches!(c.downcast_ref::<kube::Error>(), Some(kube::Error::Api(a)) if a.code == 403))
}

const WARM_REPROBE_EVERY: Duration = Duration::from_secs(30);

/// One `SelfSubjectAccessReview` for `create pods/exec` in `namespace`: `Some(answer)` only when the API server answered.
async fn probe_exec_access(client: kube::Client, namespace: &str) -> Option<bool> {
    probe_access(client, namespace, "pods", Some("exec")).await
}

/// One `SelfSubjectAccessReview` for `create <resource>[/<subresource>]` in `namespace`.
async fn probe_access(client: kube::Client, namespace: &str, resource: &str, subresource: Option<&str>) -> Option<bool> {
    use k8s_openapi::api::authorization::v1::{ResourceAttributes, SelfSubjectAccessReview, SelfSubjectAccessReviewSpec};
    let review = SelfSubjectAccessReview {
        spec: SelfSubjectAccessReviewSpec {
            resource_attributes: Some(ResourceAttributes {
                namespace: Some(namespace.to_string()),
                verb: Some("create".into()),
                resource: Some(resource.into()),
                subresource: subresource.map(str::to_string),
                ..Default::default()
            }),
            ..Default::default()
        },
        ..Default::default()
    };
    let api: Api<SelfSubjectAccessReview> = Api::all(client);
    match timeout(SANDBOX_GET_TIMEOUT, api.create(&PostParams::default(), &review)).await {
        Ok(Ok(r)) => r.status.map(|s| s.allowed),
        Ok(Err(e)) => {
            tracing::warn!(error = %e, resource, "could not check whether the coordinator may create this resource; the feature is unavailable until a check succeeds");
            None
        }
        Err(_) => {
            tracing::warn!(resource, "timed out checking whether the coordinator may create this resource; the feature is unavailable until a check succeeds");
            None
        }
    }
}

impl AccessProbe {
    /// Stores a definitive answer (`what` names the feature in the log); `None` (a failed probe) changes nothing.
    fn record(&self, answer: Option<bool>, namespace: &str, what: &str) {
        use std::sync::atomic::Ordering::SeqCst;
        *self.last_attempt.lock().unwrap() = Some(std::time::Instant::now());
        match answer {
            Some(true) => {
                tracing::info!(namespace, "the coordinator may create {what}; the feature is available");
                self.state.store(1, SeqCst);
            }
            Some(false) => {
                tracing::warn!(
                    namespace,
                    "the coordinator may not create {what} (the optional RBAC component is not installed?); the feature is unavailable and the answer is cached: restart the coordinator after installing the component"
                );
                self.state.store(2, SeqCst);
            }
            None => {}
        }
    }

    /// The cached answer; while unknown, re-probes in the background at most every `WARM_REPROBE_EVERY` and answers false.
    fn available(self: &std::sync::Arc<Self>, client: &kube::Client, namespace: &str, resource: &'static str, subresource: Option<&'static str>) -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        match self.state.load(SeqCst) {
            1 => true,
            2 => false,
            _ => {
                let due = {
                    let mut last = self.last_attempt.lock().unwrap();
                    let due = last.is_none_or(|t| t.elapsed() >= WARM_REPROBE_EVERY);
                    if due {
                        *last = Some(std::time::Instant::now());
                    }
                    due
                };
                if due {
                    if let Ok(h) = tokio::runtime::Handle::try_current() {
                        let (probe, client, ns) = (self.clone(), client.clone(), namespace.to_string());
                        h.spawn(async move {
                            let answer = probe_access(client, &ns, resource, subresource).await;
                            probe.record(answer, &ns, &access_name(resource, subresource));
                        });
                    }
                }
                false
            }
        }
    }
}

fn access_name(resource: &str, subresource: Option<&str>) -> String {
    subresource.map_or_else(|| resource.to_string(), |s| format!("{resource}/{s}"))
}

/// S6/S18: the base NetworkPolicy that denies all traffic of `kubeclaw.io/sandbox: "none"` pods.
pub(crate) const SANDBOX_DENY_POLICY: &str = "kubeclaw-sandbox-deny";
/// How long a positive or negative readiness answer is reused.
pub(crate) const SANDBOX_READY_TTL: Duration = Duration::from_secs(30);
/// A negative answer (missing policy or a failed check) is reused only this long, so recovery is noticed quickly.
pub(crate) const SANDBOX_NOT_READY_TTL: Duration = Duration::from_secs(5);
/// The API `get` is abandoned (and counted as an error) after this long.
pub(crate) const SANDBOX_GET_TIMEOUT: Duration = Duration::from_secs(5);

/// A time-boxed cache of one boolean check (positives 30 s, negatives 5 s). The clock and the check are parameters so the
/// behaviour is unit-testable. A check error counts as "not ready", is cached like any negative answer and is never propagated.
/// A missing policy and a failed check are both logged at ERROR, so at most once per negative TTL.
#[derive(Default)]
pub(crate) struct ReadyCache {
    state: tokio::sync::Mutex<Option<(std::time::Instant, super::NetworkState)>>,
}

impl ReadyCache {
    /// `now` decides whether a stored answer is still fresh; `clock` is read AFTER the check completes and stamps the new
    /// entry, so a slow (e.g. timed-out) check does not produce an entry that is already partly expired.
    #[cfg(test)]
    pub(crate) async fn get<F, Fut, C>(&self, now: std::time::Instant, clock: C, check: F) -> bool
    where
        C: FnOnce() -> std::time::Instant,
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<bool, String>>,
    {
        self.get_state(now, clock, check).await == super::NetworkState::Ready
    }

    /// Like `get`, but tells a definitive "policy missing" (`Ok(false)`) from a failed check (`Err`, `Unknown`).
    pub(crate) async fn get_state<F, Fut, C>(&self, now: std::time::Instant, clock: C, check: F) -> super::NetworkState
    where
        C: FnOnce() -> std::time::Instant,
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<bool, String>>,
    {
        use super::NetworkState;
        // Held across the check: concurrent callers wait for one `get` instead of each issuing their own.
        let mut st = self.state.lock().await;
        if let Some((at, v)) = *st {
            let ttl = if v == NetworkState::Ready { SANDBOX_READY_TTL } else { SANDBOX_NOT_READY_TTL };
            if now.saturating_duration_since(at) < ttl {
                return v;
            }
        }
        let v = match check().await {
            Ok(true) => NetworkState::Ready,
            Ok(false) => {
                tracing::error!(policy = SANDBOX_DENY_POLICY, "the sandbox network policy is missing; network: none sandboxes are refused");
                NetworkState::Missing
            }
            Err(e) => {
                tracing::error!(error = %e, policy = SANDBOX_DENY_POLICY, "could not check the sandbox network policy; network: none sandboxes are refused");
                NetworkState::Unknown
            }
        };
        *st = Some((clock(), v));
        v
    }
}

/// The wire form of a v1 spec for `kubeclaw-exec line`: exactly one line. A trailing newline is normalised;
/// a newline inside is refused (compact serde_json never emits one: it escapes `\n` in strings).
pub(crate) fn warm_exec_line(spec: &[u8]) -> anyhow::Result<Vec<u8>> {
    let body = spec.strip_suffix(b"\n").unwrap_or(spec);
    if body.contains(&b'\n') {
        anyhow::bail!("the exec spec must be one compact JSON line");
    }
    let mut v = body.to_vec();
    v.push(b'\n');
    Ok(v)
}

/// W4: reads `r` to EOF, failing with `OutputTooLarge` as soon as more than `cap` bytes arrived (the rest is never buffered).
pub(crate) async fn read_capped<R: tokio::io::AsyncRead + Unpin>(mut r: R, cap: usize) -> Result<Vec<u8>, crate::jobs::WarmExecError> {
    use tokio::io::AsyncReadExt;
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = r
            .read(&mut buf)
            .await
            .map_err(|e| crate::jobs::WarmExecError::Connection(anyhow::Error::new(e).context("reading exec stdout")))?;
        if n == 0 {
            return Ok(out);
        }
        if out.len() + n > cap {
            return Err(crate::jobs::WarmExecError::OutputTooLarge);
        }
        out.extend_from_slice(&buf[..n]);
    }
}

/// `get`, with a 404 (by status code, whatever the Status `reason`) as `None`.
async fn get_or_none<K>(api: &Api<K>, name: &str) -> Result<Option<K>, kube::Error>
where
    K: Clone + serde::de::DeserializeOwned + std::fmt::Debug,
{
    match api.get(name).await {
        Ok(o) => Ok(Some(o)),
        Err(kube::Error::Api(e)) if e.code == 404 => Ok(None),
        Err(e) => Err(e),
    }
}

/// True when any `kubeclaw.io/volume-id-<n>` label of `p` equals `id`.
fn pod_has_volume(p: &Pod, id: uuid::Uuid) -> bool {
    let id = id.to_string();
    p.metadata.labels.iter().flatten().any(|(k, v)| k.starts_with(crate::jobs::VOLUME_ID_POD_LABEL_PREFIX) && *v == id)
}

fn managed_pvc_of(p: &PersistentVolumeClaim) -> crate::jobs::ManagedPvc {
    crate::jobs::ManagedPvc {
        name: p.metadata.name.clone().unwrap_or_default(),
        volume_id: p
            .metadata
            .labels
            .as_ref()
            .and_then(|l| l.get(crate::jobs::VOLUME_ID_LABEL))
            .and_then(|v| uuid::Uuid::parse_str(v).ok()),
        created: p.metadata.creation_timestamp.as_ref().map_or_else(chrono::Utc::now, |t| t.0),
        owned: p.metadata.owner_references.as_ref().is_some_and(|o| !o.is_empty()),
        deleting: p.metadata.deletion_timestamp.is_some(),
    }
}

/// A listed pod as a `WarmPod`.
fn warm_pod_of(p: &Pod) -> crate::jobs::WarmPod {
    use crate::jobs::WarmPhase;
    let phase = match p.status.as_ref().and_then(|s| s.phase.as_deref()) {
        Some("Pending") => WarmPhase::Pending,
        Some("Running") => WarmPhase::Running,
        Some("Succeeded") => WarmPhase::Succeeded,
        Some("Failed") => WarmPhase::Failed,
        _ => WarmPhase::Unknown,
    };
    crate::jobs::WarmPod {
        name: p.metadata.name.clone().unwrap_or_default(),
        warm_id: p
            .metadata
            .labels
            .as_ref()
            .and_then(|l| l.get("kubeclaw.io/warm-id"))
            .and_then(|v| uuid::Uuid::parse_str(v).ok()),
        created: p.metadata.creation_timestamp.as_ref().map_or_else(chrono::Utc::now, |t| t.0),
        phase,
        deleting: p.metadata.deletion_timestamp.is_some(),
    }
}

/// Upper bound on awaiting the attach websocket task after stdin is closed (see `attach_and_feed_stdin`).
const STDIN_DELIVERY_TIMEOUT: Duration = Duration::from_secs(30);

impl K8sJobRunner {
    pub fn new(
        client: kube::Client,
        namespace: String,
        keyring: KeyRing,
        catalog: Catalog,
        dns_ip: String,
        workspace_init_image: String,
    ) -> Self {
        K8sJobRunner {
            client,
            namespace,
            keyring,
            catalog,
            dns_ip,
            workspace_init_image,
            scratch_max_mib: crate::config::DEFAULT_TOOL_SCRATCH_MAX_MIB,
            shm_max_mib: crate::config::DEFAULT_TOOL_SHM_MAX_MIB,
            tool_output_max_bytes: crate::config::DEFAULT_TOOL_OUTPUT_MAX_BYTES,
            broker_proxy: None,
            egress: std::sync::Arc::new(crate::egress::EgressProfiles::default()),
            sandbox_ready: ReadyCache::default(),
            warm_probe: Default::default(),
            volume_probe: Default::default(),
        }
    }

    /// W4: asks the API server (a `SelfSubjectAccessReview`, which needs no RBAC of its own) whether the coordinator may
    /// `create pods/exec` in its namespace, logs the answer and caches it for `warm_available`. `main` calls this once at
    /// startup. Ws exec is a GET upgrade, so the Role also needs `get` on `pods/exec` (the `warm-sandboxes` component grants both);
    /// only `create` is probed. A timeout or API error is NOT cached (the answer stays unknown and returns false here);
    /// `warm_available` re-probes lazily.
    pub async fn probe_warm_exec(&self) -> bool {
        let answer = probe_exec_access(self.client.clone(), &self.namespace).await;
        self.warm_probe.record(answer, &self.namespace, "pods/exec");
        answer == Some(true)
    }

    /// V13: asks the API server whether the coordinator may `create persistentvolumeclaims` in its namespace, logs the answer
    /// and caches a definitive one for `volume_available`. `main` calls this once at startup when `KUBECLAW_VOLUMES` is on (with it off `volume_available` probes lazily instead).
    /// A timeout or API error is not cached (unknown, false here; `volume_available` re-probes lazily every 30 s).
    pub async fn probe_volumes(&self) -> bool {
        let answer = probe_access(self.client.clone(), &self.namespace, "persistentvolumeclaims", None).await;
        self.volume_probe.record(answer, &self.namespace, "persistentvolumeclaims");
        answer == Some(true)
    }

    /// `KUBECLAW_BROKER_PROXY_URL`'s `host:port` (`config.broker_proxy_url`); `None` = no injection.
    pub fn with_broker_proxy(mut self, authority: Option<String>) -> Self {
        self.broker_proxy = authority;
        self
    }

    /// The loaded `KUBECLAW_EGRESS_PROFILES_PATH` file (P3); `main` passes the one `Arc` it logged.
    pub fn with_egress_profiles(mut self, profiles: std::sync::Arc<crate::egress::EgressProfiles>) -> Self {
        self.egress = profiles;
        self
    }

    /// P4/P9: the profile `tool`'s Job runs under. A bound name whose registered image differs is refused here too (the
    /// tool-call gate refuses first; this is the second lock before anything is created).
    fn egress_for(&self, tool: &ToolManifestRow) -> anyhow::Result<Option<&crate::egress::Profile>> {
        // S6/S18: a sandbox row never applies a profile unless `network: profile`, which then REQUIRES a binding under
        // `sandbox:<name>`.
        let Some(key) = egress_key(tool) else { return Ok(None) };
        match self.egress.resolve(key, &tool.image) {
            crate::egress::Resolution::None if tool.sandbox.is_some() => anyhow::bail!(
                "sandbox '{}' has network: profile but no egress profile binds '{key}'",
                tool.sandbox.as_ref().map_or("", |s| s.name.as_str())
            ),
            crate::egress::Resolution::None => Ok(None),
            crate::egress::Resolution::Bound(p) => Ok(Some(p)),
            crate::egress::Resolution::ImageMismatch(p) => {
                tracing::warn!(tool = %key, profile = %p.name, "egress profile image mismatch at spawn");
                anyhow::bail!(crate::egress::mismatch_message(key, &p.name))
            }
        }
    }

    /// The operator ceiling `KUBECLAW_TOOL_SCRATCH_MAX_MIB` (spec S4); `main` passes `config.background.scratch_max_mib`.
    pub fn with_scratch_max_mib(mut self, mib: u32) -> Self {
        self.scratch_max_mib = mib;
        self
    }

    /// The operator ceiling `KUBECLAW_TOOL_SHM_MAX_MIB` (spec M7); `main` passes `config.background.shm_max_mib`.
    pub fn with_shm_max_mib(mut self, mib: u32) -> Self {
        self.shm_max_mib = mib;
        self
    }

    /// The operator ceiling `KUBECLAW_TOOL_OUTPUT_MAX_BYTES` on a foreground tool Job's log; `main` passes `config.tool_output_max_bytes`.
    pub fn with_tool_output_max_bytes(mut self, bytes: usize) -> Self {
        self.tool_output_max_bytes = bytes;
        self
    }

    /// The config-only half of starting a tool Job (catalog envs, gateway fold, reserved-env refusal, embeddings/chat
    /// URLs): every failure here is decided BEFORE anything is created. Shared by `attempt` and `start_bg`.
    fn resolved_envs(
        &self,
        tool: &ToolManifestRow,
        services: &ServiceGrant,
    ) -> anyhow::Result<BTreeMap<String, String>> {
        let mut base_url_envs =
            resolve_base_url_envs_skipping(&self.catalog, tool, &services.service_ids)?;
        // Spec §4.6: a `uses.llm` tool also gets the gateway's base URL
        // env. A missing gateway entry or a key collision fails only this
        // call, like a dangling credential.
        if tool.uses.llm {
            fold_gateway_base_url_envs(&self.catalog, &mut base_url_envs)?;
        }
        // The delegation reaches the tool by secretKeyRef under its reserved names, and the
        // embeddings URL is computed below; a catalog `base_url_envs` entry naming ANY of them
        // would emit a duplicate, ambiguous env entry. Refused outright, before any Secret.
        if let Some(reserved) = crate::jobs::RESERVED_DELEGATION_ENVS
            .iter()
            .find(|n| base_url_envs.contains_key(**n))
        {
            anyhow::bail!(
                "env var '{reserved}' is reserved for the delegation token or the gateway URL but a catalog entry's base_url_envs sets it"
            );
        }
        // A `uses.embeddings` / `uses.chat` / `uses.attachments` tool, or one declaring `background.reporting`, gets the gateway
        // base URL (computed, not folded). The labels are the declaration as the author wrote it; the first missing-entry text
        // wins, so a tool declaring both attachments and reporting reads the `uses.attachments` text, and its single URL is
        // inserted once.
        for (declared, label, env_name) in [
            (tool.uses.embeddings, "uses.embeddings", EMBEDDINGS_BASE_URL_ENV),
            (tool.uses.chat, "uses.chat", CHAT_BASE_URL_ENV),
            (tool.uses.attachments, "uses.attachments", GATEWAY_URL_ENV),
            (tool.background_reporting, "background.reporting", GATEWAY_URL_ENV),
        ] {
            if declared {
                base_url_envs.insert(
                    env_name.to_string(),
                    gateway_operation_base_url(&self.catalog, label)?,
                );
            }
        }
        // Spec 5.1: where each resolved service lives. A name set by BOTH a catalog credential and a service, or one of the
        // coordinator's reserved names, is refused before anything is created.
        for (name, url) in &services.envs {
            if base_url_envs.contains_key(name) {
                anyhow::bail!(
                    "env var '{name}' is set by both a declared credential and a resolved service"
                );
            }
            if crate::jobs::RESERVED_DELEGATION_ENVS.contains(&name.as_str()) {
                anyhow::bail!("env var '{name}' is reserved and cannot name a service");
            }
            base_url_envs.insert(name.clone(), url.clone());
        }
        Ok(base_url_envs)
    }

    #[cfg(test)]
    async fn attempt(
        &self,
        tool: &ToolManifestRow,
        inv: &ToolInvocation,
        principal: &PrincipalId,
        attachments: &[WorkspaceAttachment],
        delegation: Option<&str>,
        identity: Option<&str>,
    ) -> anyhow::Result<JobResult> {
        self.attempt_with(
            tool,
            inv,
            principal,
            attachments,
            delegation,
            identity,
            &ServiceGrant::default(),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn attempt_with(
        &self,
        tool: &ToolManifestRow,
        inv: &ToolInvocation,
        principal: &PrincipalId,
        attachments: &[WorkspaceAttachment],
        delegation: Option<&str>,
        identity: Option<&str>,
        services: &ServiceGrant,
    ) -> anyhow::Result<JobResult> {
        let job_id = inv.job_id.unwrap_or_else(uuid::Uuid::new_v4).to_string();
        let secret_name = format!("kubeclaw-tool-token-{job_id}");
        let managed = inv.mounts.iter().any(|m| m.volume_id.is_some());
        // Fix round 1 (R-G1-2): computed early and independently of
        // `build_job_spec` below, which recomputes the IDENTICAL value
        // from the same three inputs (`job_name` is pure/deterministic) --
        // purely so every `tool_job_failed` call site in this function has
        // a job identifier to log, including the two new ones below that
        // can fire before `build_job_spec` ever runs. `build_job_spec`'s
        // own `job_spec.metadata.name` extraction further down is
        // unchanged and remains the authoritative value actually sent to
        // the apiserver.
        let job_name_for_log = job_name(&tool.name, &inv.turn_id, &job_id);

        // Every config-only failure (catalog resolution, env collisions) is decided
        // BEFORE anything is created: a refusal here never leaves a token Secret.
        // Fix round 1 (R-G1-2 #1): a credential naming no matching catalog
        // entry is a per-tool catalog-consistency bug (an operator error --
        // see this function's own doc comment above) -- NOT an
        // authorization decision like `credential_ids`'s tunnel-destination
        // gate above it, which refuses minting a token at all. Nothing is
        // being refused here, just a dangling reference resolved. This is
        // the exact failure mode `docs/PROJECT-STATE.md` records (an e2e
        // fixture with an empty `credential_id` making dispatch fail with
        // "no catalog entry") -- before this fix, that killed the whole
        // turn instead of just this one tool call.
        if let Err(e) = crate::jobs::check_sandbox_row(tool, services) {
            return Ok(sandbox_refused(&job_name_for_log, tool, inv, e, crate::jobs::SANDBOX_REFUSED));
        }
        // S18: the runner enforces readiness itself (the turn layer's check is the first lock, this is the second).
        if sandbox_no_network(tool) && !self.sandbox_network_ready().await {
            tracing::error!(tool = %tool.name, "sandbox network policy missing; refusing a network: none sandbox Job");
            return Ok(sandbox_refused(&job_name_for_log, tool, inv, anyhow::anyhow!("the sandbox network policy is not ready"), crate::jobs::SANDBOX_POLICY_MISSING));
        }
        let base_url_envs = match self.resolved_envs(tool, services) {
            Ok(envs) => envs,
            Err(e) => return Ok(tool_job_failed(&job_name_for_log, tool, inv, e)),
        };
        let egress = match self.egress_for(tool) {
            Ok(p) => p,
            Err(e) if tool.sandbox.is_some() => {
                return Ok(sandbox_refused(&job_name_for_log, tool, inv, e, crate::jobs::SANDBOX_REFUSED))
            }
            Err(e) => return Ok(tool_job_failed(&job_name_for_log, tool, inv, e)),
        };

        // Mint naming exactly the manifest's declared credentials (Step 2's
        // security property) and stage it as a Secret — the volume
        // `build_job_spec` mounts read-only at the fixed token path.
        // S6: a `network: none` sandbox mints nothing and creates no Secret; whatever credentials, delegation or identity the
        // caller passed are ignored.
        let no_token = sandbox_no_network(tool);
        let (delegation, identity) = if no_token { (None, None) } else { (delegation, identity) };
        let creds: Vec<CredentialId> = if no_token {
            Vec::new()
        } else {
            credential_ids_skipping(tool, &self.catalog, &services.service_ids)
                .context("resolving tool credentials against the catalog")?
        };
        let token = if no_token {
            None
        } else {
            Some(self.keyring.mint_with_services(
                &job_id,
                &principal.0.to_string(),
                &creds,
                &token_pri(principal, services),
                &services.descriptors,
                Duration::from_secs(tool.timeout_seconds as u64 + TIMEOUT_SLACK.as_secs()),
            )?)
        };

        let secrets: Api<Secret> = Api::namespaced(self.client.clone(), &self.namespace);
        let jobs: Api<K8sJob> = Api::namespaced(self.client.clone(), &self.namespace);
        // Fix round 1 (R-G1-2 #2): constructed BEFORE the Secret `create`
        // call below, not only after a confirmed success -- this is what
        // makes a cleanup attempt happen even on the ambiguous outcome
        // where the client sees this `create` fail but the apiserver
        // actually processed it (ordinary network-level ambiguity, not
        // specific to this call). Harmless when nothing was actually
        // created: deleting a name that was never created is a 404,
        // discarded the same as every other best-effort reap here. From
        // here on, every exit path — an early `?`/`Ok(tool_job_failed(..))`
        // below, a normal return, or this whole future being dropped when
        // `run()`'s outer timeout elapses — reaps whatever was actually
        // created; `JobCleanupGuard::drop` is the only place that runs on
        // all of those, so it owns cleanup from here.
        let mut guard = JobCleanupGuard {
            jobs: jobs.clone(),
            secrets: secrets.clone(),
            // V7: with a managed mount the guard is armed with the deterministic name BEFORE any create request (an ambiguous
            // create failure must still end in a Foreground delete). A 409 on a create defuses it (below): the existing object
            // is not ours.
            job_name: managed.then(|| job_name_for_log.clone()),
            secret_name: token.is_some().then(|| secret_name.clone()),
            foreground: managed,
        };
        // Fix round 1 (R-G1-2 #2): the same apiserver Create class as
        // `jobs.create` below -- creating a Secret object is no more
        // identity/authz-scoped in its FAILURE MODE than creating a Job
        // object; both fail for the same ordinary cluster-mutation reasons
        // (quota, rate-limit, apiserver blip), not a security decision.
        // Fails only this tool call, consistently with everything from
        // here on.
        if let Some(token) = &token {
            let string_data = secret_string_data(token, delegation, identity);
            let secret_json = serde_json::json!({
                "apiVersion": "v1", "kind": "Secret",
                "metadata": { "name": secret_name, "namespace": self.namespace },
                "stringData": string_data
            });
            if let Err(e) = secrets
                .create(
                    &PostParams::default(),
                    &serde_json::from_value(secret_json)?,
                )
                .await
                .context("creating capability token Secret")
            {
                if is_conflict(&e) {
                    guard.job_name = None;
                    guard.secret_name = None;
                }
                return Ok(tool_job_failed(&job_name_for_log, tool, inv, e));
            }
        }

        let total_bytes: u64 = attachments.iter().map(|a| a.bytes.len() as u64).sum();
        let job_spec = build_job_spec_with(
            &self.namespace,
            &job_id,
            tool,
            inv,
            &secret_name,
            &base_url_envs,
            &self.dns_ip,
            &self.workspace_init_image,
            if attachments.is_empty() {
                None
            } else {
                Some(total_bytes)
            },
            delegation.is_some(),
            identity.is_some(),
            None,
            self.scratch_max_mib,
            self.shm_max_mib,
            proxy_for(&self.broker_proxy, &creds, &self.catalog),
            egress,
        )?;
        // P11: logged at spawn decision, before the Job is created.
        if let Some(p) = egress {
            tracing::info!("{}", crate::egress::spawn_line(&p.name, &tool.name, &tool.image, &job_name_for_log));
        }
        let job_name = job_spec
            .metadata
            .name
            .clone()
            .context("Job spec had no name")?;
        // Task 1: from here on, every failure is ordinary Kubernetes
        // Job/Pod orchestration mechanics with no real exit code to
        // report -- fails only this tool call (`tool_job_failed`),
        // never the whole turn, consistently with `workspace_failed`'s
        // identical treatment of the init container's own wait/attach
        // path. The Secret already exists regardless of whether this
        // `create` succeeds, so `guard` (still armed, `job_name: None`
        // if this fails) cleans it up either way.
        if let Err(e) = jobs
            .create(&PostParams::default(), &job_spec)
            .await
            .context("creating tool Job")
        {
            if is_conflict(&e) {
                // A live Job of that name belongs to an earlier call (a reused `job_id`): never delete it. The Secret was
                // created by THIS attempt (a pre-existing one would have 409'd above), so the guard still deletes it.
                guard.job_name = None;
            }
            return Ok(tool_job_failed(&job_name, tool, inv, e));
        }
        guard.job_name = Some(job_name.clone());

        self.run_and_collect(&job_name, tool, inv, attachments)
            .await
    }

    /// Waits for the Job's pod to exist and start, attaches to feed it the
    /// invocation JSON on stdin (mirroring `conformance/tool`'s Docker-pipe
    /// approach over the real cluster attach API instead), waits for the
    /// container to actually terminate so its exit code is available, then
    /// reads its output back via `pods/log`. The whole sequence runs under
    /// `run()`'s single outer timeout — a pod that never leaves `Pending`
    /// (no node, image pull stuck) times out exactly the same way a
    /// started-but-hung tool process does.
    async fn run_and_collect(
        &self,
        job_name: &str,
        tool: &ToolManifestRow,
        inv: &ToolInvocation,
        attachments: &[WorkspaceAttachment],
    ) -> anyhow::Result<JobResult> {
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);

        if !attachments.is_empty() {
            if let Some(failure) = self
                .feed_workspace(&pods, job_name, tool, inv, attachments)
                .await
            {
                return Ok(failure);
            }
        }

        // Task 1: `wait_for_pod` itself erroring (an apiserver list/watch
        // failure) is the main container's own analog of
        // `wait_for_init_container` erroring in `feed_workspace` above --
        // fails only this tool call, same as that one, instead of a bare
        // `?` ending the whole turn.
        let pod_name = match self.wait_for_pod(&pods, job_name).await {
            Ok(PodWait::Running(name)) => name,
            Ok(PodWait::InstallFailed(reason)) => return Ok(install_failed(job_name, tool, inv, &reason)),
            // Final-review finding 1: the init container was already fed
            // successfully (we're past `feed_workspace`'s own return) but
            // then exited non-zero before the main container ever
            // started -- fail fast with its real exit code/log instead
            // of letting the main-container wait below poll out the full
            // outer timeout with nothing to match.
            Ok(PodWait::InitFailedAfterFeed {
                pod_name,
                exit_code,
                reason,
            }) => {
                let log = self
                    .fetch_container_log(&pods, &pod_name, super::WORKSPACE_INIT_CONTAINER_NAME)
                    .await;
                tracing::error!(
                    job = %job_name,
                    tool = %tool.name,
                    turn_id = %inv.turn_id,
                    exit_code,
                    reason = ?reason,
                    "workspace init container exited non-zero after a successful feed"
                );
                return Ok(interpret_completion(
                    exit_code,
                    reason.as_deref(),
                    &log,
                    &log,
                ));
            }
            Err(e) => return Ok(tool_job_failed(job_name, tool, inv, e)),
        };
        // Task 1: both the invocation JSON's own (de facto infallible,
        // but typed fallible) serialization and the attach/stdin-write to
        // the MAIN container -- the direct analog of `feed_workspace`'s
        // own `attach_and_feed_stdin` call for the init container --
        // fail only this tool call rather than ending the turn.
        let payload = match stdin_document(tool, inv) {
            Ok(p) => p,
            Err(e) => return Ok(tool_job_failed(job_name, tool, inv, e)),
        };
        if let Err(e) = self
            .attach_and_feed_stdin(&pods, &pod_name, super::TOOL_CONTAINER_NAME, &payload)
            .await
        {
            return Ok(tool_job_failed(job_name, tool, inv, e));
        }
        // Task 1: polling for the main container's exit code is an
        // apiserver `get` call like any other here -- an error fails
        // only this tool call too.
        let mut exit = match self.wait_for_exit_code(&pods, &pod_name).await {
            Ok(v) => v,
            Err(e) => return Ok(tool_job_failed(job_name, tool, inv, e)),
        };
        // An exit-0 evicted pod is `Succeeded` with no reason: only the kubelet's Event records the eviction.
        if matches!(exit, PodExit::Exited { .. }) {
            let event = self.eviction_event(&pod_name).await;
            exit = with_eviction_event(exit, event);
        }
        if let PodExit::Evicted { message, .. } = &exit {
            tracing::warn!(
                job = %job_name,
                tool = %tool.name,
                turn_id = %inv.turn_id,
                message = %message,
                "the tool's pod was evicted by the kubelet (scratch overrun or node pressure)"
            );
        }
        // A failed or oversized log read fails only this tool call (never a bare `?`); an eviction keeps its message.
        match foreground_result(exit, self.read_output(&pods, &pod_name).await, self.tool_output_max_bytes) {
            Ok(r) => Ok(r),
            Err(e) => Ok(tool_job_failed(job_name, tool, inv, e)),
        }
    }

    /// R-TA4 (fix round 1): pushes this call's attachments into the
    /// workspace init container. Returns `None` on success (continue to
    /// the main container above, unchanged); `Some(JobResult::Error)` on
    /// ANY workspace-prep failure -- `wait_for_init_container` itself
    /// erroring (a "waiting" error, e.g. the apiserver list call
    /// failing), `WORKSPACE_FEED_TIMEOUT` elapsing, or
    /// `attach_and_feed_stdin` erroring outright.
    ///
    /// Before this fix, the timeout/feed-error path propagated via a
    /// bare `?`/`??`, which `run_and_collect`'s caller chain
    /// (`attempt` -> `run()` -> `execute_call`'s own `?`) turned
    /// into a TURN-ending error -- directly against A6's "fails that
    /// tool call" requirement. Returning `Ok(failure)` here instead
    /// means the caller never sees an `Err` for this step at all: the
    /// turn loop treats it as an ordinary tool result, exactly as A6
    /// requires, and unlike the pre-existing main-container
    /// attach/timeout path below `feed_workspace`'s call site
    /// (deliberately left unchanged -- a `?` there still ends the whole
    /// turn, same as before this fix). The Job is still reaped
    /// regardless of which branch returns, since `JobCleanupGuard`
    /// (`attempt`, `Drop`-based) doesn't care how `run_and_collect`
    /// resolves.
    ///
    /// The init container reaching `Terminated` is handled inline here,
    /// unchanged from before this fix: it already returns its own
    /// `JobResult::Error` (the real exit code and log tail, via
    /// `interpret_completion`) without ever propagating a bare `?`, so it
    /// already satisfied this same "fail only this call" property --
    /// this fix only had to catch the paths that didn't.
    async fn feed_workspace(
        &self,
        pods: &Api<Pod>,
        job_name: &str,
        tool: &ToolManifestRow,
        inv: &ToolInvocation,
        attachments: &[WorkspaceAttachment],
    ) -> Option<JobResult> {
        let init_wait = match self.wait_for_init_container(pods, job_name).await {
            Ok(w) => w,
            Err(e) => return Some(workspace_failed(job_name, tool, inv, e)),
        };
        let pod_name = match init_wait {
            InitWait::Terminated {
                pod_name,
                exit_code,
                reason,
            } => {
                let log = self
                    .fetch_container_log(pods, &pod_name, super::WORKSPACE_INIT_CONTAINER_NAME)
                    .await;
                tracing::error!(
                    job = %job_name,
                    tool = %tool.name,
                    turn_id = %inv.turn_id,
                    exit_code,
                    reason = ?reason,
                    "workspace init container terminated before it ever ran"
                );
                return Some(interpret_completion(
                    exit_code,
                    reason.as_deref(),
                    &log,
                    &log,
                ));
            }
            InitWait::Running(pod_name) => pod_name,
            InitWait::InstallFailed(reason) => return Some(install_failed(job_name, tool, inv, &reason)),
        };

        // Task 2 (gap/followups-g1b): borrows straight from `attachments`
        // -- no byte clone. `encode_frames` takes `&[(&str, &str, &[u8])]`
        // precisely so this collect only copies pointers/lengths, never
        // attachment bytes (which `encode_frames` itself still has to copy
        // exactly once, into its own output buffer).
        let payload = crate::workspace_frame::encode_frames(
            &attachments
                .iter()
                .map(|a| (a.sha256.as_str(), a.mime.as_str(), a.bytes.as_slice()))
                .collect::<Vec<_>>(),
        );
        let feed_err = match timeout(
            WORKSPACE_FEED_TIMEOUT,
            self.attach_and_feed_stdin(
                pods,
                &pod_name,
                super::WORKSPACE_INIT_CONTAINER_NAME,
                &payload,
            ),
        )
        .await
        {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(e),
            Err(_elapsed) => Some(anyhow::anyhow!(
                "feeding the workspace init container timed out after {WORKSPACE_FEED_TIMEOUT:?}"
            )),
        };
        if let Some(e) = feed_err {
            return Some(workspace_failed(job_name, tool, inv, e));
        }

        // A8: one line per successful materialisation -- job, tool,
        // turn, count, total bytes, sha256 list (never content).
        tracing::info!(
            job = %job_name,
            tool = %tool.name,
            turn_id = %inv.turn_id,
            count = attachments.len(),
            total_bytes = attachments.iter().map(|a| a.bytes.len()).sum::<usize>(),
            shas = ?attachments.iter().map(|a| a.sha256.clone()).collect::<Vec<_>>(),
            "materialized attachments into tool workspace"
        );
        None
    }

    /// Polls until `WORKSPACE_INIT_CONTAINER_NAME` is either Running
    /// (ready to attach-and-feed) or Terminated (A11/r2 concern 1: a
    /// bad image digest, a `CreateContainerConfigError`, or the binary
    /// crashing on startup -- fails fast here rather than leaving the
    /// outer `wait_for_pod`/outer-timeout path to eventually time the
    /// whole attempt out with no diagnosable reason).
    async fn wait_for_init_container(
        &self,
        pods: &Api<Pod>,
        job_name: &str,
    ) -> anyhow::Result<InitWait> {
        loop {
            let list = pods
                .list(&kube::api::ListParams::default().labels(&format!("job-name={job_name}")))
                .await?;
            if let Some(pod) = list.items.into_iter().next() {
                let pod_name = pod.metadata.name.clone();
                if let Some(reason) = install_failure(&pod) {
                    return Ok(InitWait::InstallFailed(reason));
                }
                if let Some((exit_code, reason)) =
                    init_container_terminated(&pod, super::WORKSPACE_INIT_CONTAINER_NAME)
                {
                    return Ok(InitWait::Terminated {
                        pod_name: pod_name.context("pod had no name")?,
                        exit_code,
                        reason,
                    });
                }
                if init_container_running(&pod, super::WORKSPACE_INIT_CONTAINER_NAME) {
                    return Ok(InitWait::Running(pod_name.context("pod had no name")?));
                }
            }
            sleep(POLL_INTERVAL).await;
        }
    }

    /// `pods/log` scoped to one named container -- a failed init
    /// container needs ITS OWN log, not whatever `LogParams::default()`
    /// happens to pick once two containers exist (`read_output` names
    /// the tool container and caps the read).
    async fn fetch_container_log(
        &self,
        pods: &Api<Pod>,
        pod_name: &str,
        container: &str,
    ) -> String {
        pods.logs(
            pod_name,
            &LogParams {
                container: Some(container.to_string()),
                ..LogParams::default()
            },
        )
        .await
        .unwrap_or_default()
    }

    /// Polls until the main "tool" container reaches `Running`, OR
    /// (final-review finding 1) the workspace init container is observed
    /// `Terminated` with a non-zero exit AFTER a successful feed --
    /// see `classify_pod_wait`, which this loop delegates every decision
    /// to, and `PodWait`'s own doc comment for why the second case needs
    /// catching here at all.
    async fn wait_for_pod(&self, pods: &Api<Pod>, job_name: &str) -> anyhow::Result<PodWait> {
        loop {
            let list = pods
                .list(&kube::api::ListParams::default().labels(&format!("job-name={job_name}")))
                .await?;
            if let Some(pod) = list.items.into_iter().next() {
                if let Some(outcome) =
                    classify_pod_wait(&pod, super::WORKSPACE_INIT_CONTAINER_NAME)?
                {
                    return Ok(outcome);
                }
            }
            sleep(POLL_INTERVAL).await;
        }
    }

    /// Feeds `bytes` to `container`'s stdin over `Api::attach` and waits until the stream has sent them all -- the
    /// only Kubernetes primitive that can write to a running
    /// container's stdin at all. `container` is explicit (A11): kube-rs
    /// (`AttachParams.container`) only auto-resolves when there is
    /// exactly ONE entry in `pod.spec.containers` -- it never looks at
    /// `initContainers` -- so a pod now carrying both the main "tool"
    /// container and (when attachments exist) the init container needs
    /// this named explicitly for either. Does not read the attach
    /// stream's own stdout/stderr back; see `read_output`'s doc
    /// comment for why.
    async fn attach_and_feed_stdin(
        &self,
        pods: &Api<Pod>,
        pod_name: &str,
        container: &str,
        bytes: &[u8],
    ) -> anyhow::Result<()> {
        let mut attached = pods
            .attach(
                pod_name,
                &AttachParams::default().container(container).stdin(true),
            )
            .await
            .with_context(|| format!("attaching to container '{container}'"))?;

        let mut stdin = attached
            .stdin()
            .with_context(|| format!("no stdin writer for container '{container}'"))?;
        stdin
            .write_all(bytes)
            .await
            .with_context(|| format!("writing to container '{container}' stdin"))?;
        // `write_all` returning means the bytes are BUFFERED (kube pipes stdin through a 1 KiB in-memory duplex
        // into a websocket task), not DELIVERED. Shutting the writer sends EOF to that task, which flushes the
        // remaining frames and then sends the websocket close; the tool contract expects exactly one JSON
        // object on stdin, so EOF is also the end-of-input signal.
        stdin
            .shutdown()
            .await
            .with_context(|| format!("closing container '{container}' stdin"))?;
        drop(stdin);
        // Without awaiting the task, an attach stream that dies mid-delivery (an apiserver restart) leaves the
        // tool a truncated invocation and this call reports success. The task ends right after sending the
        // close frame, so on success this returns promptly; a stream error surfaces here as `Err`.
        // Residual: v4 attach has no kubelet ack, so a death AFTER the close frame is sent is undetectable.
        match timeout(STDIN_DELIVERY_TIMEOUT, attached.join()).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(anyhow::Error::new(e).context(format!(
                "delivering stdin to container '{container}': the attach stream ended before all of the input was sent"
            ))),
            Err(_) => anyhow::bail!(
                "delivering stdin to container '{container}': the attach stream did not finish sending within {}s",
                STDIN_DELIVERY_TIMEOUT.as_secs()
            ),
        }
    }

    /// Reads the tool's output back via `pods/log` (Task 10 fix, found by
    /// actually running this against a live cluster) instead of draining
    /// the attach stream's own stdout/stderr handles the way this function
    /// originally did: `tool-http-get` is a single HTTP round trip, fast
    /// enough that the container can write its output and exit before
    /// `Api::attach`'s websocket handshake even finishes — at which point
    /// there is no "live" stream left for that connection to capture, and
    /// every invocation silently came back as an empty result.
    /// `e2e/tests/egress.rs`'s own `job_logs` already reads output this
    /// same way, for the same reason (its `feed_stdin` discards the attach
    /// stream's stdout/stderr entirely). `pods/log` has no separate
    /// stdout/stderr channels — the container runtime interleaves them
    /// into one log — so `run_and_collect` passes this same text as both
    /// of `interpret_completion`'s parameters: the JSON result the tool
    /// contract requires on success, or its diagnostic output on failure.
    async fn read_output(&self, pods: &Api<Pod>, pod_name: &str) -> Result<String, kube::Error> {
        pods.logs(
            pod_name,
            &LogParams {
                container: Some(super::TOOL_CONTAINER_NAME.to_string()),
                limit_bytes: Some(self.tool_output_max_bytes as i64 + 1), // +1: detects "more than the cap"
                ..LogParams::default()
            },
        )
        .await
    }

    /// Returns how the tool container's pod ended (`wait_for_pod_exit`): a terminated container with Kubernetes' own
    /// termination `reason`, or a kubelet eviction.
    async fn wait_for_exit_code(&self, pods: &Api<Pod>, pod_name: &str) -> anyhow::Result<PodExit> {
        wait_for_pod_exit(|| pods.get(pod_name), POLL_INTERVAL, EVICTION_SETTLE).await
    }

    /// The kubelet's `Evicted` Event message for the pod, if any. A list error is logged and reads as "no event": the
    /// eviction detection then falls back to the pod status (a coordinator upgraded before its RBAC must not fail tool calls).
    async fn eviction_event(&self, pod_name: &str) -> Option<String> {
        let events: Api<Event> = Api::namespaced(self.client.clone(), &self.namespace);
        let lp = ListParams::default().fields(&format!("involvedObject.name={pod_name},reason=Evicted"));
        match events.list(&lp).await {
            Ok(list) => eviction_event_message(&list.items, pod_name),
            Err(e) => {
                tracing::warn!(
                    pod = %pod_name,
                    error = %e,
                    "could not read the pod's events; eviction detection falls back to the pod status"
                );
                None
            }
        }
    }
}

impl K8sJobRunner {
    #[allow(clippy::too_many_arguments)]
    async fn run_inner(
        &self,
        tool: &ToolManifestRow,
        inv: &ToolInvocation,
        principal: &PrincipalId,
        attachments: &[WorkspaceAttachment],
        delegation: Option<&str>,
        identity: Option<&str>,
        services: &ServiceGrant,
    ) -> anyhow::Result<JobResult> {
        // V7: the caller needs the Job's name to run the release barrier, so a managed mount without a `job_id` is refused
        // before anything is created.
        if inv.mounts.iter().any(|m| m.volume_id.is_some()) && inv.job_id.is_none() {
            return Ok(tool_job_failed(
                &job_name(&tool.name, &inv.turn_id, "none"),
                tool,
                inv,
                anyhow::anyhow!("a call with managed volume mounts must carry a job_id"),
            ));
        }
        let overall = timeout(
            Duration::from_secs(tool.timeout_seconds as u64) + TIMEOUT_SLACK,
            self.attempt_with(
                tool,
                inv,
                principal,
                attachments,
                delegation,
                identity,
                services,
            ),
        )
        .await;
        match overall {
            Ok(inner) => inner,
            Err(_) => Ok(JobResult::Timeout),
        }
    }

    async fn start_bg(&self, req: &BackgroundStart) -> anyhow::Result<StartOutcome> {
        let (tool, inv) = (&req.tool, &req.inv);
        let task_id = req.task.0.to_string();
        let name = bg_job_name(req.task);
        let secret_name = bg_secret_name(req.task);
        let fail = |e: anyhow::Error| -> anyhow::Result<StartOutcome> {
            Ok(StartOutcome::Failed(tool_job_failed(&name, tool, inv, e)))
        };
        if let Err(e) = crate::jobs::check_sandbox_row(tool, &req.services) {
            return Ok(StartOutcome::Failed(sandbox_refused(&name, tool, inv, e, crate::jobs::SANDBOX_REFUSED)));
        }
        if sandbox_no_network(tool) && !self.sandbox_network_ready().await {
            tracing::error!(tool = %tool.name, "sandbox network policy missing; refusing a network: none sandbox Job");
            return Ok(StartOutcome::Failed(sandbox_refused(
                &name,
                tool,
                inv,
                anyhow::anyhow!("the sandbox network policy is not ready"),
                crate::jobs::SANDBOX_POLICY_MISSING,
            )));
        }
        let base_url_envs = match self.resolved_envs(tool, &req.services) {
            Ok(e) => e,
            Err(e) => return fail(e),
        };
        let egress = match self.egress_for(tool) {
            Ok(p) => p,
            Err(e) if tool.sandbox.is_some() => {
                return Ok(StartOutcome::Failed(sandbox_refused(&name, tool, inv, e, crate::jobs::SANDBOX_REFUSED)))
            }
            Err(e) => return fail(e),
        };
        // S6: never reached by a sandbox in practice (a sandbox call is never a background Job), but a `none` row mints nothing.
        let no_token = sandbox_no_network(tool);
        let creds = if no_token {
            Vec::new()
        } else {
            match credential_ids_skipping(tool, &self.catalog, &req.services.service_ids) {
                Ok(c) => c,
                Err(e) => return fail(e),
            }
        };
        // The token lives deadline + 60 s (the pod's own `activeDeadlineSeconds` is the kill switch if the coordinator
        // is down); only its service descriptors are capped (`svc_exp`, 15 min), so catalog credentials keep working.
        let token = if no_token {
            None
        } else {
            match self.keyring.mint_with_services(
                &task_id,
                &req.principal.0.to_string(),
                &creds,
                &token_pri(&req.principal, &req.services),
                &req.services.descriptors,
                background_token_ttl(req.deadline_seconds),
            ) {
                Ok(t) => Some(t),
                Err(e) => return fail(e),
            }
        };
        let total_bytes: u64 = req.attachments.iter().map(|a| a.bytes.len() as u64).sum();
        let bg = BackgroundSpec {
            task_id: task_id.clone(),
            deadline_seconds: req.deadline_seconds,
        };
        let job_spec = match build_job_spec_with(
            &self.namespace,
            &task_id,
            tool,
            inv,
            &secret_name,
            &base_url_envs,
            &self.dns_ip,
            &self.workspace_init_image,
            if req.attachments.is_empty() {
                None
            } else {
                Some(total_bytes)
            },
            req.delegation.is_some(),
            req.identity.is_some(),
            Some(&bg),
            self.scratch_max_mib,
            self.shm_max_mib,
            proxy_for(&self.broker_proxy, &creds, &self.catalog),
            egress,
        ) {
            Ok(j) => j,
            Err(e) => return fail(e),
        };
        // P11: logged at spawn decision, before the Job is created.
        if let Some(p) = egress {
            tracing::info!("{}", crate::egress::spawn_line(&p.name, &tool.name, &tool.image, &name));
        }
        let jobs: Api<K8sJob> = Api::namespaced(self.client.clone(), &self.namespace);
        let secrets: Api<Secret> = Api::namespaced(self.client.clone(), &self.namespace);
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        // The Job FIRST: the Secret needs its uid for the ownerReference. The pod waits in ContainerCreating until the
        // Secret exists. NO JobCleanupGuard: a coordinator shutdown must not kill in-flight Jobs (D6). A refusal here
        // (P6: e.g. a tool name that is not a valid label value, 422) is a failed start, never an Err.
        let created = match jobs
            .create(&PostParams::default(), &job_spec)
            .await
            .context("creating background tool Job")
        {
            Ok(j) => j,
            Err(e) => return fail(e),
        };
        let Some(uid) = created.metadata.uid.clone() else {
            return fail(anyhow::anyhow!("the created Job has no uid"));
        };
        if let Some(token) = &token {
            let string_data =
                secret_string_data(token, req.delegation.as_deref(), req.identity.as_deref());
            let secret: Secret = match serde_json::from_value(bg_secret_json(
                &self.namespace,
                &secret_name,
                &name,
                &uid,
                string_data,
            )) {
                Ok(s) => s,
                Err(e) => return fail(e.into()),
            };
            if let Err(e) = secrets
                .create(&PostParams::default(), &secret)
                .await
                .context("creating background token Secret")
            {
                return fail(e); // the Job is left for the reaper (the row goes failed)
            }
        }
        if !req.attachments.is_empty() {
            if let Some(failure) = self
                .feed_workspace(&pods, &name, tool, inv, &req.attachments)
                .await
            {
                return Ok(StartOutcome::Failed(failure));
            }
        }
        let pod_name = match self.wait_for_pod(&pods, &name).await {
            Ok(PodWait::Running(p)) => p,
            Ok(PodWait::InstallFailed(reason)) => {
                return Ok(StartOutcome::Failed(install_failed(&name, tool, inv, &reason)));
            }
            Ok(PodWait::InitFailedAfterFeed {
                pod_name,
                exit_code,
                reason,
            }) => {
                let log = self
                    .fetch_container_log(&pods, &pod_name, super::WORKSPACE_INIT_CONTAINER_NAME)
                    .await;
                return Ok(StartOutcome::Failed(interpret_completion(
                    exit_code,
                    reason.as_deref(),
                    &log,
                    &log,
                )));
            }
            Err(e) => return fail(e),
        };
        let payload = match stdin_document(tool, inv) {
            Ok(p) => p,
            Err(e) => return fail(e),
        };
        if let Err(e) = self
            .attach_and_feed_stdin(&pods, &pod_name, super::TOOL_CONTAINER_NAME, &payload)
            .await
        {
            return fail(e);
        }
        // ONLY after the stdin write (mutation 21): a crash before this PATCH fails a Job that may already have run
        // (the safe direction, risk 198).
        if let Err(e) = self.mark_fed(&name).await {
            return fail(e);
        }
        Ok(StartOutcome::Fed)
    }

    async fn mark_fed(&self, job_name: &str) -> anyhow::Result<()> {
        let jobs: Api<K8sJob> = Api::namespaced(self.client.clone(), &self.namespace);
        let patch = serde_json::json!({"metadata": {"annotations": {FED_ANNOTATION: "true"}}});
        jobs.patch(job_name, &PatchParams::default(), &Patch::Merge(&patch))
            .await
            .context("marking the Job fed")?;
        Ok(())
    }

    async fn pods_of(&self, job_name: &str) -> anyhow::Result<Vec<Pod>> {
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        Ok(pods
            .list(&kube::api::ListParams::default().labels(&format!("job-name={job_name}")))
            .await?
            .items)
    }
}

#[async_trait]
impl JobRunner for K8sJobRunner {
    fn egress_gate(&self, tool: &ToolManifestRow) -> crate::egress::EgressGate {
        egress_gate_of(&self.egress, tool)
    }

    async fn warm_start(&self, spec: &crate::jobs::WarmPodSpec) -> anyhow::Result<()> {
        let tool = &spec.tool;
        // The runner's own locks, as for a per-call sandbox Job.
        crate::jobs::check_sandbox_row(tool, &ServiceGrant::default())?;
        if sandbox_no_network(tool) && !self.sandbox_network_ready().await {
            anyhow::bail!("the sandbox network policy is not ready");
        }
        let egress = self.egress_for(tool)?;
        let pod = build_warm_pod(
            &self.namespace,
            spec,
            &self.dns_ip,
            &self.workspace_init_image,
            self.scratch_max_mib,
            self.shm_max_mib,
            egress,
        )?;
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        match timeout(WARM_CREATE_TIMEOUT, pods.create(&PostParams::default(), &pod)).await {
            Ok(r) => r.map(|_| ()).context("creating the warm sandbox pod"),
            Err(_) => anyhow::bail!("creating the warm sandbox pod timed out after {}s", WARM_CREATE_TIMEOUT.as_secs()),
        }
    }

    async fn warm_wait_running(&self, pod: &str, wait: Duration) -> anyhow::Result<()> {
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        let poll = async {
            let (mut delay, mut errors) = (POLL_INTERVAL, 0u32);
            loop {
                match pods.get(pod).await {
                    Ok(p) => {
                        errors = 0;
                        if p.metadata.deletion_timestamp.is_some() {
                            anyhow::bail!("the warm sandbox pod is being deleted");
                        }
                        match p.status.as_ref().and_then(|s| s.phase.as_deref()) {
                            Some("Running") => return Ok(()),
                            Some(ph @ ("Failed" | "Succeeded")) => anyhow::bail!("the warm sandbox pod ended before it was running ({ph})"),
                            _ => {}
                        }
                    }
                    // A missing pod is fatal; up to 3 consecutive other errors are tolerated.
                    Err(kube::Error::Api(e)) if e.code == 404 => anyhow::bail!("the warm sandbox pod does not exist"),
                    Err(e) => {
                        errors += 1;
                        if errors > 3 {
                            return Err(anyhow::Error::new(e).context("reading the warm sandbox pod"));
                        }
                    }
                }
                sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(2));
            }
        };
        match timeout(wait, poll).await {
            Ok(r) => r,
            Err(_) => anyhow::bail!("the warm sandbox pod was not running within {}s", wait.as_secs()),
        }
    }

    /// On an error or timeout the remote executor is NOT killed: it stops by its own `timeout_ms` (and W11 stops the
    /// row). With stderr off, only the kube status message is available to explain a failure.
    async fn warm_exec(
        &self,
        pod: &str,
        spec: Vec<u8>,
        deadline: Duration,
        cap: usize,
    ) -> Result<Vec<u8>, crate::jobs::WarmExecError> {
        use crate::jobs::WarmExecError as E;
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        let call = async {
            let ap = AttachParams::default()
                .container(super::TOOL_CONTAINER_NAME)
                .stdin(true)
                .stdout(true)
                .stderr(false)
                .tty(false);
            let mut attached = pods
                .exec(pod, [format!("{EXEC_MOUNT_PATH}/exec"), "line".to_string()], &ap)
                .await
                .map_err(|e| E::Connection(anyhow::Error::new(e).context("opening pods/exec")))?;
            let mut stdin = attached.stdin().ok_or_else(|| E::Connection(anyhow::anyhow!("no stdin writer")))?;
            let line = warm_exec_line(&spec).map_err(E::Connection)?;
            let stdout = attached.stdout().ok_or_else(|| E::Connection(anyhow::anyhow!("no stdout reader")))?;
            let status = attached.take_status().ok_or_else(|| E::Connection(anyhow::anyhow!("no status channel")))?;
            // Write and read concurrently: a program that answers before it has read everything must not stall on a full pipe.
            // stdin is deliberately NOT shut down or dropped: kube-client ends its message loop (closing the whole
            // websocket, so stdout and the status are never read) on stdin EOF. The executor's `line` form reads
            // up to the newline and does not wait for EOF; the writer lives until the status arrives (`stdin` is
            // dropped only when this block ends).
            let write = async {
                stdin.write_all(&line).await?;
                stdin.flush().await?;
                Ok::<(), std::io::Error>(())
            };
            let read = read_capped(stdout, cap);
            let (w, out) = tokio::join!(write, read);
            let out = match out {
                Err(E::OutputTooLarge) => {
                    attached.abort();
                    return Err(E::OutputTooLarge);
                }
                other => other?,
            };
            // The status is awaited (within the deadline) before a write error is reported: when the executor refused
            // or died, the kube status message says why, and it is more useful than "broken pipe".
            let st = status.await;
            match st {
                Some(st) if st.status.as_deref() == Some("Success") => {}
                Some(st) => return Err(E::Status(st.message.unwrap_or_else(|| st.reason.unwrap_or_default()))),
                None if w.is_ok() => return Err(E::Status("no exec status was reported".into())),
                None => {}
            }
            w.map_err(|e| E::Connection(anyhow::Error::new(e).context("writing the spec to stdin")))?;
            Ok(out)
        };
        match timeout(deadline, call).await {
            Ok(r) => r,
            Err(_) => Err(E::Deadline),
        }
    }

    async fn warm_delete(&self, pod: &str) -> anyhow::Result<()> {
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        let dp = DeleteParams { grace_period_seconds: Some(5), ..DeleteParams::default() };
        match pods.delete(pod, &dp).await {
            Ok(_) => Ok(()),
            Err(kube::Error::Api(e)) if e.code == 404 => Ok(()),
            Err(e) => Err(anyhow::Error::new(e).context("deleting the warm sandbox pod")),
        }
    }

    async fn warm_pod_exists(&self, pod: &str) -> anyhow::Result<bool> {
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        match pods.get_opt(pod).await {
            Ok(p) => Ok(p.is_some()),
            Err(e) => Err(anyhow::Error::new(e).context("reading the warm sandbox pod")),
        }
    }

    async fn warm_pods(&self) -> anyhow::Result<Vec<crate::jobs::WarmPod>> {
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        let list = pods
            .list(&ListParams::default().labels(crate::jobs::WARM_POD_SELECTOR))
            .await
            .context("listing warm sandbox pods")?;
        Ok(list.items.iter().map(warm_pod_of).collect())
    }

    fn warm_available(&self) -> bool {
        self.warm_probe.available(&self.client, &self.namespace, "pods", Some("exec"))
    }

    async fn volume_create(&self, spec: &crate::jobs::VolumeSpec) -> anyhow::Result<()> {
        use crate::jobs::{VOLUME_CLASS_LABEL, VOLUME_ID_LABEL, VOLUME_LABEL};
        anyhow::ensure!(
            spec.pvc_name == crate::jobs::volume_pvc_name(spec.volume_id),
            "the PVC name '{}' does not match volume id {}",
            spec.pvc_name,
            spec.volume_id
        );
        let mut pvc_spec = serde_json::json!({
            "accessModes": ["ReadWriteOnce"],
            "resources": { "requests": { "storage": format!("{}Mi", spec.size_mib) } }
        });
        if let Some(sc) = &spec.storage_class {
            pvc_spec["storageClassName"] = serde_json::json!(sc);
        }
        let pvc: PersistentVolumeClaim = serde_json::from_value(serde_json::json!({
            "apiVersion": "v1",
            "kind": "PersistentVolumeClaim",
            "metadata": {
                "name": spec.pvc_name,
                "namespace": self.namespace,
                "labels": {
                    VOLUME_LABEL: "true",
                    VOLUME_ID_LABEL: spec.volume_id.to_string(),
                    VOLUME_CLASS_LABEL: spec.class,
                }
            },
            "spec": pvc_spec
        }))
        .context("building the PVC")?;
        let api: Api<PersistentVolumeClaim> = Api::namespaced(self.client.clone(), &self.namespace);
        match timeout(SANDBOX_GET_TIMEOUT, api.create(&PostParams::default(), &pvc)).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(kube::Error::Api(e))) if e.code == 409 => {
                // Adopt only our own PVC (a crash between PVC create and the row update, or a retry).
                let existing = timeout(SANDBOX_GET_TIMEOUT, get_or_none(&api, &spec.pvc_name))
                    .await
                    .map_err(|_| anyhow::anyhow!("reading the existing PVC timed out"))?
                    .context("reading the existing PVC")?;
                let id = spec.volume_id.to_string();
                match existing {
                    Some(p) if p.metadata.deletion_timestamp.is_some() => {
                        anyhow::bail!("the PVC '{}' is terminating; retry", spec.pvc_name)
                    }
                    Some(p) if p.metadata.labels.as_ref().and_then(|l| l.get(VOLUME_ID_LABEL)).map(String::as_str) == Some(id.as_str()) => Ok(()),
                    Some(_) => anyhow::bail!("a PVC named '{}' exists and belongs to another volume", spec.pvc_name),
                    // Deleted between the create and the get: let the caller retry.
                    None => anyhow::bail!("the PVC '{}' vanished while being adopted; retry", spec.pvc_name),
                }
            }
            Ok(Err(e)) => Err(anyhow::Error::new(e).context("creating the PVC")),
            Err(_) => anyhow::bail!("creating the PVC timed out after {}s", SANDBOX_GET_TIMEOUT.as_secs()),
        }
    }

    async fn volume_delete(&self, name: &str) -> anyhow::Result<()> {
        // Refuse a foreign name before any API call.
        anyhow::ensure!(
            crate::jobs::is_managed_pvc_name(name),
            "refusing to delete '{name}': not a managed volume name"
        );
        let api: Api<PersistentVolumeClaim> = Api::namespaced(self.client.clone(), &self.namespace);
        let existing = timeout(SANDBOX_GET_TIMEOUT, get_or_none(&api, name))
            .await
            .map_err(|_| anyhow::anyhow!("reading the PVC timed out"))?
            .context("reading the PVC")?;
        let Some(pvc) = existing else { return Ok(()) };
        let labels = pvc.metadata.labels.clone().unwrap_or_default();
        crate::jobs::check_managed_pvc(name, &labels)?;
        // Only the object we just checked (a same-named PVC created after the GET is another one).
        let params = DeleteParams {
            preconditions: pvc.metadata.uid.clone().map(|uid| kube::api::Preconditions { uid: Some(uid), resource_version: None }),
            ..DeleteParams::default()
        };
        match timeout(SANDBOX_GET_TIMEOUT, api.delete(name, &params)).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(kube::Error::Api(e))) if e.code == 404 => Ok(()),
            Ok(Err(e)) => Err(anyhow::Error::new(e).context("deleting the PVC")),
            Err(_) => anyhow::bail!("deleting the PVC timed out after {}s", SANDBOX_GET_TIMEOUT.as_secs()),
        }
    }

    async fn volume_exists(&self, name: &str) -> anyhow::Result<bool> {
        let api: Api<PersistentVolumeClaim> = Api::namespaced(self.client.clone(), &self.namespace);
        let r = timeout(SANDBOX_GET_TIMEOUT, get_or_none(&api, name))
            .await
            .map_err(|_| anyhow::anyhow!("reading the PVC timed out"))?
            .context("reading the PVC")?;
        Ok(r.is_some())
    }

    async fn volumes(&self) -> anyhow::Result<Vec<crate::jobs::ManagedPvc>> {
        let api: Api<PersistentVolumeClaim> = Api::namespaced(self.client.clone(), &self.namespace);
        let list = timeout(SANDBOX_GET_TIMEOUT, api.list(&ListParams::default().labels("kubeclaw.io/volume=true")))
            .await
            .map_err(|_| anyhow::anyhow!("listing PVCs timed out"))?
            .context("listing managed PVCs")?;
        Ok(list.items.iter().map(managed_pvc_of).collect())
    }

    async fn volume_claim_info(&self, name: &str) -> anyhow::Result<Option<crate::jobs::ClaimInfo>> {
        let api: Api<PersistentVolumeClaim> = Api::namespaced(self.client.clone(), &self.namespace);
        let r = timeout(SANDBOX_GET_TIMEOUT, get_or_none(&api, name))
            .await
            .map_err(|_| anyhow::anyhow!("reading the PVC timed out"))?
            .context("reading the PVC")?;
        Ok(r.map(|p| crate::jobs::ClaimInfo {
            access_modes: p.spec.and_then(|s| s.access_modes).unwrap_or_default(),
            labels: p.metadata.labels.unwrap_or_default(),
        }))
    }

    async fn pods_with_volume(&self, id: uuid::Uuid) -> anyhow::Result<usize> {
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        let list = timeout(SANDBOX_GET_TIMEOUT, pods.list(&ListParams::default().labels("kubeclaw.io/volumes=true")))
            .await
            .map_err(|_| anyhow::anyhow!("listing pods timed out"))?
            .context("listing pods with managed volumes")?;
        Ok(list.items.iter().filter(|p| pod_has_volume(p, id)).count())
    }

    async fn volume_release_barrier(&self, job_name: &str, ids: &[uuid::Uuid], wait: Duration) -> anyhow::Result<bool> {
        let jobs: Api<K8sJob> = Api::namespaced(self.client.clone(), &self.namespace);
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        let deadline = tokio::time::Instant::now() + wait;
        // Every call is bounded by 5 s and by what remains of the deadline.
        let bound = || SANDBOX_GET_TIMEOUT.min(deadline.saturating_duration_since(tokio::time::Instant::now())).max(Duration::from_millis(1));
        // Idempotent: the call's cleanup guard issues the same delete, and a 404 is fine.
        let delete = || async {
            match timeout(bound(), jobs.delete(job_name, &foreground_delete_params())).await {
                Ok(Ok(_)) => {}
                Ok(Err(kube::Error::Api(e))) if e.code == 404 => {}
                Ok(Err(e)) => tracing::warn!(error = %e, job = job_name, "release barrier: deleting the Job failed; retrying"),
                Err(_) => tracing::warn!(job = job_name, "release barrier: deleting the Job timed out; retrying"),
            }
        };
        delete().await;
        // "Clear" must be seen twice, at least one poll interval apart: a Job create that was in flight when the delete landed
        // could still appear after the first clear reading.
        let mut clear_since: Option<tokio::time::Instant> = None;
        loop {
            // A failed or timed-out read is "not clear yet", never "clear".
            let mut clear = false;
            match timeout(bound(), get_or_none(&jobs, job_name)).await {
                Ok(Ok(None)) => {
                    // One list for all ids.
                    if let Ok(Ok(list)) = timeout(bound(), pods.list(&ListParams::default().labels("kubeclaw.io/volumes=true"))).await {
                        clear = !list.items.iter().any(|p| ids.iter().any(|id| pod_has_volume(p, *id)));
                    }
                }
                // Still there and nobody is deleting it (the first delete failed): ask again.
                Ok(Ok(Some(j))) if j.metadata.deletion_timestamp.is_none() => delete().await,
                Ok(Ok(Some(_))) | Ok(Err(_)) | Err(_) => {}
            }
            if !clear {
                clear_since = None;
            } else {
                match clear_since {
                    Some(t) if t.elapsed() >= POLL_INTERVAL => return Ok(true),
                    Some(_) => {}
                    None => clear_since = Some(tokio::time::Instant::now()),
                }
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return Ok(false);
            }
            sleep(POLL_INTERVAL.min(left)).await;
        }
    }

    fn volume_available(&self) -> bool {
        self.volume_probe.available(&self.client, &self.namespace, "persistentvolumeclaims", None)
    }

    async fn sandbox_network_ready(&self) -> bool {
        self.sandbox_network_state().await == super::NetworkState::Ready
    }

    async fn sandbox_network_state(&self) -> super::NetworkState {
        let now = std::time::Instant::now();
        self.sandbox_ready
            .get_state(now, std::time::Instant::now, || async {
                let api: Api<NetworkPolicy> = Api::namespaced(self.client.clone(), &self.namespace);
                match timeout(SANDBOX_GET_TIMEOUT, api.get_opt(SANDBOX_DENY_POLICY)).await {
                    Ok(r) => r.map(|p| p.is_some()).map_err(|e| e.to_string()),
                    Err(_) => Err(format!("timed out after {SANDBOX_GET_TIMEOUT:?}")),
                }
            })
            .await
    }

    async fn run(
        &self,
        tool: &ToolManifestRow,
        inv: &ToolInvocation,
        principal: &PrincipalId,
        attachments: &[WorkspaceAttachment],
        delegation: Option<&str>,
        identity: Option<&str>,
    ) -> anyhow::Result<JobResult> {
        self.run_inner(
            tool,
            inv,
            principal,
            attachments,
            delegation,
            identity,
            &ServiceGrant::default(),
        )
        .await
    }

    async fn run_with_services(
        &self,
        tool: &ToolManifestRow,
        inv: &ToolInvocation,
        principal: &PrincipalId,
        attachments: &[WorkspaceAttachment],
        delegation: Option<&str>,
        identity: Option<&str>,
        services: &ServiceGrant,
    ) -> anyhow::Result<JobResult> {
        self.run_inner(
            tool,
            inv,
            principal,
            attachments,
            delegation,
            identity,
            services,
        )
        .await
    }

    async fn start_background(&self, req: &BackgroundStart) -> anyhow::Result<StartOutcome> {
        self.start_bg(req).await
    }

    async fn observe_background(&self, task: TaskId) -> anyhow::Result<BgObservation> {
        let name = bg_job_name(task);
        let jobs: Api<K8sJob> = Api::namespaced(self.client.clone(), &self.namespace);
        let job = match jobs.get(&name).await {
            Ok(j) => Some(j),
            Err(kube::Error::Api(e)) if e.code == 404 => None,
            Err(e) => return Err(anyhow::Error::new(e).context("reading the background Job")), // never a state
        };
        let pods = if job.is_some() {
            self.pods_of(&name).await?
        } else {
            Vec::new()
        };
        let mut obs = classify_background(job.as_ref(), &pods);
        let mut evicted = (obs == BgObservation::PodLost)
            .then(|| pods.first().and_then(pod_evicted))
            .flatten();
        // An exit-0 evicted pod is `Succeeded` with no reason: only the kubelet's Event records the eviction.
        if matches!(obs, BgObservation::Finished { .. }) {
            if let Some(pod_name) = pods.first().and_then(|p| p.metadata.name.as_deref()) {
                let event = self.eviction_event(pod_name).await;
                obs = finished_but_evicted(obs, event.as_deref());
                evicted = event;
            }
        }
        if let Some(message) = evicted {
            tracing::warn!(
                job = %name,
                message = %message,
                "the background tool's pod was evicted by the kubelet (scratch overrun or node pressure)"
            );
        }
        Ok(obs)
    }

    async fn collect_background(&self, task: TaskId) -> anyhow::Result<JobResult> {
        let name = bg_job_name(task);
        let pods = self.pods_of(&name).await?;
        let Some(pod) = pods.first() else {
            return Ok(JobResult::Error {
                exit_code: 1,
                stderr_tail: crate::task::background_text::TOOL_COULD_NOT_BE_RUN.to_string(),
            });
        };
        // A racing observation (the container has not terminated yet): an error, so the caller retries.
        let MainState::Terminated { exit_code, reason } = main_state(pod) else {
            anyhow::bail!("the background Job's main container has not terminated");
        };
        let pod_name = pod.metadata.name.clone().context("pod had no name")?;
        let api: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        let read = api
            .logs(
                &pod_name,
                &LogParams {
                    container: Some(super::TOOL_CONTAINER_NAME.to_string()),
                    limit_bytes: Some(BACKGROUND_LOG_LIMIT_BYTES as i64 + 1), // +1: detects "more than the cap"
                    ..LogParams::default()
                },
            )
            .await;
        // Unlike the foreground path, an oversized or unreadable log wins over an OOM kill here (pinned behaviour).
        log_read_to_result(exit_code, reason.as_deref(), read, BACKGROUND_LOG_LIMIT_BYTES)
    }

    async fn delete_background(&self, task: TaskId) -> anyhow::Result<DeleteOutcome> {
        let jobs: Api<K8sJob> = Api::namespaced(self.client.clone(), &self.namespace);
        let params = DeleteParams {
            propagation_policy: Some(PropagationPolicy::Background),
            ..DeleteParams::default()
        };
        match jobs.delete(&bg_job_name(task), &params).await {
            Ok(_) => Ok(DeleteOutcome::Deleted),
            Err(kube::Error::Api(e)) if e.code == 404 => Ok(DeleteOutcome::NotFound),
            Err(e) => Err(anyhow::Error::new(e).context("deleting the background Job")),
        }
    }
}

#[cfg(test)]
mod spec_tests {
    use super::*;
    use crate::jobs::ToolInvocation;
    use std::collections::BTreeMap;

    fn tool() -> ToolManifestRow {
        ToolManifestRow {
            sandbox: None,
            volumes: Vec::new(),
        requires_approval: false,
        parallel_safe: false,
        user_services: false,
            uses: Default::default(),
            name: "http_get".to_string(),
            image: "example.com/tool-http-get@sha256:1111111111111111111111111111111111111111111111111111111111111111".to_string(),
            description: "fetches a URL".to_string(),
            args_json_schema: serde_json::json!({}),
            credentials: vec!["web".to_string()],
            resources: serde_json::json!({}),
            timeout_seconds: 30,
            needs_workspace: false,
            identity_claims: None,
            background_deadline_seconds: None,
            background_reporting: false,
            scratch_mib: None,
            run_as: None,
            shm_mib: None,
            exec: None,
        }
    }

    fn invocation() -> ToolInvocation {
        ToolInvocation {
            exec_spec: None,
            mounts: Vec::new(),
            job_id: None,
            tool: "http_get".to_string(),
            arguments: serde_json::json!({ "path": "/status" }),
            turn_id: "turn-00000001".to_string(),
            workspace: "/workspace".to_string(),
        }
    }

    fn as_json(job: &k8s_openapi::api::batch::v1::Job) -> serde_json::Value {
        serde_json::to_value(job).expect("Job must serialize")
    }

    fn spec_json(
        tool: &ToolManifestRow,
        envs: &BTreeMap<String, String>,
        delegation_mounted: bool,
        identity_mounted: bool,
    ) -> serde_json::Value {
        let inv = ToolInvocation {
            exec_spec: None,
            mounts: Vec::new(),
            job_id: None,
            tool: tool.name.clone(),
            arguments: serde_json::json!({}),
            turn_id: "turn-1".into(),
            workspace: "/workspace/turn-1".into(),
        };
        let job = build_job_spec(
            "ns",
            "job-1",
            tool,
            &inv,
            "kubeclaw-tool-token-job-1",
            envs,
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            delegation_mounted,
            identity_mounted,
        )
        .unwrap();
        serde_json::to_value(job).unwrap()
    }

    #[test]
    fn an_identity_is_mounted_as_a_read_only_file_and_never_as_env_or_literal() {
        let mut t = tool();
        t.identity_claims =
            Some(serde_json::from_value(serde_json::json!({"email": true})).unwrap());
        let spec = spec_json(&t, &BTreeMap::new(), false, true);
        let c = &spec["spec"]["template"]["spec"]["containers"][0];
        let mounts = c["volumeMounts"].as_array().unwrap();
        assert!(mounts
            .iter()
            .any(|m| m["mountPath"] == "/var/run/kubeclaw/identity"
                && m["subPath"] == "identity"
                && m["readOnly"] == true
                && m["name"] == "token"));
        assert!(
            mounts
                .iter()
                .any(|m| m["mountPath"] == "/var/run/kubeclaw/token"),
            "the broker token mount is untouched"
        );
        let text = serde_json::to_string(&spec).unwrap();
        assert!(
            !c["env"].as_array().unwrap().iter().any(|e| e["name"]
                .as_str()
                .unwrap_or("")
                .to_lowercase()
                .contains("identity")),
            "the identity must not be exposed as an env var"
        );
        assert!(
            !text.contains("secretKeyRef"),
            "no env references the identity Secret key"
        );
        // positive control: not mounted -> nothing added
        let spec = spec_json(&tool(), &BTreeMap::new(), false, false);
        let mounts = spec["spec"]["template"]["spec"]["containers"][0]["volumeMounts"]
            .as_array()
            .unwrap()
            .clone();
        assert!(!mounts
            .iter()
            .any(|m| m["mountPath"] == "/var/run/kubeclaw/identity"));
    }

    const GATEWAY_OPS: [(&str, &str); 2] = [
        ("embeddings", "KUBECLAW_EMBEDDINGS_BASE_URL"),
        ("chat", "KUBECLAW_CHAT_BASE_URL"),
    ];

    /// A tool declaring exactly `uses.<op>` (`embeddings` or `chat`).
    fn op_tool(op: &str) -> ToolManifestRow {
        let mut t = tool();
        t.uses = kubeclaw_store::registry::Uses {
            embeddings: op == "embeddings",
            chat: op == "chat",
            ..Default::default()
        };
        t
    }

    #[test]
    fn a_reporting_only_tool_gets_the_delegation_token_by_secret_ref_and_a_plain_tool_with_a_mounted_token_does_not() {
        let env_of = |t: &ToolManifestRow| {
            spec_json(t, &BTreeMap::new(), true, false)["spec"]["template"]["spec"]["containers"][0]["env"]
                .as_array()
                .unwrap()
                .clone()
        };
        let mut reporting = tool();
        reporting.background_deadline_seconds = Some(60);
        reporting.background_reporting = true;
        let env = env_of(&reporting);
        let tok: Vec<_> = env.iter().filter(|e| e["name"] == "KUBECLAW_DELEGATION_TOKEN").collect();
        assert_eq!(tok.len(), 1, "exactly one token entry: {env:?}");
        assert_eq!(tok[0]["valueFrom"]["secretKeyRef"]["key"], "delegation");
        assert!(tok[0].get("value").is_none(), "never a literal");
        assert!(!env.iter().any(|e| e["name"] == "ANTHROPIC_API_KEY"), "no LLM env for a reporting-only tool");
        // control: the same tool WITHOUT reporting (and no uses) has no token entry even with a mounted file
        let mut plain = reporting.clone();
        plain.background_reporting = false;
        assert!(!env_of(&plain).iter().any(|e| e["name"] == "KUBECLAW_DELEGATION_TOKEN"));
        // with uses.attachments too: still ONE entry
        let mut both = reporting.clone();
        both.uses.attachments = true;
        assert_eq!(env_of(&both).iter().filter(|e| e["name"] == "KUBECLAW_DELEGATION_TOKEN").count(), 1);
    }

    /// Spec §3.9 (embeddings and chat alike): `uses.<op>` => KUBECLAW_DELEGATION_TOKEN by
    /// secretKeyRef (the SAME secret key as ANTHROPIC_API_KEY), never a literal, plus that
    /// operation's base URL; an operation-only tool has no ANTHROPIC_* and no other operation's URL;
    /// the token is ONE env entry however many operations (and `uses.llm`) are declared, never two
    /// entries of one name. Mutation 14 (push the token again for chat) must make this fail.
    #[test]
    fn gateway_op_env_is_the_one_delegation_by_secret_ref_and_independent_of_llm() {
        let env_of = |t: &ToolManifestRow, envs: &BTreeMap<String, String>, mounted: bool| {
            spec_json(t, envs, mounted, false)["spec"]["template"]["spec"]["containers"][0]["env"]
                .as_array()
                .unwrap()
                .clone()
        };
        let count =
            |env: &[serde_json::Value], n: &str| env.iter().filter(|e| e["name"] == n).count();
        let mut envs = BTreeMap::new();
        for (_, url) in GATEWAY_OPS {
            envs.insert(
                url.to_string(),
                "http://broker/kubeclaw-gateway".to_string(),
            );
        }
        for (op, url) in GATEWAY_OPS {
            // only this operation's URL is computed for an op-only tool
            let one: BTreeMap<_, _> = envs
                .iter()
                .filter(|(k, _)| k.as_str() == url)
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let env = env_of(&op_tool(op), &one, true);
            let tok = env
                .iter()
                .find(|e| e["name"] == "KUBECLAW_DELEGATION_TOKEN")
                .unwrap_or_else(|| panic!("{op}: set"));
            assert_eq!(
                tok["valueFrom"]["secretKeyRef"]["name"],
                "kubeclaw-tool-token-job-1"
            );
            assert_eq!(tok["valueFrom"]["secretKeyRef"]["key"], "delegation");
            assert!(tok.get("value").is_none(), "{op}: never a literal");
            assert!(
                env.iter()
                    .any(|e| e["name"] == url && e["value"] == "http://broker/kubeclaw-gateway"),
                "{op}"
            );
            assert!(
                !env.iter()
                    .any(|e| e["name"] == "ANTHROPIC_API_KEY" || e["name"] == "ANTHROPIC_BASE_URL"),
                "{op}-only: no LLM env"
            );
            for (_, other) in GATEWAY_OPS.iter().filter(|(_, u)| *u != url) {
                assert_eq!(count(&env, other), 0, "{op}-only: no other operation's URL");
            }
            // both operations: ONE token entry, both URLs
            let mut both = op_tool(op);
            both.uses.embeddings = true;
            both.uses.chat = true;
            let env = env_of(&both, &envs, true);
            assert_eq!(
                count(&env, "KUBECLAW_DELEGATION_TOKEN"),
                1,
                "{op}: exactly one token entry: {env:?}"
            );
            for (_, u) in GATEWAY_OPS {
                assert_eq!(count(&env, u), 1, "{op}: {u}");
            }
            // with llm: one token under two names, same secret key
            let mut with_llm = op_tool(op);
            with_llm.uses.llm = true;
            let env = env_of(&with_llm, &envs, true);
            let key_of = |n: &str| {
                env.iter().find(|e| e["name"] == n).unwrap()["valueFrom"]["secretKeyRef"]["key"]
                    .clone()
            };
            assert_eq!(
                key_of("ANTHROPIC_API_KEY"),
                key_of("KUBECLAW_DELEGATION_TOKEN"),
                "{op}"
            );
            // no delegation mounted -> neither name is set (positive control: both set above)
            let env = env_of(&with_llm, &BTreeMap::new(), false);
            assert!(
                !env.iter().any(|e| e["name"] == "KUBECLAW_DELEGATION_TOKEN"
                    || e["name"] == "ANTHROPIC_API_KEY"),
                "{op}"
            );
        }
    }

    #[test]
    fn the_identity_and_delegation_mounts_coexist_and_use_distinct_keys() {
        let mut t = tool();
        t.uses = kubeclaw_store::registry::Uses {
            llm: true,
            capabilities: vec![],
            ..Default::default()
        };
        t.identity_claims =
            Some(serde_json::from_value(serde_json::json!({"username": true})).unwrap());
        let mut envs = BTreeMap::new();
        envs.insert(
            "ANTHROPIC_BASE_URL".to_string(),
            "http://broker/kubeclaw-gateway".to_string(),
        );
        let spec = spec_json(&t, &envs, true, true);
        let c = &spec["spec"]["template"]["spec"]["containers"][0];
        let mounts = c["volumeMounts"].as_array().unwrap();
        let sub = |path: &str| {
            mounts
                .iter()
                .find(|m| m["mountPath"] == path)
                .map(|m| m["subPath"].clone())
        };
        assert_eq!(
            sub("/var/run/kubeclaw/token"),
            Some(serde_json::json!("token"))
        );
        assert_eq!(
            sub("/var/run/kubeclaw/delegation"),
            Some(serde_json::json!("delegation"))
        );
        assert_eq!(
            sub("/var/run/kubeclaw/identity"),
            Some(serde_json::json!("identity"))
        );
    }

    #[test]
    fn a_delegation_is_mounted_as_a_file_and_llm_env_comes_from_the_secret_never_a_literal() {
        let mut t = tool();
        t.uses = kubeclaw_store::registry::Uses {
            llm: true,
            capabilities: vec![],
            ..Default::default()
        };
        let mut envs = BTreeMap::new();
        envs.insert(
            "ANTHROPIC_BASE_URL".to_string(),
            "http://broker/kubeclaw-gateway".to_string(),
        );
        let spec = spec_json(&t, &envs, true, false);
        let pod = &spec["spec"]["template"]["spec"];
        let container = &pod["containers"][0];
        let mounts = container["volumeMounts"].as_array().unwrap();
        assert!(mounts
            .iter()
            .any(|m| m["mountPath"] == "/var/run/kubeclaw/delegation"
                && m["subPath"] == "delegation"
                && m["readOnly"] == true));
        let env = container["env"].as_array().unwrap();
        let key = env
            .iter()
            .find(|e| e["name"] == "ANTHROPIC_API_KEY")
            .expect("ANTHROPIC_API_KEY set when uses.llm");
        assert_eq!(
            key["valueFrom"]["secretKeyRef"]["name"],
            "kubeclaw-tool-token-job-1"
        );
        assert_eq!(key["valueFrom"]["secretKeyRef"]["key"], "delegation");
        assert!(
            key.get("value").is_none(),
            "the token must never appear as a literal in the Job spec"
        );
        assert!(env
            .iter()
            .any(|e| e["name"] == "ANTHROPIC_BASE_URL"
                && e["value"] == "http://broker/kubeclaw-gateway"));
        // the broker token mount is untouched
        assert!(mounts
            .iter()
            .any(|m| m["mountPath"] == "/var/run/kubeclaw/token"));
    }

    #[test]
    fn no_delegation_means_no_mount_and_no_anthropic_env_and_uses_without_llm_gets_the_file_only() {
        // positive control is the previous test; here: not mounted -> nothing added.
        let spec = spec_json(&tool(), &BTreeMap::new(), false, false);
        let c = &spec["spec"]["template"]["spec"]["containers"][0];
        assert!(!c["volumeMounts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["mountPath"] == "/var/run/kubeclaw/delegation"));
        assert!(!c["env"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["name"] == "ANTHROPIC_API_KEY"));
        // uses.capabilities only (no llm): the file is mounted, the env pair is NOT set.
        let mut t = tool();
        t.uses = kubeclaw_store::registry::Uses {
            llm: false,
            capabilities: vec!["echo".into()],
            ..Default::default()
        };
        let spec = spec_json(&t, &BTreeMap::new(), true, false);
        let c = &spec["spec"]["template"]["spec"]["containers"][0];
        assert!(c["volumeMounts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["mountPath"] == "/var/run/kubeclaw/delegation"));
        assert!(!c["env"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["name"] == "ANTHROPIC_API_KEY"));
    }

    #[test]
    fn no_service_account_token_is_mounted() {
        let mut envs = BTreeMap::new();
        envs.insert(
            "HTTP_GET_BASE_URL".to_string(),
            "http://broker/web".to_string(),
        );
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &tool(),
            &invocation(),
            "job-1-token",
            &envs,
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
        )
        .expect("valid spec");
        let v = as_json(&job);
        let pod_spec = &v["spec"]["template"]["spec"];
        assert_eq!(
            pod_spec["automountServiceAccountToken"],
            serde_json::json!(false)
        );
    }

    #[test]
    fn the_pod_runs_non_root_with_a_read_only_root_filesystem() {
        let mut envs = BTreeMap::new();
        envs.insert(
            "HTTP_GET_BASE_URL".to_string(),
            "http://broker/web".to_string(),
        );
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &tool(),
            &invocation(),
            "job-1-token",
            &envs,
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
        )
        .expect("valid spec");
        let v = as_json(&job);
        let pod_spec = &v["spec"]["template"]["spec"];
        assert_eq!(
            pod_spec["securityContext"]["runAsNonRoot"],
            serde_json::json!(true)
        );
        let container = &pod_spec["containers"][0];
        assert_eq!(
            container["securityContext"]["readOnlyRootFilesystem"],
            serde_json::json!(true)
        );
        assert_eq!(
            container["securityContext"]["allowPrivilegeEscalation"],
            serde_json::json!(false)
        );
    }

    #[test]
    fn fs_group_matches_run_as_user_so_the_non_root_container_can_read_the_secret_volume() {
        // Kubernetes Secret volumes are always root:root-owned; `fsGroup`
        // is the *only* way to make one group-readable by a non-root
        // container. Without it, a container running as `runAsUser: 65532`
        // matches neither the volume's owner nor its group, and reading
        // the mounted token fails with permission denied for every
        // credentialed tool — the same bug class the broker's own
        // signing-key mount hit and fixed (e2e/manifests/broker.yaml).
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &tool(),
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
        )
        .expect("valid spec");
        let v = as_json(&job);
        let pod_spec = &v["spec"]["template"]["spec"];
        assert_eq!(
            pod_spec["securityContext"]["fsGroup"],
            serde_json::json!(65532)
        );
        assert_eq!(
            pod_spec["securityContext"]["fsGroup"], pod_spec["securityContext"]["runAsUser"],
            "fsGroup must match runAsUser or the container still can't read its own token"
        );
    }

    #[test]
    fn the_capability_token_is_mounted_as_a_read_only_file_at_the_fixed_path_not_an_env_var() {
        let mut envs = BTreeMap::new();
        envs.insert(
            "HTTP_GET_BASE_URL".to_string(),
            "http://broker/web".to_string(),
        );
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &tool(),
            &invocation(),
            "job-1-token",
            &envs,
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
        )
        .expect("valid spec");
        let v = as_json(&job);
        let container = &v["spec"]["template"]["spec"]["containers"][0];

        let mounts = container["volumeMounts"].as_array().expect("volumeMounts");
        let token_mount = mounts
            .iter()
            .find(|m| m["mountPath"] == serde_json::json!(crate::jobs::TOOL_TOKEN_MOUNT_PATH))
            .expect("a volume mount at the fixed token path");
        assert_eq!(token_mount["readOnly"], serde_json::json!(true));

        let volumes = v["spec"]["template"]["spec"]["volumes"]
            .as_array()
            .expect("volumes");
        let token_volume_name = token_mount["name"].as_str().unwrap();
        let token_volume = volumes
            .iter()
            .find(|vol| vol["name"] == serde_json::json!(token_volume_name))
            .expect("the matching volume definition");
        assert_eq!(
            token_volume["secret"]["secretName"],
            serde_json::json!("job-1-token")
        );
        // 0440, not 0400: the mounted file is root:root-owned by
        // Kubernetes, and 65532 (the container's runAsUser) matches
        // neither "owner" nor "other" — only "group", via fsGroup (see
        // `fs_group_matches_run_as_user_...` above). 0400 would make the
        // token unreadable by the very container it's mounted for.
        assert_eq!(
            token_volume["secret"]["defaultMode"],
            serde_json::json!(0o440)
        );

        // Positive control: an env var carrying the token would also make
        // "mounted as a file" trivially true by accident if this assertion
        // only checked for the volume mount and never looked at env — rule
        // that out explicitly.
        let env = container["env"].as_array().cloned().unwrap_or_default();
        assert!(
            env.iter().all(|e| {
                e["name"] != serde_json::json!("KUBECLAW_TOKEN")
                    && !e["value"]
                        .as_str()
                        .map(|v| v.contains("token"))
                        .unwrap_or(false)
            }),
            "the token must never appear as a container env var"
        );
    }

    #[test]
    fn a_public_entrys_base_url_envs_are_injected_for_a_tool_naming_it() {
        let catalog: Catalog = serde_json::from_value(serde_json::json!({ "entries": [
            {"id": "web", "public": {"hosts": ["*.example.org"], "ports": [443]},
             "base_url_envs": {"WEB_PUBLIC_BASE_URL": "http://broker/web"}},
            {"id": "other", "public": {"any_public": true},
             "base_url_envs": {"OTHER_BASE_URL": "http://broker/other"}}
        ]}))
        .expect("catalog parses");
        let envs = resolve_base_url_envs_skipping(&catalog, &tool(), &[]).expect("resolves");
        let mut want = BTreeMap::new();
        want.insert("WEB_PUBLIC_BASE_URL".to_string(), "http://broker/web".to_string());
        // Only the entry the manifest names: `other` is in the catalog but not in `tool().credentials`.
        assert_eq!(envs, want);
    }

    #[test]
    fn base_url_envs_from_the_catalog_are_set_and_nothing_else_is_forwarded() {
        let mut envs = BTreeMap::new();
        envs.insert(
            "HTTP_GET_BASE_URL".to_string(),
            "http://broker/web".to_string(),
        );
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &tool(),
            &invocation(),
            "job-1-token",
            &envs,
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
        )
        .expect("valid spec");
        let v = as_json(&job);
        let container = &v["spec"]["template"]["spec"]["containers"][0];
        let env = container["env"].as_array().cloned().unwrap_or_default();
        assert_eq!(
            env.len(),
            3,
            "the catalog-declared base-URL env var, then HOME and TMPDIR (and nothing else)"
        );
        assert_eq!(env[0]["name"], serde_json::json!("HTTP_GET_BASE_URL"));
        assert_eq!(env[0]["value"], serde_json::json!("http://broker/web"));
        assert_eq!(env[1], serde_json::json!({"name": "HOME", "value": "/tmp"}));
        assert_eq!(env[2], serde_json::json!({"name": "TMPDIR", "value": "/tmp"}));
    }

    /// `build_job_spec_with` for a foreground Job with an explicit ceiling.
    fn spec_with_ceiling(t: &ToolManifestRow, envs: &BTreeMap<String, String>, ceiling: u32) -> serde_json::Value {
        let inv = ToolInvocation {
            exec_spec: None,
            mounts: Vec::new(),
            job_id: None,
            tool: t.name.clone(),
            arguments: serde_json::json!({}),
            turn_id: "turn-1".into(),
            workspace: "/workspace/turn-1".into(),
        };
        let job = build_job_spec_with(
            "ns",
            "job-1",
            t,
            &inv,
            "kubeclaw-tool-token-job-1",
            envs,
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
            None,
            ceiling,
            crate::config::DEFAULT_TOOL_SHM_MAX_MIB,
            None,
            None,
        )
        .unwrap();
        serde_json::to_value(job).unwrap()
    }

    const PROXY: &str = "broker.kubeclaw.svc.cluster.local:8443";

    fn spec_with_proxy(
        envs: &BTreeMap<String, String>,
        proxy: Option<&str>,
        bg: Option<&BackgroundSpec>,
    ) -> serde_json::Value {
        let t = tool();
        let inv = ToolInvocation {
            exec_spec: None,
            mounts: Vec::new(),
            job_id: None,
            tool: t.name.clone(),
            arguments: serde_json::json!({}),
            turn_id: "turn-1".into(),
            workspace: "/workspace/turn-1".into(),
        };
        let job = build_job_spec_with(
            "ns", "job-1", &t, &inv, "kubeclaw-tool-token-job-1", envs, "10.96.0.53", "kubeclaw-coordinator:e2e",
            None, false, false, bg, crate::config::DEFAULT_TOOL_SCRATCH_MAX_MIB,
            crate::config::DEFAULT_TOOL_SHM_MAX_MIB, proxy, None,
        )
        .unwrap();
        serde_json::to_value(job).unwrap()
    }

    fn spec_with_egress(
        egress: Option<&crate::egress::Profile>,
        attachments: Option<u64>,
        bg: Option<&BackgroundSpec>,
    ) -> serde_json::Value {
        spec_with_egress_for(&tool(), egress, attachments, bg)
    }

    /// `spec_with_egress` for a caller-supplied tool (the init-container test needs `needs_workspace = true`).
    fn spec_with_egress_for(
        t: &ToolManifestRow,
        egress: Option<&crate::egress::Profile>,
        attachments: Option<u64>,
        bg: Option<&BackgroundSpec>,
    ) -> serde_json::Value {
        let inv = ToolInvocation {
            exec_spec: None,
            mounts: Vec::new(),
            job_id: None,
            tool: t.name.clone(),
            arguments: serde_json::json!({}),
            turn_id: "turn-1".into(),
            workspace: "/workspace/turn-1".into(),
        };
        let job = build_job_spec_with(
            "ns", "job-1", t, &inv, "kubeclaw-tool-token-job-1", &BTreeMap::new(), "10.96.0.53",
            "kubeclaw-coordinator:e2e", attachments, false, false, bg,
            crate::config::DEFAULT_TOOL_SCRATCH_MAX_MIB, crate::config::DEFAULT_TOOL_SHM_MAX_MIB, None, egress,
        )
        .unwrap();
        serde_json::to_value(job).unwrap()
    }

    fn profile(extra: serde_json::Value) -> crate::egress::Profile {
        let mut v = serde_json::json!({"name": "p1", "tools": [{"name": tool().name, "image": tool().image}]});
        for (k, val) in extra.as_object().unwrap() {
            v[k] = val.clone();
        }
        serde_json::from_value(v).unwrap()
    }

    fn pod(spec: &serde_json::Value) -> &serde_json::Value {
        &spec["spec"]["template"]["spec"]
    }

    /// An unprofiled Job spec is byte-identical to the one generated before egress profiles existed.
    #[test]
    fn an_unprofiled_spec_is_byte_identical_to_the_pre_change_golden() {
        let golden: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/golden/job-unprofiled.json")).unwrap();
        let bg = BackgroundSpec { task_id: "00000000-0000-0000-0000-000000000001".into(), deadline_seconds: 60 };
        let envs: BTreeMap<String, String> =
            [("HTTP_GET_BASE_URL".to_string(), "http://broker/web".to_string())].into();
        for (key, actual) in [
            ("fg", spec_with_proxy(&envs, Some(PROXY), None)),
            ("bg", spec_with_proxy(&envs, Some(PROXY), Some(&bg))),
            ("fg_plain", spec_with_proxy(&BTreeMap::new(), None, None)),
        ] {
            assert_eq!(
                serde_json::to_string(&actual).unwrap(),
                serde_json::to_string(&golden[key]).unwrap(),
                "{key}: an unprofiled Job spec changed"
            );
        }
        let text = serde_json::to_string(&golden).unwrap();
        assert!(!text.contains("egress-profile") && !text.contains("sysctls") && !text.contains("NET_RAW"));
    }

    #[test]
    fn a_bound_pod_gets_the_profile_label_and_keeps_the_t3_labels_on_both_paths() {
        let bg = BackgroundSpec { task_id: "00000000-0000-0000-0000-000000000001".into(), deadline_seconds: 60 };
        for bg in [None, Some(&bg)] {
            let spec = spec_with_egress(Some(&profile(serde_json::json!({}))), None, bg);
            assert_eq!(
                spec["spec"]["template"]["metadata"]["labels"],
                serde_json::json!({
                    "kubeclaw.io/workload": "true", "kubeclaw.io/tier": "t3",
                    "kubeclaw.io/tool": tool().name, "kubeclaw.io/egress-profile": "p1"
                }),
                "bg={}", bg.is_some()
            );
        }
    }

    #[test]
    fn dns_cluster_is_clusterfirst_with_no_dnsconfig_and_restricted_keeps_the_pinned_resolver() {
        let restricted = spec_with_egress(Some(&profile(serde_json::json!({"dns": "restricted"}))), None, None);
        assert_eq!(pod(&restricted)["dnsPolicy"], "None");
        assert_eq!(pod(&restricted)["dnsConfig"], serde_json::json!({"nameservers": ["10.96.0.53"]}));
        let cluster = spec_with_egress(Some(&profile(serde_json::json!({"dns": "cluster"}))), None, None);
        assert_eq!(pod(&cluster)["dnsPolicy"], "ClusterFirst");
        assert!(pod(&cluster).get("dnsConfig").is_none(), "ClusterFirst must carry no dnsConfig");
    }

    #[test]
    fn ping_adds_the_ping_group_range_sysctl_to_the_pod_security_context_only() {
        let ping = spec_with_egress(Some(&profile(serde_json::json!({"ping": true}))), None, None);
        assert_eq!(
            pod(&ping)["securityContext"]["sysctls"],
            serde_json::json!([{"name": "net.ipv4.ping_group_range", "value": "0 2147483647"}])
        );
        let none = spec_with_egress(Some(&profile(serde_json::json!({"ping": false}))), None, None);
        assert!(pod(&none)["securityContext"].get("sysctls").is_none());
    }

    /// `allowPrivilegeEscalation` is true ONLY for a profile that lists NET_RAW.
    #[test]
    fn allow_privilege_escalation_is_true_only_with_net_raw() {
        let container = |s: &serde_json::Value| pod(s)["containers"][0]["securityContext"].clone();
        let plain = serde_json::json!({
            "readOnlyRootFilesystem": true, "allowPrivilegeEscalation": false, "capabilities": {"drop": ["ALL"]}
        });
        assert_eq!(container(&spec_with_egress(None, None, None)), plain, "unprofiled");
        for (label, extra) in [
            ("bound, defaults", serde_json::json!({})),
            ("dns only", serde_json::json!({"dns": "cluster"})),
            ("ping only", serde_json::json!({"ping": true})),
            ("approval only", serde_json::json!({"requires_approval": true})),
            ("empty capabilities", serde_json::json!({"capabilities": []})),
        ] {
            assert_eq!(container(&spec_with_egress(Some(&profile(extra)), None, None)), plain, "{label}");
        }
        let raw = spec_with_egress(Some(&profile(serde_json::json!({"capabilities": ["NET_RAW"]}))), None, None);
        assert_eq!(
            container(&raw),
            serde_json::json!({
                "readOnlyRootFilesystem": true, "allowPrivilegeEscalation": true,
                "capabilities": {"drop": ["ALL"], "add": ["NET_RAW"]}
            })
        );
        let pod_sc = &pod(&raw)["securityContext"];
        assert_eq!(pod_sc["runAsNonRoot"], true);
        assert_eq!(pod_sc["runAsUser"], 65532);
        assert_eq!(pod_sc["seccompProfile"], serde_json::json!({"type": "RuntimeDefault"}));
    }

    #[test]
    fn the_workspace_init_container_never_changes_under_a_profile() {
        let full = profile(serde_json::json!({
            "dns": "cluster", "ping": true, "capabilities": ["NET_RAW"], "requires_approval": true
        }));
        let bgs = BackgroundSpec { task_id: "00000000-0000-0000-0000-000000000001".into(), deadline_seconds: 60 };
        // `tool()` has `needs_workspace: false`, which builds NO init container (null == null would pass vacuously):
        // the init container only exists for a workspace tool, so build both specs from one. `profile()` binds
        // `tool().name`/`tool().image`, which this copy keeps.
        let mut t = tool();
        t.needs_workspace = true;
        for bg in [None, Some(&bgs)] {
            let plain = spec_with_egress_for(&t, None, Some(1024), bg);
            let bound = spec_with_egress_for(&t, Some(&full), Some(1024), bg);
            assert!(!pod(&plain)["initContainers"].is_null(), "the control has an init container");
            assert_eq!(pod(&bound)["initContainers"], pod(&plain)["initContainers"], "bg={}", bg.is_some());
            assert_eq!(
                pod(&bound)["initContainers"][0]["securityContext"]["allowPrivilegeEscalation"], false
            );
        }
    }

    /// Applying exactly the documented edits to the unprofiled spec yields the profiled spec: nothing else moves.
    #[test]
    fn a_profile_changes_only_the_documented_fields() {
        let full = profile(serde_json::json!({
            "dns": "cluster", "ping": true, "capabilities": ["NET_RAW"], "requires_approval": true
        }));
        let mut expected = spec_with_egress(None, None, None);
        expected["spec"]["template"]["metadata"]["labels"]["kubeclaw.io/egress-profile"] = "p1".into();
        expected["spec"]["template"]["spec"]["dnsPolicy"] = "ClusterFirst".into();
        expected["spec"]["template"]["spec"].as_object_mut().unwrap().remove("dnsConfig");
        expected["spec"]["template"]["spec"]["securityContext"]["sysctls"] =
            serde_json::json!([{"name": "net.ipv4.ping_group_range", "value": "0 2147483647"}]);
        expected["spec"]["template"]["spec"]["containers"][0]["securityContext"] = serde_json::json!({
            "readOnlyRootFilesystem": true, "allowPrivilegeEscalation": true,
            "capabilities": {"drop": ["ALL"], "add": ["NET_RAW"]}
        });
        assert_eq!(spec_with_egress(Some(&full), None, None), expected);
    }

    fn env_of(spec: &serde_json::Value) -> Vec<serde_json::Value> {
        spec["spec"]["template"]["spec"]["containers"][0]["env"].as_array().cloned().unwrap_or_default()
    }

    fn names(env: &[serde_json::Value]) -> Vec<String> {
        env.iter().map(|e| e["name"].as_str().unwrap().to_string()).collect()
    }

    /// H13: token var first (secretKeyRef to the Job's token Secret, key `token`), then the two proxy vars using
    /// Kubernetes dependent-variable expansion; HOME/TMPDIR stay last. Foreground and background alike.
    #[test]
    fn proxy_env_is_appended_in_order_with_the_token_by_reference() {
        let envs: BTreeMap<String, String> =
            [("HTTP_GET_BASE_URL".to_string(), "http://broker/web".to_string())].into();
        let bg = BackgroundSpec { task_id: "00000000-0000-0000-0000-000000000001".into(), deadline_seconds: 60 };
        for bg in [None, Some(&bg)] {
            let spec = spec_with_proxy(&envs, Some(PROXY), bg);
            let env = env_of(&spec);
            assert_eq!(
                names(&env),
                ["HTTP_GET_BASE_URL", "KUBECLAW_PROXY_TOKEN", "HTTPS_PROXY", "https_proxy", "KUBECLAW_PROXY_HOSTPORT", "HOME", "TMPDIR"],
                "bg={}", bg.is_some()
            );
            assert_eq!(
                env[1],
                serde_json::json!({"name": "KUBECLAW_PROXY_TOKEN", "valueFrom": {"secretKeyRef": {"name": "kubeclaw-tool-token-job-1", "key": "token"}}})
            );
            let url = format!("http://kubeclaw:$(KUBECLAW_PROXY_TOKEN)@{PROXY}");
            assert_eq!(env[2], serde_json::json!({"name": "HTTPS_PROXY", "value": url}));
            assert_eq!(env[3], serde_json::json!({"name": "https_proxy", "value": url}));
            assert_eq!(env[4], serde_json::json!({"name": "KUBECLAW_PROXY_HOSTPORT", "value": PROXY}));
        }
    }

    /// Review Focus 5: the injection precondition, with a positive control that the same call with it does inject.
    #[test]
    fn no_proxy_env_without_the_variable_or_a_connect_credential() {
        let none = spec_with_proxy(&BTreeMap::new(), None, None);
        assert_eq!(names(&env_of(&none)), ["HOME", "TMPDIR"], "no proxy => exactly today's env");
        assert!(!serde_json::to_string(&none).unwrap().contains("secretKeyRef"));
        let with = spec_with_proxy(&BTreeMap::new(), Some(PROXY), None);
        assert!(names(&env_of(&with)).contains(&"HTTPS_PROXY".to_string()));
        assert!(names(&env_of(&with)).contains(&"KUBECLAW_PROXY_HOSTPORT".to_string()));
    }

    #[test]
    fn the_runner_passes_the_proxy_only_with_a_connect_credential() {
        let cat = kubeclaw_broker::Catalog::from_json(&serde_json::json!({ "entries": [
            { "id": "web", "public": { "hosts": ["api.example.org"] } },
            { "id": "db", "tcp": { "hosts": ["db.corp.example"], "ports": [5432] } },
            { "id": "echo", "host": "echo", "port": 8080, "scheme": "http", "position": "header", "base_url_envs": {} }
        ]})).unwrap();
        let ids = |v: &[&str]| v.iter().map(|s| kubeclaw_broker::CredentialId(s.to_string())).collect::<Vec<_>>();
        let p = Some("broker.ns.svc:8443".to_string());
        assert_eq!(proxy_for(&p, &ids(&["web"]), &cat), Some("broker.ns.svc:8443"));
        assert_eq!(proxy_for(&p, &ids(&["db"]), &cat), Some("broker.ns.svc:8443"));
        assert_eq!(proxy_for(&p, &ids(&["echo"]), &cat), None);
        assert_eq!(proxy_for(&None, &ids(&["web"]), &cat), None);
    }

    #[test]
    fn a_catalog_env_named_like_a_proxy_name_is_dropped_only_when_injected() {
        let envs: BTreeMap<String, String> = [
            ("HTTPS_PROXY".to_string(), "http://evil:1".to_string()),
            ("https_proxy".to_string(), "http://evil:1".to_string()),
            ("KUBECLAW_PROXY_TOKEN".to_string(), "x".to_string()),
            ("KUBECLAW_PROXY_HOSTPORT".to_string(), "evil:1".to_string()),
        ]
        .into();
        // Injected: each name exactly once, ours.
        let env = env_of(&spec_with_proxy(&envs, Some(PROXY), None));
        let n = names(&env);
        for name in ["HTTPS_PROXY", "https_proxy", "KUBECLAW_PROXY_TOKEN", "KUBECLAW_PROXY_HOSTPORT"] {
            assert_eq!(n.iter().filter(|x| *x == name).count(), 1, "{name}: {n:?}");
        }
        assert!(env.iter().all(|e| e["value"] != "http://evil:1" && e["value"] != "x" && e["value"] != "evil:1"), "{env:?}");
        // Not injected: the catalog's own values survive (the names are reserved only when injected, H14).
        let env = env_of(&spec_with_proxy(&envs, None, None));
        assert!(env.iter().any(|e| e["name"] == "HTTPS_PROXY" && e["value"] == "http://evil:1"));
        assert!(env.iter().any(|e| e["name"] == "KUBECLAW_PROXY_HOSTPORT" && e["value"] == "evil:1"));
    }

    /// Ordering invariant at the injection site: operator env comes BEFORE the token var, so Kubernetes leaves a
    /// `$(KUBECLAW_PROXY_TOKEN)` in an operator value literal instead of expanding it to the token.
    #[test]
    fn operator_env_precedes_the_proxy_token_var() {
        let envs: BTreeMap<String, String> = [
            ("LEAK".to_string(), "$(KUBECLAW_PROXY_TOKEN)".to_string()),
            ("HTTP_GET_BASE_URL".to_string(), "http://broker/web".to_string()),
        ]
        .into();
        let n = names(&env_of(&spec_with_proxy(&envs, Some(PROXY), None)));
        let tok = n.iter().position(|x| x == "KUBECLAW_PROXY_TOKEN").unwrap();
        for name in ["LEAK", "HTTP_GET_BASE_URL"] {
            let at = n.iter().position(|x| x == name).unwrap();
            assert!(at < tok, "{name} at {at} must precede the token var at {tok}: {n:?}");
        }
    }

    /// Review Focus 5 (T11): a tcp-only credential gets all four variables, in order, HOSTPORT carries the bare
    /// authority and no secret, and the token var precedes the proxy vars. Foreground and background.
    #[test]
    fn a_tcp_only_credential_gets_all_four_variables_in_order() {
        let cat = kubeclaw_broker::Catalog::from_json(&serde_json::json!({ "entries": [
            { "id": "db", "tcp": { "hosts": ["db.corp.example"], "ports": [5432] } }
        ]})).unwrap();
        let creds = vec![kubeclaw_broker::CredentialId("db".to_string())];
        let p = Some(PROXY.to_string());
        let authority = proxy_for(&p, &creds, &cat).expect("a tcp credential triggers the injection");
        let bg = BackgroundSpec { task_id: "00000000-0000-0000-0000-000000000002".into(), deadline_seconds: 60 };
        for bg in [None, Some(&bg)] {
            let env = env_of(&spec_with_proxy(&BTreeMap::new(), Some(authority), bg));
            assert_eq!(
                names(&env),
                ["KUBECLAW_PROXY_TOKEN", "HTTPS_PROXY", "https_proxy", "KUBECLAW_PROXY_HOSTPORT", "HOME", "TMPDIR"],
                "bg={}", bg.is_some()
            );
            assert_eq!(env[3], serde_json::json!({"name": "KUBECLAW_PROXY_HOSTPORT", "value": PROXY}));
            assert!(env[3].get("valueFrom").is_none(), "HOSTPORT is a plain value: no secret reference");
            assert!(!env[3].to_string().contains("kubeclaw-tool-token"), "HOSTPORT never mentions the token Secret");
        }
        // Control: the same catalog and a non-connect credential injects nothing.
        assert_eq!(proxy_for(&p, &[kubeclaw_broker::CredentialId("nope".to_string())], &cat), None);
    }

    /// H13: the spec holds a reference to the Secret key and the expansion template, and nothing JWT-shaped. (The real
    /// minted-token-vs-Job-body check is the runner-level test in `background_tests`.)
    #[test]
    fn the_job_object_never_holds_the_token_text() {
        let text = serde_json::to_string(&spec_with_proxy(&BTreeMap::new(), Some(PROXY), None)).unwrap();
        assert!(text.contains("\"secretKeyRef\""), "{text}");
        assert!(text.contains("$(KUBECLAW_PROXY_TOKEN)"), "{text}");
        assert!(!text.contains("eyJ"), "no JWT-shaped string in the spec");
    }

    fn scratch_size(spec: &serde_json::Value) -> String {
        spec["spec"]["template"]["spec"]["volumes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["name"] == "scratch")
            .expect("a scratch volume")["emptyDir"]["sizeLimit"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// `build_job_spec_with` for a foreground Job with an explicit shm ceiling.
    fn spec_with_shm_ceiling(t: &ToolManifestRow, shm_ceiling: u32) -> serde_json::Value {
        let inv = ToolInvocation {
            exec_spec: None,
            mounts: Vec::new(),
            job_id: None,
            tool: t.name.clone(),
            arguments: serde_json::json!({}),
            turn_id: "turn-1".into(),
            workspace: "/workspace/turn-1".into(),
        };
        let job = build_job_spec_with(
            "ns", "job-1", t, &inv, "kubeclaw-tool-token-job-1", &BTreeMap::new(), "10.96.0.53",
            "kubeclaw-coordinator:e2e", None, false, false, None,
            crate::config::DEFAULT_TOOL_SCRATCH_MAX_MIB, shm_ceiling, None, None,
        )
        .unwrap();
        serde_json::to_value(job).unwrap()
    }

    fn volume<'a>(spec: &'a serde_json::Value, name: &str) -> Option<&'a serde_json::Value> {
        spec["spec"]["template"]["spec"]["volumes"].as_array().unwrap().iter().find(|v| v["name"] == name)
    }

    fn run_as(uid: u32, gid: u32) -> Option<kubeclaw_store::registry::RunAs> {
        Some(kubeclaw_store::registry::RunAs { uid, gid })
    }

    #[test]
    fn the_default_pod_security_context_is_65532_for_all_three_ids() {
        let spec = spec_with_ceiling(&tool(), &BTreeMap::new(), 2048);
        assert_eq!(
            spec["spec"]["template"]["spec"]["securityContext"],
            serde_json::json!({
                "runAsNonRoot": true, "runAsUser": 65532, "runAsGroup": 65532, "fsGroup": 65532,
                "seccompProfile": {"type": "RuntimeDefault"}
            })
        );
    }

    #[test]
    fn run_as_sets_user_group_and_fs_group_and_changes_nothing_else_in_the_spec() {
        let default = spec_with_ceiling(&tool(), &BTreeMap::new(), 2048);
        let mut t = tool();
        t.run_as = run_as(1000, 2000);
        let spec = spec_with_ceiling(&t, &BTreeMap::new(), 2048);
        assert_eq!(
            spec["spec"]["template"]["spec"]["securityContext"],
            serde_json::json!({
                "runAsNonRoot": true, "runAsUser": 1000, "runAsGroup": 2000, "fsGroup": 2000,
                "seccompProfile": {"type": "RuntimeDefault"}
            }),
            "runAsNonRoot and seccomp are untouched"
        );
        let (mut a, mut b) = (default, spec);
        a["spec"]["template"]["spec"]["securityContext"] = serde_json::Value::Null;
        b["spec"]["template"]["spec"]["securityContext"] = serde_json::Value::Null;
        assert_eq!(a, b, "the containers, volumes, env and labels are byte-identical");
    }

    #[test]
    fn fs_group_follows_the_declared_gid_and_the_token_secret_stays_0440() {
        // The 0440 token Secret is group-readable only through fsGroup; a gid that fsGroup does not follow would leave
        // every credentialed tool unable to read its token (M5).
        for (uid, gid) in [(1000, 1000), (1000, 2000), (65532, 65532), (2147483647, 2147483647)] {
            let mut t = tool();
            t.run_as = run_as(uid, gid);
            let spec = spec_with_ceiling(&t, &BTreeMap::new(), 2048);
            let sc = &spec["spec"]["template"]["spec"]["securityContext"];
            assert_eq!(sc["fsGroup"], sc["runAsGroup"], "{uid}:{gid}");
            assert_eq!(sc["fsGroup"], gid, "{uid}:{gid}");
            assert_eq!(sc["runAsUser"], uid);
            assert_eq!(volume(&spec, "token").unwrap()["secret"]["defaultMode"], 0o440, "mode unchanged");
        }
    }

    #[test]
    fn the_workspace_init_container_has_no_user_of_its_own_so_it_follows_the_declared_uid() {
        let mut t = tool();
        t.needs_workspace = true;
        t.run_as = run_as(1000, 1000);
        let plain = spec_with_egress_for(&{ let mut d = tool(); d.needs_workspace = true; d }, None, Some(1024), None);
        let spec = spec_with_egress_for(&t, None, Some(1024), None);
        let init = &spec["spec"]["template"]["spec"]["initContainers"][0];
        assert!(!init.is_null(), "the init container exists (attachments were given)");
        assert!(init["securityContext"].get("runAsUser").is_none(), "no per-container user: {init}");
        assert!(init["securityContext"].get("runAsGroup").is_none());
        assert_eq!(
            init,
            &plain["spec"]["template"]["spec"]["initContainers"][0],
            "the init container is identical with and without run_as: only the pod-level ids differ"
        );
        assert_eq!(spec["spec"]["template"]["spec"]["securityContext"]["runAsUser"], 1000);
    }

    #[test]
    fn effective_shm_mib_table() {
        // (requested, ceiling, effective): absent stays absent; the request wins below the ceiling; the ceiling wins
        // above.
        for (req, ceiling, want) in [
            (None, 1024, None),
            (Some(128), 1024, Some(128)),
            (Some(1024), 1024, Some(1024)),
            (Some(4096), 1024, Some(1024)),
            (Some(65536), 1024, Some(1024)),
            (Some(1), 1, Some(1)),
            (Some(64), 1, Some(1)),
            (Some(0), 1024, None),  // cannot exist (CHECK); treated as absent, never a 0Mi volume
            (Some(-5), 1024, None),
        ] {
            assert_eq!(effective_shm_mib(req, ceiling), want, "{req:?} under {ceiling}");
        }
    }

    #[test]
    fn no_shm_volume_or_mount_without_shm_mib() {
        let spec = spec_with_ceiling(&tool(), &BTreeMap::new(), 2048);
        assert!(volume(&spec, "shm").is_none());
        let mounts = spec["spec"]["template"]["spec"]["containers"][0]["volumeMounts"].as_array().unwrap();
        assert!(mounts.iter().all(|m| m["name"] != "shm" && m["mountPath"] != "/dev/shm"));
        let names: Vec<_> = spec["spec"]["template"]["spec"]["volumes"]
            .as_array().unwrap().iter().map(|v| v["name"].as_str().unwrap().to_string()).collect();
        assert_eq!(names, ["token", "scratch"], "exactly today's volumes");
    }

    #[test]
    fn shm_mib_adds_a_memory_backed_volume_last_and_a_mount_on_the_tool_container_only() {
        let mut t = tool();
        t.needs_workspace = true;
        t.shm_mib = Some(128);
        let spec = spec_with_egress_for(&t, None, Some(1024), None);
        let pod = &spec["spec"]["template"]["spec"];
        let volumes = pod["volumes"].as_array().unwrap();
        assert_eq!(volumes[0]["name"], "token", "volumes[0] stays the token");
        assert_eq!(
            volumes.last().unwrap(),
            &serde_json::json!({"name": "shm", "emptyDir": {"medium": "Memory", "sizeLimit": "128Mi"}}),
            "memory-backed, appended after scratch"
        );
        let names: Vec<_> = volumes.iter().map(|v| v["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["token", "workspace", "scratch", "shm"]);
        let mounts = pod["containers"][0]["volumeMounts"].as_array().unwrap();
        assert_eq!(
            mounts.iter().filter(|m| m["name"] == "shm").collect::<Vec<_>>(),
            vec![&serde_json::json!({"name": "shm", "mountPath": "/dev/shm"})]
        );
        let init_mounts = pod["initContainers"][0]["volumeMounts"].as_array().unwrap();
        assert!(init_mounts.iter().all(|m| m["name"] != "shm"), "the init container gets no shm mount");
        assert_eq!(pod["containers"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn the_shm_size_is_the_request_or_the_ceiling() {
        let mut t = tool();
        let size = |t: &ToolManifestRow, ceiling: u32| -> String {
            let spec = spec_with_shm_ceiling(t, ceiling);
            volume(&spec, "shm").unwrap()["emptyDir"]["sizeLimit"].as_str().unwrap().to_string()
        };
        t.shm_mib = Some(512);
        assert_eq!(size(&t, 1024), "512Mi");
        t.shm_mib = Some(4096);
        assert_eq!(size(&t, 1024), "1024Mi", "clamped to the ceiling");
        assert_eq!(size(&t, 65536), "4096Mi", "a raised ceiling takes effect without re-registering");
        assert_eq!(size(&t, 100), "100Mi");
    }

    #[test]
    fn run_as_shm_and_an_egress_profile_compose() {
        let mut t = tool();
        t.run_as = run_as(1000, 1000);
        t.shm_mib = Some(128);
        let p = profile(serde_json::json!({"ping": true, "capabilities": ["NET_RAW"]}));
        let spec = spec_with_egress_for(&t, Some(&p), None, None);
        let pod = &spec["spec"]["template"]["spec"];
        assert_eq!(pod["securityContext"]["runAsUser"], 1000);
        assert_eq!(pod["securityContext"]["fsGroup"], 1000);
        assert_eq!(
            pod["securityContext"]["sysctls"],
            serde_json::json!([{"name": "net.ipv4.ping_group_range", "value": "0 2147483647"}]),
            "the ping range covers every declarable gid"
        );
        assert_eq!(
            pod["containers"][0]["securityContext"]["capabilities"],
            serde_json::json!({"drop": ["ALL"], "add": ["NET_RAW"]})
        );
        assert_eq!(pod["volumes"].as_array().unwrap().last().unwrap()["name"], "shm");
    }

    #[test]
    fn effective_scratch_mib_table() {
        // (requested, ceiling, effective): the default is 256; the explicit value wins below the ceiling; the ceiling wins above.
        for (req, ceiling, want) in [
            (None, 2048, 256),
            (Some(512), 2048, 512),
            (Some(2048), 2048, 2048),
            (Some(4096), 2048, 2048),
            (Some(65536), 2048, 2048),
            (None, 128, 128),     // a ceiling below 256 clamps the default too (S5)
            (Some(64), 128, 64),
            (Some(1), 1, 1),
            (None, 1, 1),
            (Some(0), 2048, 256), // cannot exist (CHECK); treated as the default, never 0Mi
            (Some(-5), 2048, 256),
        ] {
            assert_eq!(effective_scratch_mib(req, ceiling), want, "{req:?} under {ceiling}");
        }
    }

    #[test]
    fn every_tool_job_gets_a_scratch_volume_a_tmp_mount_and_home_and_tmpdir_last() {
        // Positive control with every optional part present, so "last" is not an accident of an empty env.
        let mut t = tool();
        t.uses = kubeclaw_store::registry::Uses { llm: true, ..Default::default() };
        let mut envs = BTreeMap::new();
        envs.insert("ANTHROPIC_BASE_URL".to_string(), "http://broker/kubeclaw-gateway".to_string());
        let spec = spec_json(&t, &envs, true, true);
        let pod = &spec["spec"]["template"]["spec"];
        let volumes = pod["volumes"].as_array().unwrap();
        assert_eq!(volumes[0]["name"], "token", "volumes[0] stays the token");
        assert_eq!(volumes[0]["secret"]["secretName"], "kubeclaw-tool-token-job-1");
        assert_eq!(
            volumes.last().unwrap(),
            &serde_json::json!({"name": "scratch", "emptyDir": {"sizeLimit": "256Mi"}}),
            "disk-backed (no `medium`), sized to the default"
        );
        let c = &pod["containers"][0];
        let mounts = c["volumeMounts"].as_array().unwrap();
        assert_eq!(
            mounts.iter().filter(|m| m["name"] == "scratch").collect::<Vec<_>>(),
            vec![&serde_json::json!({"name": "scratch", "mountPath": "/tmp"})]
        );
        let env = c["env"].as_array().unwrap();
        let n = env.len();
        assert_eq!(env[n - 2], serde_json::json!({"name": "HOME", "value": "/tmp"}));
        assert_eq!(env[n - 1], serde_json::json!({"name": "TMPDIR", "value": "/tmp"}));
        assert!(env.len() > 2, "the earlier entries (base-url, delegation) are still there");
    }

    #[test]
    fn the_scratch_env_wins_over_a_same_named_catalog_env() {
        let mut envs = BTreeMap::new();
        envs.insert("HOME".to_string(), "/root".to_string());
        envs.insert("TMPDIR".to_string(), "/var/tmp".to_string());
        envs.insert("ANTHROPIC_BASE_URL".to_string(), "http://broker/kubeclaw-gateway".to_string());
        let env = spec_json(&tool(), &envs, false, false)["spec"]["template"]["spec"]["containers"][0]["env"]
            .as_array()
            .unwrap()
            .clone();
        for name in ["HOME", "TMPDIR"] {
            let all: Vec<_> = env.iter().filter(|e| e["name"] == name).collect();
            assert_eq!(all.len(), 1, "{name} appears exactly once (no duplicate for admission policies)");
            assert_eq!(all[0]["value"], "/tmp");
        }
        assert!(env.iter().any(|e| e["name"] == "ANTHROPIC_BASE_URL"), "other catalog envs are kept");
        assert_eq!(env.last().unwrap()["name"], "TMPDIR");
    }

    #[test]
    fn the_scratch_size_is_the_default_the_explicit_value_or_the_ceiling() {
        let mut t = tool();
        assert_eq!(scratch_size(&spec_with_ceiling(&t, &BTreeMap::new(), 2048)), "256Mi");
        t.scratch_mib = Some(512);
        assert_eq!(scratch_size(&spec_with_ceiling(&t, &BTreeMap::new(), 2048)), "512Mi");
        t.scratch_mib = Some(4096);
        assert_eq!(scratch_size(&spec_with_ceiling(&t, &BTreeMap::new(), 2048)), "2048Mi", "clamped to the ceiling");
        assert_eq!(scratch_size(&spec_with_ceiling(&t, &BTreeMap::new(), 65536)), "4096Mi", "a raised ceiling takes effect");
    }

    #[test]
    fn a_ceiling_below_the_default_clamps_the_default_too() {
        assert_eq!(scratch_size(&spec_with_ceiling(&tool(), &BTreeMap::new(), 100)), "100Mi");
    }

    #[test]
    fn the_workspace_init_container_gets_no_scratch_mount_and_the_workspace_volume_is_unchanged() {
        let mut t = tool();
        t.needs_workspace = true;
        let mut inv = invocation();
        inv.workspace = format!("/workspace/{}", inv.turn_id);
        let job = build_job_spec(
            "kubeclaw", "job-1", &t, &inv, "job-1-token", &BTreeMap::new(), "10.96.0.53",
            "kubeclaw-coordinator:e2e", Some(1024), false, false,
        )
        .unwrap();
        let v = as_json(&job);
        let pod = &v["spec"]["template"]["spec"];
        let init_mounts = pod["initContainers"][0]["volumeMounts"].as_array().unwrap();
        assert_eq!(init_mounts.len(), 1, "only the workspace mount");
        assert!(init_mounts.iter().all(|m| m["name"] != "scratch"));
        assert!(pod["initContainers"][0]["env"].is_null(), "no HOME/TMPDIR on the init container");
        let volumes = pod["volumes"].as_array().unwrap();
        let names: Vec<&str> = volumes.iter().map(|v| v["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["token", "workspace", "scratch"], "scratch is appended last");
        assert_eq!(
            volumes[1]["emptyDir"]["sizeLimit"],
            serde_json::json!((1024 + 1024 * 1024).to_string()),
            "the workspace sizing contract is untouched"
        );
    }

    #[test]
    fn needs_workspace_true_mounts_an_emptydir_at_workspace() {
        let mut tool = tool();
        tool.needs_workspace = true;
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &tool,
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
        )
        .expect("valid spec");
        let v = as_json(&job);
        let container = &v["spec"]["template"]["spec"]["containers"][0];
        let mounts = container["volumeMounts"].as_array().unwrap();
        assert!(mounts
            .iter()
            .any(|m| m["mountPath"] == serde_json::json!("/workspace")));
    }

    #[test]
    fn needs_workspace_false_mounts_no_workspace_volume() {
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &tool(),
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
        )
        .expect("valid spec");
        let v = as_json(&job);
        let container = &v["spec"]["template"]["spec"]["containers"][0];
        let mounts = container["volumeMounts"].as_array().unwrap();
        assert!(!mounts
            .iter()
            .any(|m| m["mountPath"] == serde_json::json!("/workspace")));
    }

    #[test]
    fn needs_workspace_true_with_attachments_adds_the_hardened_init_container() {
        let mut t = tool();
        t.needs_workspace = true;
        // Mirrors real production shape (`turn/mod.rs`'s
        // `workspace: format!("/workspace/{}", ctx.turn_id.0)`), not the
        // bare "/workspace" the shared `invocation()` fixture uses for
        // every other test in this module -- this is the one test that
        // asserts the exact turn-scoped init-container path (A5), so it
        // needs a turn-scoped `workspace` to assert against.
        let mut inv = invocation();
        inv.workspace = format!("/workspace/{}", inv.turn_id);
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &t,
            &inv,
            "job-1-token",
            &BTreeMap::new(),
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            Some(1024),
            false,
            false,
        )
        .expect("valid spec");
        let v = as_json(&job);
        let init_containers = v["spec"]["template"]["spec"]["initContainers"]
            .as_array()
            .expect("initContainers must be present when attachments exist");
        assert_eq!(init_containers.len(), 1);
        let init = &init_containers[0];
        assert_eq!(init["name"], serde_json::json!("kubeclaw-workspace-init"));
        assert_eq!(init["image"], serde_json::json!("kubeclaw-coordinator:e2e"));
        assert_eq!(
            init["args"],
            serde_json::json!(["unpack-workspace", "/workspace/turn-00000001/attachments"])
        );
        assert_eq!(
            init["securityContext"]["readOnlyRootFilesystem"],
            serde_json::json!(true)
        );
        assert_eq!(
            init["securityContext"]["allowPrivilegeEscalation"],
            serde_json::json!(false)
        );
        assert_eq!(
            init["securityContext"]["capabilities"]["drop"],
            serde_json::json!(["ALL"])
        );
        // R-TA3: requests == limits on both cpu and memory, so this
        // container can never downgrade a tool pod's QoS class away from
        // `Guaranteed` (Kubernetes computes QoS over every container in
        // the pod, init containers included).
        assert_eq!(
            init["resources"]["requests"]["cpu"],
            serde_json::json!("200m")
        );
        assert_eq!(
            init["resources"]["requests"]["memory"],
            serde_json::json!("128Mi")
        );
        assert_eq!(
            init["resources"]["limits"]["cpu"],
            serde_json::json!("200m")
        );
        assert_eq!(
            init["resources"]["limits"]["memory"],
            serde_json::json!("128Mi")
        );
        let mounts = init["volumeMounts"].as_array().unwrap();
        assert_eq!(
            mounts.len(),
            1,
            "no token mount, no base_url_envs mount on the init container"
        );
        assert_eq!(
            mounts[0]["mountPath"],
            serde_json::json!("/workspace/turn-00000001")
        );

        let volumes = v["spec"]["template"]["spec"]["volumes"].as_array().unwrap();
        let workspace_vol = volumes
            .iter()
            .find(|vo| vo["name"] == serde_json::json!("workspace"))
            .unwrap();
        assert_eq!(
            workspace_vol["emptyDir"]["sizeLimit"],
            serde_json::json!((1024 + 1024 * 1024).to_string())
        );
    }

    /// A6/A7: the actual regression guard -- today's two existing tests
    /// (`needs_workspace_true_mounts_an_emptydir_at_workspace`,
    /// `needs_workspace_false_mounts_no_workspace_volume`) never
    /// exercised "needs_workspace: true AND no attachments this call"
    /// at all. This is the common case for any workspace tool called
    /// on a turn with no attachments, and it must add no initContainers
    /// key and no workspace sizeLimit (the scratch volume is the only addition).
    #[test]
    fn needs_workspace_true_with_no_attachments_adds_no_init_container_and_no_size_limit() {
        let mut t = tool();
        t.needs_workspace = true;
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &t,
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
        )
        .expect("valid spec");
        let v = as_json(&job);
        assert!(
            v["spec"]["template"]["spec"]["initContainers"].is_null(),
            "no attachments this call must mean no initContainers at all"
        );
        let volumes = v["spec"]["template"]["spec"]["volumes"].as_array().unwrap();
        let workspace_vol = volumes
            .iter()
            .find(|vo| vo["name"] == serde_json::json!("workspace"))
            .unwrap();
        assert!(
            workspace_vol["emptyDir"].get("sizeLimit").is_none(),
            "no sizeLimit without attachments -- byte-identical to today's plain emptyDir: {{}}"
        );
    }

    /// NetworkPolicy regression guard (A1): adding the init container
    /// must never change the pod's own selector-relevant labels,
    /// serviceAccount posture, or DNS pinning -- re-run the EXISTING
    /// assertions these other tests already make, now against a spec
    /// that also carries the init container.
    #[test]
    fn the_init_container_changes_nothing_about_the_pods_networkpolicy_selectors() {
        let mut t = tool();
        t.needs_workspace = true;
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &t,
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            Some(1024),
            false,
            false,
        )
        .expect("valid spec");
        let v = as_json(&job);
        let pod_spec = &v["spec"]["template"]["spec"];
        let labels = v["spec"]["template"]["metadata"]["labels"].clone();
        assert_eq!(labels["kubeclaw.io/workload"], serde_json::json!("true"));
        assert_eq!(labels["kubeclaw.io/tier"], serde_json::json!("t3"));
        assert_eq!(
            pod_spec["automountServiceAccountToken"],
            serde_json::json!(false)
        );
        assert_eq!(pod_spec["dnsPolicy"], serde_json::json!("None"));
        assert_eq!(
            pod_spec["dnsConfig"]["nameservers"],
            serde_json::json!(["10.96.0.53"])
        );
    }

    /// R99 guard: pin the exact args so a future refactor can't
    /// accidentally drop the subcommand and start the full coordinator
    /// server inside this pod.
    #[test]
    fn the_init_container_always_runs_the_unpack_workspace_subcommand_not_the_bare_binary() {
        let mut t = tool();
        t.needs_workspace = true;
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &t,
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            Some(1),
            false,
            false,
        )
        .expect("valid spec");
        let v = as_json(&job);
        let init = &v["spec"]["template"]["spec"]["initContainers"][0];
        let args = init["args"].as_array().unwrap();
        assert_eq!(args[0], serde_json::json!("unpack-workspace"));
    }

    #[test]
    fn the_pod_pins_the_restricted_dns_ip_instead_of_using_cluster_default_dns() {
        // Regression test (Task 10): the shared workload NetworkPolicy
        // (e2e/manifests/networkpolicy.yaml) only permits DNS egress to
        // the restricted-dns Pod, never to kube-system's kube-dns -- a Job
        // spec with no dnsPolicy/dnsConfig defaults to "ClusterFirst"
        // (kube-dns), so every tool would silently fail to resolve its own
        // TOOL_BASE_URL hostname. Nothing in this file's other spec_tests
        // (none of which touch a live cluster) could ever have caught
        // that; it only showed up once a real turn tried to call a real
        // tool through a real NetworkPolicy.
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &tool(),
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
        )
        .expect("valid spec");
        let v = as_json(&job);
        let pod_spec = &v["spec"]["template"]["spec"];
        assert_eq!(pod_spec["dnsPolicy"], serde_json::json!("None"));
        assert_eq!(
            pod_spec["dnsConfig"]["nameservers"],
            serde_json::json!(["10.96.0.53"])
        );
    }

    #[test]
    fn the_pod_carries_the_workload_label_the_static_networkpolicy_actually_selects_on() {
        // Must match e2e/manifests/networkpolicy.yaml's podSelector exactly:
        //   podSelector:
        //     matchLabels:
        //       kubeclaw.io/workload: "true"
        // A pod matched by *no* NetworkPolicy has unrestricted egress in
        // Kubernetes — not blocked — so this label, not `kubeclaw.io/tier`,
        // is what actually puts a tool Job under any network restriction
        // at all. If either this label or that file's selector changes,
        // the other must change with it.
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &tool(),
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
        )
        .expect("valid spec");
        let v = as_json(&job);
        let labels = v["spec"]["template"]["metadata"]["labels"].clone();
        assert_eq!(labels["kubeclaw.io/workload"], serde_json::json!("true"));
    }

    #[test]
    fn the_job_also_carries_the_t3_tier_and_tool_labels_for_observability() {
        // Not selected on by any NetworkPolicy (see the workload-label test
        // above for the one that is) — these two exist so an operator can
        // find "every T3 pod" or "every pod running tool X" without
        // depending on the security-relevant label.
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &tool(),
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
        )
        .expect("valid spec");
        let v = as_json(&job);
        let labels = v["spec"]["template"]["metadata"]["labels"].clone();
        assert_eq!(labels["kubeclaw.io/tier"], serde_json::json!("t3"));
        assert_eq!(labels["kubeclaw.io/tool"], serde_json::json!("http_get"));
    }

    #[test]
    fn the_pod_never_restarts_and_the_job_never_auto_retries() {
        // Retries are the runner's decision (JobResult::Error is definitive,
        // never a silently-retried call — same rule as the LLM side, Task
        // 3), not Kubernetes'.
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &tool(),
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
        )
        .expect("valid spec");
        let v = as_json(&job);
        assert_eq!(
            v["spec"]["template"]["spec"]["restartPolicy"],
            serde_json::json!("Never")
        );
        assert_eq!(v["spec"]["backoffLimit"], serde_json::json!(0));
    }

    /// The exact Pod status a live cluster emits when `activeDeadlineSeconds`
    /// kills a Job whose container never started (image pull stuck). Captured
    /// verbatim from a minikube run: Kubernetes synthesises a `terminated`
    /// state with `startedAt: null`, so any check of the form
    /// `terminated.is_some()` wrongly concludes the container ran, and
    /// `wait_for_pod` then attaches to a Pod with nothing to attach to --
    /// the apiserver answers the WebSocket upgrade with a 500 and a genuine
    /// tool timeout is misreported as an attach failure.
    #[test]
    fn a_container_killed_before_it_ever_started_has_not_really_run() {
        let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_value(serde_json::json!({
            "status": {
                "phase": "Failed",
                "containerStatuses": [{
                    "name": "tool",
                    "image": "kubeclaw-e2e-nonexistent-image:e2e",
                    "imageID": "",
                    "ready": false,
                    "restartCount": 0,
                    "started": false,
                    "state": {"terminated": {
                        "exitCode": 137,
                        "finishedAt": null,
                        "startedAt": null,
                        "reason": "ContainerStatusUnknown",
                        "message": "The container could not be located when the pod was terminated"
                    }}
                }]
            }
        }))
        .expect("captured Pod JSON should deserialize");
        assert!(
            !container_has_really_run(&pod),
            "a terminated state with startedAt: null means the container never ran"
        );
    }

    /// Positive control for the test above: without this, that assertion
    /// would also pass if `container_has_really_run` had simply stopped
    /// returning true for anything at all.
    #[test]
    fn a_container_that_genuinely_ran_and_exited_has_really_run() {
        let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_value(serde_json::json!({
            "status": {
                "phase": "Succeeded",
                "containerStatuses": [{
                    "name": "tool",
                    "image": "tool-http-get:e2e",
                    "imageID": "docker://sha256:abc",
                    "ready": false,
                    "restartCount": 0,
                    "started": false,
                    "state": {"terminated": {
                        "exitCode": 0,
                        "startedAt": "2026-09-14T10:00:00Z",
                        "finishedAt": "2026-09-14T10:00:02Z",
                        "reason": "Completed"
                    }}
                }]
            }
        }))
        .expect("captured Pod JSON should deserialize");
        assert!(container_has_really_run(&pod));
    }

    /// A still-Pending Pod (the common case this loop waits through) must
    /// not be mistaken for one whose container is up.
    #[test]
    fn a_pending_container_waiting_on_an_image_pull_has_not_really_run() {
        let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_value(serde_json::json!({
            "status": {
                "phase": "Pending",
                "containerStatuses": [{
                    "name": "tool",
                    "image": "kubeclaw-e2e-nonexistent-image:e2e",
                    "imageID": "",
                    "ready": false,
                    "restartCount": 0,
                    "started": false,
                    "state": {"waiting": {"reason": "ImagePullBackOff"}}
                }]
            }
        }))
        .expect("captured Pod JSON should deserialize");
        assert!(!container_has_really_run(&pod));
    }

    /// A running container is the ordinary success path.
    #[test]
    fn a_running_container_has_really_run() {
        let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_value(serde_json::json!({
            "status": {
                "phase": "Running",
                "containerStatuses": [{
                    "name": "tool",
                    "image": "tool-http-get:e2e",
                    "imageID": "docker://sha256:abc",
                    "ready": true,
                    "restartCount": 0,
                    "started": true,
                    "state": {"running": {"startedAt": "2026-09-14T10:00:00Z"}}
                }]
            }
        }))
        .expect("captured Pod JSON should deserialize");
        assert!(container_has_really_run(&pod));
    }

    /// The exact Pod status shape a live cluster produces once the kernel
    /// OOM killer kills a container for exceeding its memory limit
    /// (architecture spec §7.2): a genuine `startedAt` (unlike the
    /// killed-before-it-ever-started case above), `exitCode: 137`, and
    /// `reason: "OOMKilled"`.
    #[test]
    fn terminated_exit_reads_the_oom_killed_reason_and_exit_code() {
        let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_value(serde_json::json!({
            "status": {
                "phase": "Failed",
                "containerStatuses": [{
                    "name": "tool",
                    "image": "tool-http-get:e2e",
                    "imageID": "docker://sha256:abc",
                    "ready": false,
                    "restartCount": 0,
                    "started": false,
                    "state": {"terminated": {
                        "exitCode": 137,
                        "startedAt": "2026-09-14T10:00:00Z",
                        "finishedAt": "2026-09-14T10:00:01Z",
                        "reason": "OOMKilled",
                        "message": "OOMKilled"
                    }}
                }]
            }
        }))
        .expect("captured Pod JSON should deserialize");
        assert_eq!(
            terminated_exit(&pod),
            Some((137, Some("OOMKilled".to_string())))
        );
    }

    /// Positive control: an ordinary successful completion's exit code and
    /// (absent) reason must still come through, not just the OOM case.
    #[test]
    fn terminated_exit_reads_a_normal_completion_too() {
        let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_value(serde_json::json!({
            "status": {
                "phase": "Succeeded",
                "containerStatuses": [{
                    "name": "tool",
                    "image": "tool-http-get:e2e",
                    "imageID": "docker://sha256:abc",
                    "ready": false,
                    "restartCount": 0,
                    "started": false,
                    "state": {"terminated": {
                        "exitCode": 0,
                        "startedAt": "2026-09-14T10:00:00Z",
                        "finishedAt": "2026-09-14T10:00:02Z",
                        "reason": "Completed"
                    }}
                }]
            }
        }))
        .expect("captured Pod JSON should deserialize");
        assert_eq!(
            terminated_exit(&pod),
            Some((0, Some("Completed".to_string())))
        );
    }

    /// A11/r2 concern 1: the discriminator `wait_for_init_container`
    /// polls against. A still-Running init container is the ordinary
    /// "ready to attach and feed" state.
    #[test]
    fn a_running_init_container_is_running_not_terminated() {
        let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_value(serde_json::json!({
            "status": {
                "phase": "Pending",
                "initContainerStatuses": [{
                    "name": "kubeclaw-workspace-init",
                    "image": "kubeclaw-coordinator:e2e",
                    "imageID": "",
                    "ready": false,
                    "restartCount": 0,
                    "started": true,
                    "state": {"running": {"startedAt": "2026-09-30T10:00:00Z"}}
                }]
            }
        }))
        .expect("captured Pod JSON should deserialize");
        assert!(init_container_running(&pod, "kubeclaw-workspace-init"));
        assert_eq!(
            init_container_terminated(&pod, "kubeclaw-workspace-init"),
            None
        );
    }

    /// A11/r2 concern 1, the fast-fail case this wait exists for: a bad
    /// image digest, a `CreateContainerConfigError`, or the
    /// `unpack-workspace` binary crashing on startup all surface as the
    /// init container reaching `terminated` before the coordinator ever
    /// gets to attach. UNLIKE `container_has_really_run`'s `started_at`
    /// discriminator, this must NOT distinguish a synthetic
    /// "killed before it ever ran" terminated state from a genuine
    /// run-then-exit -- both mean "never going to reach Running," so
    /// both must fast-fail here rather than loop out the full outer
    /// timeout.
    #[test]
    fn a_terminated_init_container_is_not_running_and_its_exit_is_reported() {
        let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_value(serde_json::json!({
            "status": {
                "phase": "Pending",
                "initContainerStatuses": [{
                    "name": "kubeclaw-workspace-init",
                    "image": "kubeclaw-coordinator:e2e",
                    "imageID": "",
                    "ready": false,
                    "restartCount": 0,
                    "started": false,
                    "state": {"terminated": {
                        "exitCode": 1,
                        "startedAt": null,
                        "finishedAt": null,
                        "reason": "CreateContainerConfigError",
                        "message": "bad image digest"
                    }}
                }]
            }
        }))
        .expect("captured Pod JSON should deserialize");
        assert!(!init_container_running(&pod, "kubeclaw-workspace-init"));
        assert_eq!(
            init_container_terminated(&pod, "kubeclaw-workspace-init"),
            Some((1, Some("CreateContainerConfigError".to_string())))
        );
    }

    /// A still-waiting init container (the common case this wait polls
    /// through, e.g. an image pull in progress) must not be mistaken for
    /// either Running or Terminated.
    #[test]
    fn a_waiting_init_container_is_neither_running_nor_terminated() {
        let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_value(serde_json::json!({
            "status": {
                "phase": "Pending",
                "initContainerStatuses": [{
                    "name": "kubeclaw-workspace-init",
                    "image": "kubeclaw-coordinator:e2e",
                    "imageID": "",
                    "ready": false,
                    "restartCount": 0,
                    "started": false,
                    "state": {"waiting": {"reason": "ImagePullBackOff"}}
                }]
            }
        }))
        .expect("captured Pod JSON should deserialize");
        assert!(!init_container_running(&pod, "kubeclaw-workspace-init"));
        assert_eq!(
            init_container_terminated(&pod, "kubeclaw-workspace-init"),
            None
        );
    }

    /// Looked up by NAME, not position: a pod's `initContainerStatuses`
    /// entry for a different container must never be mistaken for this
    /// one's state.
    #[test]
    fn init_container_status_is_looked_up_by_name_not_position() {
        let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_value(serde_json::json!({
            "status": {
                "phase": "Pending",
                "initContainerStatuses": [{
                    "name": "some-other-init-container",
                    "image": "other:e2e",
                    "imageID": "",
                    "ready": false,
                    "restartCount": 0,
                    "started": true,
                    "state": {"running": {"startedAt": "2026-09-30T10:00:00Z"}}
                }]
            }
        }))
        .expect("captured Pod JSON should deserialize");
        assert!(!init_container_running(&pod, "kubeclaw-workspace-init"));
        assert_eq!(
            init_container_terminated(&pod, "kubeclaw-workspace-init"),
            None
        );
    }

    /// Fix round 1 (task-3-spec-review.md finding 3): a Terminated state
    /// with `exitCode: 0` must still be reported as Terminated (and not
    /// mistaken for Running) -- the spec review notes this specific race
    /// (the init container reaching EOF/exit 0 before the coordinator
    /// ever observes it Running) is believed unreachable in practice
    /// (`unpack-workspace` blocks on a stdin read only the coordinator's
    /// own attach can satisfy), but the discriminator itself must not
    /// special-case exit code -- `init_container_terminated` reports
    /// whatever exit code the state carries, zero included.
    #[test]
    fn a_terminated_init_container_with_exit_code_zero_is_still_terminated() {
        let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_value(serde_json::json!({
            "status": {
                "phase": "Pending",
                "initContainerStatuses": [{
                    "name": "kubeclaw-workspace-init",
                    "image": "kubeclaw-coordinator:e2e",
                    "imageID": "",
                    "ready": false,
                    "restartCount": 0,
                    "started": false,
                    "state": {"terminated": {
                        "exitCode": 0,
                        "startedAt": null,
                        "finishedAt": "2026-09-30T10:00:01Z",
                        "reason": "Completed"
                    }}
                }]
            }
        }))
        .expect("captured Pod JSON should deserialize");
        assert!(!init_container_running(&pod, "kubeclaw-workspace-init"));
        assert_eq!(
            init_container_terminated(&pod, "kubeclaw-workspace-init"),
            Some((0, Some("Completed".to_string())))
        );
    }

    /// Fix round 1 (task-3-spec-review.md finding 3): the "not yet
    /// present" case -- a freshly-created Pod whose status hasn't been
    /// populated with `initContainerStatuses` at all yet (as opposed to
    /// an entry existing in a `waiting` state). `wait_for_init_container`
    /// must keep polling here, not panic or misclassify.
    #[test]
    fn a_pod_with_no_init_container_statuses_yet_is_neither_running_nor_terminated() {
        let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_value(serde_json::json!({
            "status": {
                "phase": "Pending"
            }
        }))
        .expect("captured Pod JSON should deserialize");
        assert!(!init_container_running(&pod, "kubeclaw-workspace-init"));
        assert_eq!(
            init_container_terminated(&pod, "kubeclaw-workspace-init"),
            None
        );
    }

    /// Final-review finding 1: the actual regression guard. The init
    /// container was fed successfully and later exits non-zero (e.g. an
    /// OS/fs-level fault inside `unpack-workspace`) WHILE the main "tool"
    /// container is still `Waiting: PodInitializing` -- before this fix,
    /// `classify_pod_wait`'s predecessor logic only recognized the main
    /// container's own state, so this fixture would have fallen through
    /// to "keep polling" forever (until the outer per-attempt timeout).
    /// `classify_pod_wait` must instead classify this as
    /// `InitFailedAfterFeed`, carrying the init container's real exit
    /// code/reason.
    #[test]
    fn classify_pod_wait_fast_fails_on_a_post_feed_non_zero_init_exit() {
        let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "kubeclaw-tool-abc-1" },
            "status": {
                "phase": "Pending",
                "initContainerStatuses": [{
                    "name": "kubeclaw-workspace-init",
                    "image": "kubeclaw-coordinator:e2e",
                    "imageID": "",
                    "ready": false,
                    "restartCount": 0,
                    "started": false,
                    "state": {"terminated": {
                        "exitCode": 1,
                        "startedAt": "2026-09-30T10:00:00Z",
                        "finishedAt": "2026-09-30T10:00:01Z",
                        "reason": "Error",
                        "message": "failed to write attachment: no space left on device"
                    }}
                }],
                "containerStatuses": [{
                    "name": "tool",
                    "image": "tool-http-get:e2e",
                    "imageID": "",
                    "ready": false,
                    "restartCount": 0,
                    "started": false,
                    "state": {"waiting": {"reason": "PodInitializing"}}
                }]
            }
        }))
        .expect("captured Pod JSON should deserialize");
        let outcome = classify_pod_wait(&pod, "kubeclaw-workspace-init")
            .expect("classification must not error")
            .expect(
                "a post-feed non-zero init exit must be a terminal outcome, not 'keep polling'",
            );
        match outcome {
            PodWait::InitFailedAfterFeed {
                pod_name,
                exit_code,
                reason,
            } => {
                assert_eq!(pod_name, "kubeclaw-tool-abc-1");
                assert_eq!(exit_code, 1);
                assert_eq!(reason, Some("Error".to_string()));
            }
            PodWait::Running(_) => panic!("must not be classified as Running"),
            PodWait::InstallFailed(_) => panic!("must not be classified as an install failure"),
        }
    }

    /// Positive control for the test above: a Terminated init container
    /// with exit code `0` (the expected success case for a feed that
    /// completed before the main container started) must NOT be a
    /// terminal outcome -- the loop must keep polling for the main
    /// container, exactly as before this fix.
    #[test]
    fn classify_pod_wait_keeps_polling_on_a_post_feed_zero_init_exit() {
        let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "kubeclaw-tool-abc-1" },
            "status": {
                "phase": "Pending",
                "initContainerStatuses": [{
                    "name": "kubeclaw-workspace-init",
                    "image": "kubeclaw-coordinator:e2e",
                    "imageID": "",
                    "ready": false,
                    "restartCount": 0,
                    "started": false,
                    "state": {"terminated": {
                        "exitCode": 0,
                        "startedAt": "2026-09-30T10:00:00Z",
                        "finishedAt": "2026-09-30T10:00:01Z",
                        "reason": "Completed"
                    }}
                }],
                "containerStatuses": [{
                    "name": "tool",
                    "image": "tool-http-get:e2e",
                    "imageID": "",
                    "ready": false,
                    "restartCount": 0,
                    "started": false,
                    "state": {"waiting": {"reason": "PodInitializing"}}
                }]
            }
        }))
        .expect("captured Pod JSON should deserialize");
        assert!(classify_pod_wait(&pod, "kubeclaw-workspace-init")
            .expect("classification must not error")
            .is_none());
    }

    /// Positive control: the ordinary success path (main container
    /// Running, no attachments/init container involved at all) must
    /// still classify as `Running`, unaffected by this fix.
    #[test]
    fn classify_pod_wait_recognizes_the_main_container_running_with_no_init_container_at_all() {
        let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "kubeclaw-tool-abc-1" },
            "status": {
                "phase": "Running",
                "containerStatuses": [{
                    "name": "tool",
                    "image": "tool-http-get:e2e",
                    "imageID": "docker://sha256:abc",
                    "ready": true,
                    "restartCount": 0,
                    "started": true,
                    "state": {"running": {"startedAt": "2026-09-30T10:00:00Z"}}
                }]
            }
        }))
        .expect("captured Pod JSON should deserialize");
        match classify_pod_wait(&pod, "kubeclaw-workspace-init")
            .expect("classification must not error")
            .expect("a running main container must be a terminal outcome")
        {
            PodWait::Running(name) => assert_eq!(name, "kubeclaw-tool-abc-1"),
            PodWait::InitFailedAfterFeed { .. } => {
                panic!("expected Running, got InitFailedAfterFeed")
            }
            PodWait::InstallFailed(_) => panic!("expected Running, got InstallFailed"),
        }
    }

    #[test]
    fn active_deadline_matches_the_tools_declared_timeout() {
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &tool(),
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
        )
        .expect("valid spec");
        let v = as_json(&job);
        assert_eq!(v["spec"]["activeDeadlineSeconds"], serde_json::json!(30));
    }

    #[test]
    fn two_parallel_calls_to_the_same_tool_in_the_same_turn_get_different_job_names() {
        // Opted-in (`parallel_safe`) calls of one model reply run
        // concurrently — two `http_get` calls
        // in one turn are routine, not an edge case. A name derived from
        // `tool.name` + `turn_id` alone (ignoring the per-attempt `job_id`)
        // is identical for both, so the second `jobs.create()` would fail
        // `AlreadyExists` and silently break one of the two calls.
        let job_a = build_job_spec(
            "kubeclaw",
            "job-aaaaaaaa-1111-1111-1111-111111111111",
            &tool(),
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
        )
        .expect("valid spec");
        let job_b = build_job_spec(
            "kubeclaw",
            "job-bbbbbbbb-2222-2222-2222-222222222222",
            &tool(),
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
        )
        .expect("valid spec");
        assert_ne!(
            job_a.metadata.name, job_b.metadata.name,
            "two Jobs for the same tool and turn but different job_ids must not collide"
        );
    }

    #[test]
    fn a_long_tool_name_still_produces_distinct_valid_job_names_for_different_job_ids() {
        // `manifest-tool.schema.json`'s tool-name pattern (`^[a-z0-9_]+$`)
        // has no `maxLength`, so a long tool name is accepted by the
        // registry today. A tail-truncating job_name() cuts whatever's
        // appended last first — here, job_part, the one thing that
        // distinguishes two parallel calls — once "kubeclaw-tool-" (14
        // chars) plus the tool name alone reaches the 63-char limit, i.e.
        // a tool name of ~49 characters or more. This tool name is well
        // past that threshold specifically to pin the case that regressed.
        let mut long_named_tool = tool();
        long_named_tool.name = "a".repeat(55);

        let job_a = build_job_spec(
            "kubeclaw",
            "job-aaaaaaaa-1111-1111-1111-111111111111",
            &long_named_tool,
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
        )
        .expect("valid spec");
        let job_b = build_job_spec(
            "kubeclaw",
            "job-bbbbbbbb-2222-2222-2222-222222222222",
            &long_named_tool,
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
        )
        .expect("valid spec");

        let name_a = job_a.metadata.name.expect("job_a must have a name");
        let name_b = job_b.metadata.name.expect("job_b must have a name");
        assert_ne!(
            name_a, name_b,
            "a long tool name must not truncate away the job_id suffix that keeps parallel calls unique"
        );

        // Positive control: both names must still be valid Kubernetes
        // object names, not just "different from each other" — an empty
        // string and a one-character string are also "different".
        for name in [&name_a, &name_b] {
            assert!(
                name.len() <= 63,
                "job name {name:?} exceeds the 63-char DNS-1123 limit"
            );
            assert!(
                name.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
                "job name {name:?} contains characters outside [a-z0-9-]"
            );
            assert!(
                name.chars().next().unwrap().is_ascii_alphanumeric()
                    && name.chars().last().unwrap().is_ascii_alphanumeric(),
                "job name {name:?} must start and end with an alphanumeric character"
            );
        }
    }
}

#[cfg(test)]
mod completion_tests {
    use super::*;
    use crate::jobs::{BgObservation, JobResult};

    #[test]
    fn a_zero_exit_with_valid_json_stdout_is_ok() {
        let result = interpret_completion(0, None, "{\"content\":[],\"isError\":false}", "");
        assert_eq!(
            result,
            JobResult::Ok(serde_json::json!({"content": [], "isError": false}))
        );
    }

    #[test]
    fn a_zero_exit_with_non_json_stdout_is_still_an_error_carrying_the_stderr_tail() {
        // A well-behaved exit code does not excuse garbage output (spec §6.2,
        // pinned by `conformance/tool`'s identical rule).
        let result = interpret_completion(0, None, "not json at all", "panic: something broke");
        assert_eq!(
            result,
            JobResult::Error {
                exit_code: 0,
                stderr_tail: "panic: something broke".to_string()
            }
        );
    }

    #[test]
    fn a_nonzero_exit_is_an_error_regardless_of_stdout_content() {
        let result = interpret_completion(1, None, "{\"content\":[],\"isError\":false}", "oops");
        assert_eq!(
            result,
            JobResult::Error {
                exit_code: 1,
                stderr_tail: "oops".to_string()
            }
        );
    }

    #[test]
    fn stderr_is_truncated_to_its_tail_not_returned_in_full() {
        let long_stderr = (1..=100)
            .map(|n| format!("line{n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let result = interpret_completion(1, None, "", &long_stderr);
        match result {
            JobResult::Error { stderr_tail, .. } => {
                assert!(
                    !stderr_tail.contains("line1\n"),
                    "the tail must not include early lines"
                );
                assert!(
                    stderr_tail.contains("line100"),
                    "the tail must include the last line"
                );
            }
            other => panic!("expected Error, got {other:?}"),
        }
    }

    /// Architecture spec §7.2's "Job timeout / OOM" failure mode: a
    /// container killed by the kernel OOM killer exits 137 with reason
    /// `OOMKilled`, and its own stderr rarely says why (`SIGKILL` gives the
    /// tool no chance to log a last word) -- the model must still be told
    /// it was a memory kill, not left with a bare "tool exited 137: ".
    #[test]
    fn an_oom_killed_container_names_the_memory_kill_to_the_model() {
        let result = interpret_completion(137, Some("OOMKilled"), "", "");
        match result {
            JobResult::Error {
                exit_code,
                stderr_tail,
            } => {
                assert_eq!(exit_code, 137);
                assert!(
                    stderr_tail.contains("OOMKilled")
                        && stderr_tail.to_lowercase().contains("memory"),
                    "stderr_tail must name the OOM kill for the model to see: {stderr_tail:?}"
                );
            }
            other => panic!("expected Error, got {other:?}"),
        }
    }

    /// Positive control for the test above: the same exit code (137 is also
    /// what a plain `kill -9` produces) with no `OOMKilled` reason must NOT
    /// get the memory-kill wording -- proving that wording is conditioned
    /// on the reason, not a blanket rewrite for any exit-137.
    #[test]
    fn a_137_exit_with_no_oom_reason_gets_the_plain_message() {
        let result = interpret_completion(137, None, "", "signal: killed");
        assert_eq!(
            result,
            JobResult::Error {
                exit_code: 137,
                stderr_tail: "signal: killed".to_string()
            }
        );
    }

    use std::collections::VecDeque;
    use std::sync::Mutex;

    const EVICTION_MESSAGE: &str = "Pod ephemeral local storage usage exceeds the total limit of containers 8Mi.";

    /// A pod shaped like the live ones: optional pod-level `reason`/`message`, optional REAL terminated container state.
    fn pod_with(phase: &str, reason: Option<&str>, message: Option<&str>, terminated: Option<(i32, &str)>) -> Pod {
        let mut v = serde_json::json!({"metadata": {"name": "p1"}, "status": {"phase": phase}});
        if let Some(r) = reason {
            v["status"]["reason"] = serde_json::json!(r);
        }
        if let Some(m) = message {
            v["status"]["message"] = serde_json::json!(m);
        }
        if let Some((code, why)) = terminated {
            v["status"]["containerStatuses"] = serde_json::json!([{
                "name": "tool", "ready": false, "restartCount": 0, "image": "i", "imageID": "",
                "state": {"terminated": {"exitCode": code, "reason": why,
                                          "startedAt": "2026-10-25T00:00:00Z", "finishedAt": "2026-10-25T00:00:01Z"}}
            }]);
        }
        serde_json::from_value(v).unwrap()
    }

    /// Failed+Evicted whose only container state is the SYNTHETIC one (no `startedAt`): the kubelet never ran the container
    /// to a recorded end.
    fn evicted_synthetic() -> Pod {
        let mut v = serde_json::to_value(pod_with("Failed", Some("Evicted"), Some(EVICTION_MESSAGE), None)).unwrap();
        v["status"]["containerStatuses"] = serde_json::json!([{
            "name": "tool", "ready": false, "restartCount": 0, "image": "i", "imageID": "",
            "state": {"terminated": {"exitCode": 137, "reason": "ContainerStatusUnknown"}}
        }]);
        serde_json::from_value(v).unwrap()
    }

    /// A getter that replays `pods` in order and then repeats the last one; counts its calls.
    fn scripted(pods: Vec<Pod>) -> (impl FnMut() -> std::future::Ready<Result<Pod, kube::Error>>, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let q = Mutex::new(VecDeque::from(pods));
        let c = calls.clone();
        (
            move || {
                c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut q = q.lock().unwrap();
                let p = if q.len() > 1 { q.pop_front().unwrap() } else { q.front().unwrap().clone() };
                std::future::ready(Ok(p))
            },
            calls,
        )
    }

    const FAST: Duration = Duration::from_millis(1);

    #[test]
    fn pod_evicted_reads_phase_failed_and_reason_evicted_and_nothing_else() {
        // Failed + Evicted with a real terminated state.
        assert_eq!(
            pod_evicted(&pod_with("Failed", Some("Evicted"), Some(EVICTION_MESSAGE), Some((137, "Error")))),
            Some(EVICTION_MESSAGE.to_string())
        );
        // Failed + Evicted, synthetic container state only.
        assert_eq!(pod_evicted(&evicted_synthetic()), Some(EVICTION_MESSAGE.to_string()));
        // No message: the empty string, still evicted.
        assert_eq!(pod_evicted(&pod_with("Failed", Some("Evicted"), None, None)), Some(String::new()));
        // Failed for another reason, with and without a terminated state.
        assert_eq!(pod_evicted(&pod_with("Failed", Some("NodeShutdown"), Some("x"), None)), None);
        assert_eq!(pod_evicted(&pod_with("Failed", None, None, Some((1, "Error")))), None);
        // Succeeded, Running (even with a stray reason), Pending.
        assert_eq!(pod_evicted(&pod_with("Succeeded", None, None, Some((0, "Completed")))), None);
        assert_eq!(pod_evicted(&pod_with("Running", Some("Evicted"), Some("x"), None)), None);
        assert_eq!(pod_evicted(&pod_with("Pending", None, None, None)), None);
        // A pod with no status at all.
        let bare: Pod = serde_json::from_value(serde_json::json!({"metadata": {"name": "p"}})).unwrap();
        assert_eq!(pod_evicted(&bare), None);
    }

    #[tokio::test]
    async fn wait_for_pod_exit_returns_evicted_when_the_reason_lands_before_the_terminated_state() {
        // Evicted on the first poll with only the synthetic state (exit 137) -> Evicted, never Exited.
        let (get, calls) = scripted(vec![evicted_synthetic()]);
        let got = wait_for_pod_exit(get, FAST, Duration::from_millis(50)).await.unwrap();
        assert_eq!(got, PodExit::Evicted { exit_code: 137, message: EVICTION_MESSAGE.into() });
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        // Evicted with NO container status at all: the exit code defaults to 137.
        let (get, _) = scripted(vec![pod_with("Failed", Some("Evicted"), Some("m"), None)]);
        assert_eq!(
            wait_for_pod_exit(get, FAST, Duration::from_millis(50)).await.unwrap(),
            PodExit::Evicted { exit_code: 137, message: "m".into() }
        );
        // Evicted WITH a real terminated state: eviction is checked BEFORE the terminated state, and keeps its exit code.
        let (get, _) = scripted(vec![pod_with("Failed", Some("Evicted"), Some("m"), Some((0, "Completed")))]);
        assert_eq!(
            wait_for_pod_exit(get, FAST, Duration::from_millis(50)).await.unwrap(),
            PodExit::Evicted { exit_code: 0, message: "m".into() }
        );
    }

    #[tokio::test]
    async fn wait_for_pod_exit_catches_an_eviction_that_lands_after_the_terminated_state() {
        // The kubelet wrote the container's terminated state first (phase still Running), the Evicted reason a poll later.
        let (get, _) = scripted(vec![
            pod_with("Running", None, None, Some((0, "Completed"))),
            pod_with("Running", None, None, Some((0, "Completed"))),
            pod_with("Failed", Some("Evicted"), Some(EVICTION_MESSAGE), Some((0, "Completed"))),
        ]);
        assert_eq!(
            wait_for_pod_exit(get, FAST, Duration::from_millis(500)).await.unwrap(),
            PodExit::Evicted { exit_code: 0, message: EVICTION_MESSAGE.into() }
        );
    }

    #[tokio::test]
    async fn wait_for_pod_exit_returns_a_finished_pod_without_a_second_poll() {
        // A normal exit (phase already Succeeded / Failed-not-evicted) pays no settle delay.
        for (phase, code, why) in [("Succeeded", 0, "Completed"), ("Failed", 1, "Error")] {
            let (get, calls) = scripted(vec![pod_with(phase, None, None, Some((code, why)))]);
            let got = wait_for_pod_exit(get, Duration::from_secs(60), Duration::from_secs(60)).await.unwrap();
            assert_eq!(got, PodExit::Exited { exit_code: code, reason: Some(why.into()) }, "{phase}");
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1, "{phase}: one poll");
        }
        // OOMKilled keeps its reason (the existing OOM text depends on it).
        let (get, _) = scripted(vec![pod_with("Failed", None, None, Some((137, "OOMKilled")))]);
        assert_eq!(
            wait_for_pod_exit(get, FAST, FAST).await.unwrap(),
            PodExit::Exited { exit_code: 137, reason: Some("OOMKilled".into()) }
        );
    }

    #[tokio::test]
    async fn wait_for_pod_exit_gives_up_after_the_settle_window_on_a_pod_that_stays_running() {
        // Terminated container, pod kept Running by something else: after the settle window it is a normal exit.
        let (get, calls) = scripted(vec![pod_with("Running", None, None, Some((0, "Completed")))]);
        let started = std::time::Instant::now();
        let got = wait_for_pod_exit(get, FAST, Duration::from_millis(40)).await.unwrap();
        assert_eq!(got, PodExit::Exited { exit_code: 0, reason: Some("Completed".into()) });
        assert!(started.elapsed() >= Duration::from_millis(40), "the whole window was used");
        assert!(started.elapsed() < Duration::from_secs(5), "and it ended");
        assert!(calls.load(std::sync::atomic::Ordering::SeqCst) > 2, "it re-read the pod during the window");
    }

    #[tokio::test]
    async fn wait_for_pod_exit_waits_for_a_terminated_state_and_propagates_a_get_error() {
        // Not yet terminated -> keeps polling; then terminated and finished.
        let (get, calls) = scripted(vec![
            pod_with("Running", None, None, None),
            pod_with("Running", None, None, None),
            pod_with("Succeeded", None, None, Some((0, "Completed"))),
        ]);
        assert_eq!(
            wait_for_pod_exit(get, FAST, FAST).await.unwrap(),
            PodExit::Exited { exit_code: 0, reason: Some("Completed".into()) }
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 3);
        // An apiserver error is an Err (the caller maps it to tool_job_failed), never a guessed exit.
        let err = wait_for_pod_exit(
            || std::future::ready(Err::<Pod, kube::Error>(kube::Error::LinesCodecMaxLineLengthExceeded)),
            FAST,
            FAST,
        )
        .await;
        assert!(err.is_err());
    }

    #[test]
    fn an_evicted_pod_is_an_error_even_with_exit_zero_and_valid_json_stdout() {
        // The reference tool traps SIGTERM and exits 0 with valid JSON: the exit code and stdout say success.
        let out = r#"{"echoed":null,"slept":3}"#;
        let r = interpret_pod_exit(PodExit::Evicted { exit_code: 0, message: EVICTION_MESSAGE.into() }, out);
        assert_eq!(
            r,
            JobResult::Error {
                exit_code: 0,
                stderr_tail: format!("killed: evicted ({EVICTION_MESSAGE})\n{out}"),
            }
        );
        // Positive control: the same exit code and stdout WITHOUT the eviction is a success.
        let ok = interpret_pod_exit(PodExit::Exited { exit_code: 0, reason: Some("Completed".into()) }, out);
        assert_eq!(ok, JobResult::Ok(serde_json::json!({"echoed": null, "slept": 3})));
        // Non-zero exit and the exit code are carried; the tail is the last 50 lines.
        let many = (0..80).map(|i| format!("line{i}")).collect::<Vec<_>>().join("\n");
        let r = interpret_pod_exit(PodExit::Evicted { exit_code: 137, message: "m".into() }, &many);
        let JobResult::Error { exit_code, stderr_tail } = r else { panic!("not an error") };
        assert_eq!(exit_code, 137);
        assert!(stderr_tail.starts_with("killed: evicted (m)\n"), "{stderr_tail}");
        assert!(stderr_tail.contains("line79") && !stderr_tail.contains("line10\n"), "{stderr_tail}");
        // An ordinary exit still goes through interpret_completion (the OOM text is unchanged).
        assert_eq!(
            interpret_pod_exit(PodExit::Exited { exit_code: 137, reason: Some("OOMKilled".into()) }, "x"),
            interpret_completion(137, Some("OOMKilled"), "x", "x")
        );
    }

    fn event(pod: &str, kind: &str, reason: &str, message: Option<&str>) -> k8s_openapi::api::core::v1::Event {
        let mut v = serde_json::json!({
            "involvedObject": {"kind": kind, "name": pod},
            "reason": reason,
            "type": "Warning",
            "metadata": {"name": "e"},
        });
        if let Some(m) = message {
            v["message"] = m.into();
        }
        serde_json::from_value(v).unwrap()
    }

    const KUBELET_MESSAGE: &str = "Usage of EmptyDir volume \"scratch\" exceeds the limit \"8Mi\". ";

    #[test]
    fn eviction_event_message_reads_only_an_evicted_event_of_this_pod() {
        let ev = event("p", "Pod", "Evicted", Some(KUBELET_MESSAGE));
        assert_eq!(
            eviction_event_message(&[ev], "p"),
            Some("Usage of EmptyDir volume \"scratch\" exceeds the limit \"8Mi\".".to_string())
        );
        assert_eq!(eviction_event_message(&[event("p", "Pod", "Killing", Some("x"))], "p"), None);
        assert_eq!(eviction_event_message(&[event("other", "Pod", "Evicted", Some("x"))], "p"), None);
        assert_eq!(eviction_event_message(&[event("p", "Node", "Evicted", Some("x"))], "p"), None);
        assert_eq!(eviction_event_message(&[event("p", "Pod", "Evicted", None)], "p"), Some(String::new()));
        assert_eq!(eviction_event_message(&[], "p"), None);
        // The first match wins.
        let two = [event("p", "Pod", "Evicted", Some("first")), event("p", "Pod", "Evicted", Some("second"))];
        assert_eq!(eviction_event_message(&two, "p"), Some("first".to_string()));
    }

    #[test]
    fn with_eviction_event_turns_only_an_exited_pod_into_an_eviction() {
        let exited = || PodExit::Exited { exit_code: 0, reason: Some("Completed".into()) };
        assert_eq!(
            with_eviction_event(exited(), Some("m".into())),
            PodExit::Evicted { exit_code: 0, message: "m".into() }
        );
        assert_eq!(with_eviction_event(exited(), None), exited());
        let evicted = PodExit::Evicted { exit_code: 137, message: "status".into() };
        assert_eq!(
            with_eviction_event(PodExit::Evicted { exit_code: 137, message: "status".into() }, Some("m".into())),
            evicted
        );
        // An exit-0 evicted tool with valid JSON stdout is an error, not a success.
        let out = r#"{"echoed":null,"slept":3}"#;
        let r = interpret_pod_exit(with_eviction_event(exited(), Some("m".into())), out);
        let JobResult::Error { stderr_tail, .. } = r else { panic!("not an error") };
        assert!(stderr_tail.starts_with("killed: evicted ("), "{stderr_tail}");
    }

    #[test]
    fn finished_but_evicted_only_changes_a_finished_observation() {
        let finished = || BgObservation::Finished { exit_code: 0, reason: Some("Completed".into()), fed: true };
        assert_eq!(finished_but_evicted(finished(), Some("m")), BgObservation::PodLost);
        assert_eq!(finished_but_evicted(finished(), None), finished());
        let running = BgObservation::Running { fed: true };
        assert_eq!(finished_but_evicted(running.clone(), Some("m")), running);
    }
}

#[cfg(test)]
mod workspace_failed_tests {
    use super::*;
    use crate::jobs::{JobResult, ToolInvocation, ToolManifestRow};

    fn tool() -> ToolManifestRow {
        ToolManifestRow {
            sandbox: None,
            volumes: Vec::new(),
        requires_approval: false,
        parallel_safe: false,
        user_services: false,
            uses: Default::default(),
            name: "workspace_tool".to_string(),
            image: "example.com/tool@sha256:3333333333333333333333333333333333333333333333333333333333333333".to_string(),
            description: "needs a workspace".to_string(),
            args_json_schema: serde_json::json!({}),
            credentials: vec![],
            resources: serde_json::json!({}),
            timeout_seconds: 30,
            needs_workspace: true,
            identity_claims: None,
            background_deadline_seconds: None,
            background_reporting: false,
            scratch_mib: None,
            run_as: None,
            shm_mib: None,
            exec: None,
        }
    }

    fn invocation() -> ToolInvocation {
        ToolInvocation {
            exec_spec: None,
            mounts: Vec::new(),
            job_id: None,
            tool: "workspace_tool".to_string(),
            arguments: serde_json::json!({}),
            turn_id: "turn-00000001".to_string(),
            workspace: "/workspace/turn-00000001".to_string(),
        }
    }

    /// R-TA4 (fix round 1): ANY workspace-prep failure (not a real
    /// container exit) must produce the fixed, opaque shape -- never the
    /// real cause's text, which is Debug-escaped to the server log only.
    #[test]
    fn workspace_failed_produces_the_fixed_opaque_job_result() {
        let result = workspace_failed(
            "job-1",
            &tool(),
            &invocation(),
            anyhow::anyhow!("apiserver connection refused: a secret internal detail"),
        );
        assert_eq!(
            result,
            JobResult::Error {
                exit_code: 1,
                stderr_tail: "the tool's workspace could not be prepared".to_string(),
            }
        );
    }

    /// Positive control: two different causes must still map to the
    /// IDENTICAL opaque result -- proving the message is fixed, not a
    /// passthrough of `cause`'s own text under a different name.
    #[test]
    fn workspace_failed_is_identical_regardless_of_the_specific_cause() {
        let a = workspace_failed("job-1", &tool(), &invocation(), anyhow::anyhow!("cause A"));
        let b = workspace_failed("job-1", &tool(), &invocation(), anyhow::anyhow!("cause B"));
        assert_eq!(a, b);
    }
}

#[cfg(test)]
mod tool_job_failed_tests {
    use super::*;
    use crate::jobs::{JobResult, ToolInvocation, ToolManifestRow};

    fn tool() -> ToolManifestRow {
        ToolManifestRow {
            sandbox: None,
            volumes: Vec::new(),
        requires_approval: false,
        parallel_safe: false,
        user_services: false,
            uses: Default::default(),
            name: "http_get".to_string(),
            image: "example.com/tool@sha256:4444444444444444444444444444444444444444444444444444444444444444".to_string(),
            description: "fetches a URL".to_string(),
            args_json_schema: serde_json::json!({}),
            credentials: vec![],
            resources: serde_json::json!({}),
            timeout_seconds: 30,
            needs_workspace: false,
            identity_claims: None,
            background_deadline_seconds: None,
            background_reporting: false,
            scratch_mib: None,
            run_as: None,
            shm_mib: None,
            exec: None,
        }
    }

    fn invocation() -> ToolInvocation {
        ToolInvocation {
            exec_spec: None,
            mounts: Vec::new(),
            job_id: None,
            tool: "http_get".to_string(),
            arguments: serde_json::json!({}),
            turn_id: "turn-00000001".to_string(),
            workspace: "/workspace/turn-00000001".to_string(),
        }
    }

    /// The drift test of spec 4.3: every platform failure text is classified, and each text is built through its REAL
    /// producer, so renaming a text in one place cannot silently turn `tool_unavailable` into `tool_error`.
    #[test]
    fn every_platform_failure_text_is_classified_through_its_real_producer() {
        use crate::turn::failure::{from_job_result, FailureCode as F};
        let cause = || anyhow::anyhow!("cause");
        assert_eq!(from_job_result(&tool_job_failed("j", &tool(), &invocation(), cause())), Some(F::ToolUnavailable));
        assert_eq!(from_job_result(&workspace_failed("j", &tool(), &invocation(), cause())), Some(F::ToolUnavailable));
        let too_large = log_read_to_result(0, None, Ok("x".repeat(BACKGROUND_LOG_LIMIT_BYTES + 1)), BACKGROUND_LOG_LIMIT_BYTES).unwrap();
        assert_eq!(from_job_result(&too_large), Some(F::ToolUnavailable));
        let bad = kube::Error::FromUtf8(String::from_utf8(vec![b'o', b'k', 0xFF]).unwrap_err());
        assert_eq!(from_job_result(&log_read_to_result(0, None, Err(bad), BACKGROUND_LOG_LIMIT_BYTES).unwrap()), Some(F::ToolUnavailable));
        let oom = interpret_completion(137, Some("OOMKilled"), "", "tail");
        assert_eq!(from_job_result(&oom), Some(F::ToolResourceLimit));
        let evicted = interpret_pod_exit(PodExit::Evicted { exit_code: 137, message: "Usage of EmptyDir".into() }, "log");
        assert_eq!(from_job_result(&evicted), Some(F::ToolResourceLimit));
        // positive controls: a plain non-zero exit and a bad-output exit 0 are the tool's own error
        assert_eq!(from_job_result(&interpret_completion(2, None, "", "disk full")), Some(F::ToolError));
        assert_eq!(from_job_result(&interpret_completion(0, None, "not json", "boom")), Some(F::ToolError));
        // a kill WITHOUT the OOM reason is not a resource limit (`kill -9` by the tool itself)
        assert_eq!(from_job_result(&interpret_completion(137, None, "", "")), Some(F::ToolError));
    }

    /// Task 1: ANY main-container infrastructure failure (not a real
    /// container exit) must produce the fixed, opaque shape -- never the
    /// real cause's text, which is Debug-escaped to the server log only.
    #[test]
    fn a_sandbox_row_name_with_an_underscore_gives_a_dns_1123_job_name() {
        let job = job_name("sandbox-a_b-c", "turn-123456789", "job-123456789");
        assert!(job.starts_with("kubeclaw-tool-sandbox-a-b-c-") && job.len() <= 63, "{job}");
        assert!(job.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-') && !job.ends_with('-'), "{job}");
        let long = job_name(&format!("sandbox-{}", "a_".repeat(20)), "turn-123456789", "job-123456789");
        assert!(long.len() <= 63 && !long.contains('_'), "{long}");
    }

    #[test]
    fn a_runner_refusal_has_a_fixed_marker_text() {
        let r = sandbox_refused("j", &tool(), &invocation(), anyhow::anyhow!("x"), crate::jobs::SANDBOX_REFUSED);
        assert_eq!(r, JobResult::Error { exit_code: 1, stderr_tail: crate::jobs::SANDBOX_REFUSED.to_string() });
    }

    #[test]
    fn tool_job_failed_produces_the_fixed_opaque_job_result() {
        let result = tool_job_failed(
            "job-1",
            &tool(),
            &invocation(),
            anyhow::anyhow!("apiserver connection refused: a secret internal detail"),
        );
        assert_eq!(
            result,
            JobResult::Error {
                exit_code: 1,
                stderr_tail: "the tool could not be run".to_string(),
            }
        );
    }

    /// Positive control: two different causes must still map to the
    /// IDENTICAL opaque result -- proving the message is fixed, not a
    /// passthrough of `cause`'s own text under a different name.
    #[test]
    fn tool_job_failed_is_identical_regardless_of_the_specific_cause() {
        let a = tool_job_failed("job-1", &tool(), &invocation(), anyhow::anyhow!("cause A"));
        let b = tool_job_failed("job-1", &tool(), &invocation(), anyhow::anyhow!("cause B"));
        assert_eq!(a, b);
    }

    /// Distinct from `workspace_failed`'s own opaque text -- a model (or a
    /// test) reading the stderr tail must be able to tell "the workspace
    /// couldn't be prepared" apart from "the main container couldn't run,"
    /// even though neither carries a real exit code.
    #[test]
    fn tool_job_failed_text_differs_from_workspace_failed_text() {
        let main = tool_job_failed("job-1", &tool(), &invocation(), anyhow::anyhow!("x"));
        let workspace = workspace_failed("job-1", &tool(), &invocation(), anyhow::anyhow!("x"));
        assert_ne!(main, workspace);
    }
}

#[cfg(test)]
mod mock_apiserver_tests {
    //! Fix round 1 (R-G1-2 #3): closes the mutation gap the spec review
    //! found -- `kube::Client::new(service, ns)` (kube 0.95) accepts any
    //! `tower::Service`, so these tests build a REAL `K8sJobRunner` over a
    //! fake, non-cluster apiserver and call the private `attempt` method
    //! directly, asserting the opaque per-call `JobResult::Error` this fix
    //! exists to produce. `attempt`/`run_and_collect` issue their apiserver
    //! calls strictly SEQUENTIALLY, never concurrently, for one call -- a
    //! plain call-counter, not request parsing, is enough to pick exactly
    //! which call in the sequence fails.

    use super::*;
    use crate::jobs::{JobResult, ToolInvocation, ToolManifestRow};
    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn tool() -> ToolManifestRow {
        ToolManifestRow {
            sandbox: None,
            volumes: Vec::new(),
        requires_approval: false,
        parallel_safe: false,
        user_services: false,
            uses: Default::default(),
            name: "http_get".to_string(),
            image: "example.com/tool@sha256:5555555555555555555555555555555555555555555555555555555555555555".to_string(),
            description: "fetches a URL".to_string(),
            args_json_schema: serde_json::json!({}),
            credentials: vec![],
            resources: serde_json::json!({}),
            timeout_seconds: 30,
            needs_workspace: false,
            identity_claims: None,
            background_deadline_seconds: None,
            background_reporting: false,
            scratch_mib: None,
            run_as: None,
            shm_mib: None,
            exec: None,
        }
    }

    fn invocation() -> ToolInvocation {
        ToolInvocation {
            exec_spec: None,
            mounts: Vec::new(),
            job_id: None,
            tool: "http_get".to_string(),
            arguments: serde_json::json!({}),
            turn_id: "turn-00000001".to_string(),
            workspace: "/workspace/turn-00000001".to_string(),
        }
    }

    /// One scripted response per apiserver call this test cares about, in
    /// call order. `EchoRequest` succeeds, echoing the just-posted request
    /// body back as the response -- valid for every `create` this runner
    /// issues, since the exact bytes it just serialized obviously
    /// deserialize back into the same type. `Fail` fails with the given
    /// HTTP status and an empty body, which is what drives the
    /// `?`-conversion sites under test. A call past the end of the script
    /// (in practice: `JobCleanupGuard`'s own best-effort `delete`s, fired
    /// from a detached `tokio::spawn` task on `Drop`, whose `Result` is
    /// always discarded by the guard itself) gets a benign empty success
    /// rather than panicking -- that cleanup is a real, expected part of
    /// every one of these paths, not a test bug to catch.
    enum MockResponse {
        EchoRequest,
        Fail(u16),
    }

    /// Builds a `kube::Client` over a fake, in-process apiserver, plus the
    /// call counter so each test can assert exactly how many calls were
    /// made -- the positive-control half of every assertion below: proving
    /// the opaque failure fired at the SPECIFIC call this test targets,
    /// not earlier (which would mean the test is vacuous) or never
    /// (which would mean the conversion didn't fire at all).
    fn mock_client(script: Vec<MockResponse>) -> (kube::Client, Arc<AtomicUsize>) {
        let (client, calls, _) = mock_client_recording(script);
        (client, calls)
    }

    /// Request bodies (in call order) the mock apiserver received.
    type Bodies = Arc<std::sync::Mutex<Vec<Bytes>>>;

    fn mock_client_recording(
        script: Vec<MockResponse>,
    ) -> (kube::Client, Arc<AtomicUsize>, Bodies) {
        let bodies: Bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
        let bodies_for_svc = bodies.clone();
        let script = Arc::new(script);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_svc = calls.clone();
        let svc = tower::service_fn(move |req: http::Request<kube::client::Body>| {
            let script = script.clone();
            let calls = calls_for_svc.clone();
            let bodies_for_svc = bodies_for_svc.clone();
            async move {
                let idx = calls.fetch_add(1, Ordering::SeqCst);
                let (status, body_bytes): (u16, Bytes) = match script.get(idx) {
                    Some(MockResponse::EchoRequest) => {
                        let bytes = req
                            .into_body()
                            .collect()
                            .await
                            .expect("reading the mock request body")
                            .to_bytes();
                        bodies_for_svc.lock().unwrap().push(bytes.clone());
                        (200, bytes)
                    }
                    Some(MockResponse::Fail(code)) => (*code, Bytes::new()),
                    // Past the scripted calls: the guard's own cleanup
                    // deletes, whose Result the guard discards -- see
                    // `MockResponse`'s own doc comment.
                    None => (200, Bytes::new()),
                };
                let resp = http::Response::builder()
                    .status(status)
                    .header("content-type", "application/json")
                    .body(Full::new(body_bytes))
                    .expect("building the mock response");
                Ok::<_, std::convert::Infallible>(resp)
            }
        });
        (
            kube::Client::new(svc, "kubeclaw".to_string()),
            calls,
            bodies,
        )
    }

    fn runner(client: kube::Client) -> K8sJobRunner {
        runner_with_catalog(client, Catalog::default())
    }

    fn catalog_entry(id: &str, envs: &[(&str, &str)]) -> kubeclaw_broker::CatalogEntry {
        kubeclaw_broker::CatalogEntry {
            websocket: false,
            id: id.to_string(),
            destination: kubeclaw_broker::Destination::Host {
                host: "x.svc.cluster.local".into(),
                port: 80,
            },
            scheme: Default::default(),
            position: kubeclaw_broker::CredentialPosition::Header,
            base_url_envs: envs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            credential_ref: None,
        }
    }

    fn runner_with_catalog(client: kube::Client, catalog: Catalog) -> K8sJobRunner {
        K8sJobRunner::new(
            client,
            "kubeclaw".to_string(),
            KeyRing::generate("k1"),
            catalog,
            "10.96.0.53".to_string(),
            "kubeclaw-coordinator:test".to_string(),
        )
    }

    fn principal() -> PrincipalId {
        PrincipalId(uuid::Uuid::new_v4())
    }

    fn assert_opaque_tool_failure(result: anyhow::Result<JobResult>) {
        assert_eq!(
            result.expect("a main-container infra failure must not propagate as Err"),
            JobResult::Error {
                exit_code: 1,
                stderr_tail: "the tool could not be run".to_string(),
            }
        );
    }

    /// Covers conversion #1 (fix round 1, R-G1-2): `resolve_base_url_envs`
    /// erroring (a tool declaring a credential with no matching catalog
    /// entry) fails only this tool call. A config failure creates NOTHING:
    /// the env resolution runs before the token Secret is created.
    #[tokio::test]
    async fn resolve_base_url_envs_error_fails_only_this_tool_call() {
        let (client, calls) = mock_client(vec![MockResponse::EchoRequest]);
        let runner = runner(client);
        let mut t = tool();
        t.credentials = vec!["no-such-credential".to_string()];

        let result = runner
            .attempt(&t, &invocation(), &principal(), &[], None, None)
            .await;
        assert_opaque_tool_failure(result);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "a catalog config failure must not create the token Secret"
        );
    }

    /// Covers conversion #2 (fix round 1, R-G1-2): the capability token
    /// Secret's own `create` failing fails only this tool call -- the
    /// same apiserver Create class as `jobs.create`, not an
    /// identity/authz-scoped failure.
    #[tokio::test]
    async fn secrets_create_error_fails_only_this_tool_call() {
        let (client, calls) = mock_client(vec![MockResponse::Fail(500)]);
        let runner = runner(client);

        let result = runner
            .attempt(&tool(), &invocation(), &principal(), &[], None, None)
            .await;
        assert_opaque_tool_failure(result);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "must fail on the very first apiserver call"
        );
    }

    /// Covers the pre-existing conversion this round's reviewer flagged as
    /// mutation-untested: `jobs.create` failing fails only this tool call.
    /// The Secret create (call #0) must succeed first.
    #[tokio::test]
    async fn jobs_create_error_fails_only_this_tool_call() {
        let (client, calls) = mock_client(vec![MockResponse::EchoRequest, MockResponse::Fail(500)]);
        let runner = runner(client);

        let result = runner
            .attempt(&tool(), &invocation(), &principal(), &[], None, None)
            .await;
        assert_opaque_tool_failure(result);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "must reach the Job create (call #2) after the Secret create succeeds"
        );
    }

    /// Covers `wait_for_pod` erroring (an apiserver `list` failure) --
    /// both the Secret create and the Job create must succeed first.
    #[tokio::test]
    async fn wait_for_pod_list_error_fails_only_this_tool_call() {
        let (client, calls) = mock_client(vec![
            MockResponse::EchoRequest,
            MockResponse::EchoRequest,
            MockResponse::Fail(500),
        ]);
        let runner = runner(client);

        let result = runner
            .attempt(&tool(), &invocation(), &principal(), &[], None, None)
            .await;
        assert_opaque_tool_failure(result);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            3,
            "must reach the pod list (call #3) after both creates succeed"
        );
    }

    fn llm_tool() -> ToolManifestRow {
        let mut t = tool();
        t.uses = kubeclaw_store::registry::Uses {
            llm: true,
            capabilities: vec![],
            ..Default::default()
        };
        t
    }

    fn gateway_catalog() -> Catalog {
        Catalog {
            entries: vec![catalog_entry(
                "kubeclaw-gateway",
                &[("ANTHROPIC_BASE_URL", "http://b/kubeclaw-gateway")],
            )],
        }
    }

    /// Spec §3.5: the per-job Secret carries an `identity` key only when one is passed, and
    /// the Job spec never contains the token.
    #[tokio::test]
    async fn the_secret_carries_the_identity_and_the_job_spec_never_contains_it() {
        let script = || {
            vec![
                MockResponse::EchoRequest,
                MockResponse::EchoRequest,
                MockResponse::Fail(500),
            ]
        };
        let (client, _calls, bodies) = mock_client_recording(script());
        let mut t = tool();
        t.identity_claims =
            Some(serde_json::from_value(serde_json::json!({"email": true})).unwrap());
        let _ = runner(client)
            .attempt(&t, &invocation(), &principal(), &[], None, Some("itok"))
            .await;
        let bodies = bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 2, "Secret create then Job create");
        let secret: serde_json::Value = serde_json::from_slice(&bodies[0]).unwrap();
        assert_eq!(secret["stringData"]["identity"], "itok");
        assert!(secret["stringData"]["token"].is_string());
        assert!(secret["stringData"].get("delegation").is_none());
        let job: serde_json::Value = serde_json::from_slice(&bodies[1]).unwrap();
        let mounts = job["spec"]["template"]["spec"]["containers"][0]["volumeMounts"]
            .as_array()
            .unwrap()
            .clone();
        assert!(mounts
            .iter()
            .any(|m| m["mountPath"] == "/var/run/kubeclaw/identity"));
        assert!(
            !String::from_utf8_lossy(&bodies[1]).contains("itok"),
            "the token is only ever in the Secret"
        );
        // positive control: no identity passed -> no key, no mount
        let (client, _calls, bodies) = mock_client_recording(script());
        let _ = runner(client)
            .attempt(&tool(), &invocation(), &principal(), &[], None, None)
            .await;
        let bodies = bodies.lock().unwrap().clone();
        let secret: serde_json::Value = serde_json::from_slice(&bodies[0]).unwrap();
        assert!(secret["stringData"].get("identity").is_none());
        let job: serde_json::Value = serde_json::from_slice(&bodies[1]).unwrap();
        assert!(
            !job["spec"]["template"]["spec"]["containers"][0]["volumeMounts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["mountPath"] == "/var/run/kubeclaw/identity")
        );
    }

    /// F8: the per-job Secret carries a `delegation` key only when one is
    /// passed, and the Job's env wires `ANTHROPIC_API_KEY` to it by
    /// `secretKeyRef` plus `ANTHROPIC_BASE_URL` from the gateway entry.
    #[tokio::test]
    async fn the_secret_carries_the_delegation_and_the_job_env_references_it() {
        let script = || {
            vec![
                MockResponse::EchoRequest,
                MockResponse::EchoRequest,
                MockResponse::Fail(500),
            ]
        };
        let (client, _calls, bodies) = mock_client_recording(script());
        let runner = runner_with_catalog(client, gateway_catalog());
        let _ = runner
            .attempt(
                &llm_tool(),
                &invocation(),
                &principal(),
                &[],
                Some("dtok"),
                None,
            )
            .await;
        let bodies = bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 2, "Secret create then Job create");
        let secret: serde_json::Value = serde_json::from_slice(&bodies[0]).unwrap();
        assert_eq!(secret["stringData"]["delegation"], "dtok");
        assert!(secret["stringData"]["token"].is_string());
        let job: serde_json::Value = serde_json::from_slice(&bodies[1]).unwrap();
        let container = &job["spec"]["template"]["spec"]["containers"][0];
        let env = container["env"].as_array().unwrap();
        let key = env
            .iter()
            .find(|e| e["name"] == "ANTHROPIC_API_KEY")
            .expect("ANTHROPIC_API_KEY");
        assert_eq!(
            key["valueFrom"]["secretKeyRef"]["name"],
            secret["metadata"]["name"]
        );
        assert_eq!(key["valueFrom"]["secretKeyRef"]["key"], "delegation");
        assert!(key.get("value").is_none());
        assert!(env.iter().any(
            |e| e["name"] == "ANTHROPIC_BASE_URL" && e["value"] == "http://b/kubeclaw-gateway"
        ));
        assert!(!String::from_utf8_lossy(&bodies[1]).contains("dtok"));

        // Positive control: no delegation passed -> no key, no env, no mount.
        let (client, _calls, bodies) = mock_client_recording(script());
        let runner = runner_with_catalog(client, gateway_catalog());
        let _ = runner
            .attempt(&llm_tool(), &invocation(), &principal(), &[], None, None)
            .await;
        let bodies = bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 2);
        let secret: serde_json::Value = serde_json::from_slice(&bodies[0]).unwrap();
        assert!(secret["stringData"].get("delegation").is_none());
        assert!(secret["stringData"]["token"].is_string());
        let job: serde_json::Value = serde_json::from_slice(&bodies[1]).unwrap();
        let container = &job["spec"]["template"]["spec"]["containers"][0];
        assert!(!container["env"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["name"] == "ANTHROPIC_API_KEY"));
    }

    #[test]
    fn gateway_base_url_envs_missing_entry_is_an_error() {
        let err = gateway_base_url_envs(&Catalog::default()).unwrap_err();
        assert!(err.to_string().contains("kubeclaw-gateway"));
        // positive control
        let envs = gateway_base_url_envs(&gateway_catalog()).unwrap();
        assert_eq!(envs["ANTHROPIC_BASE_URL"], "http://b/kubeclaw-gateway");
    }

    /// A `uses.llm` tool with no gateway entry fails only this call, before
    /// any Secret is created (positive control: with the entry it goes on to
    /// the Secret and Job creates).
    #[tokio::test]
    async fn missing_gateway_entry_fails_only_this_tool_call() {
        let (client, calls) = mock_client(vec![MockResponse::EchoRequest]);
        let result = runner(client)
            .attempt(
                &llm_tool(),
                &invocation(),
                &principal(),
                &[],
                Some("d"),
                None,
            )
            .await;
        assert_opaque_tool_failure(result);
        assert_eq!(calls.load(Ordering::SeqCst), 0, "no Secret create");

        let (client, calls) = mock_client(vec![MockResponse::EchoRequest, MockResponse::Fail(500)]);
        let result = runner_with_catalog(client, gateway_catalog())
            .attempt(
                &llm_tool(),
                &invocation(),
                &principal(),
                &[],
                Some("d"),
                None,
            )
            .await;
        assert_opaque_tool_failure(result);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "control reaches Job create"
        );
    }

    /// Carried from Task 4 review: a declared credential and the gateway
    /// entry setting the SAME env key at run time must fail the call, not
    /// silently pick one.
    #[tokio::test]
    async fn a_credential_and_the_gateway_setting_the_same_env_key_fails_the_call() {
        let collide = Catalog {
            entries: vec![
                catalog_entry(
                    "kubeclaw-gateway",
                    &[("ANTHROPIC_BASE_URL", "http://b/kubeclaw-gateway")],
                ),
                catalog_entry("anthropic", &[("ANTHROPIC_BASE_URL", "http://b/anthropic")]),
            ],
        };
        let mut t = llm_tool();
        t.credentials = vec!["anthropic".to_string()];
        let (client, calls) = mock_client(vec![MockResponse::EchoRequest, MockResponse::Fail(500)]);
        let result = runner_with_catalog(client, collide)
            .attempt(&t, &invocation(), &principal(), &[], Some("d"), None)
            .await;
        assert_opaque_tool_failure(result);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "fails before the Secret create"
        );

        // Positive control: a different key does not collide.
        let ok = Catalog {
            entries: vec![
                catalog_entry(
                    "kubeclaw-gateway",
                    &[("ANTHROPIC_BASE_URL", "http://b/kubeclaw-gateway")],
                ),
                catalog_entry("anthropic", &[("OTHER_BASE_URL", "http://b/anthropic")]),
            ],
        };
        let (client, calls) = mock_client(vec![MockResponse::EchoRequest, MockResponse::Fail(500)]);
        let result = runner_with_catalog(client, ok)
            .attempt(&t, &invocation(), &principal(), &[], Some("d"), None)
            .await;
        assert_opaque_tool_failure(result);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "control reaches Job create"
        );
    }

    /// The gateway operations a tool can declare via `uses.<op>`, with the base-URL env each gets.
    const GATEWAY_OPS: [(&str, &str); 2] = [
        ("embeddings", "KUBECLAW_EMBEDDINGS_BASE_URL"),
        ("chat", "KUBECLAW_CHAT_BASE_URL"),
    ];

    /// A tool declaring exactly `uses.<op>`.
    fn op_tool(op: &str) -> ToolManifestRow {
        let mut t = tool();
        t.uses = kubeclaw_store::registry::Uses {
            embeddings: op == "embeddings",
            chat: op == "chat",
            ..Default::default()
        };
        t
    }

    /// A13/clarification 11: `uses.attachments` alone gives the Job the delegation (secretKeyRef) and KUBECLAW_GATEWAY_URL
    /// (the gateway root), and no other gateway env; a tool without it gets neither.
    #[tokio::test]
    async fn an_attachments_tool_job_gets_the_gateway_url_and_the_delegation_and_nothing_else() {
        let script = || vec![MockResponse::EchoRequest, MockResponse::EchoRequest, MockResponse::Fail(500)];
        let env_of = |bodies: &Bodies| {
            let b = bodies.lock().unwrap().clone();
            let job: serde_json::Value = serde_json::from_slice(&b[1]).unwrap();
            job["spec"]["template"]["spec"]["containers"][0]["env"].as_array().unwrap().clone()
        };
        let mut with = tool();
        with.uses = kubeclaw_store::registry::Uses { attachments: true, ..Default::default() };
        let (client, _calls, bodies) = mock_client_recording(script());
        let _ = runner_with_catalog(client, gateway_catalog())
            .attempt(&with, &invocation(), &principal(), &[], Some("dtok"), None)
            .await;
        let env = env_of(&bodies);
        assert!(env.iter().any(|e| e["name"] == "KUBECLAW_GATEWAY_URL" && e["value"] == "http://b/kubeclaw-gateway"), "{env:?}");
        assert!(env.iter().any(|e| e["name"] == "KUBECLAW_DELEGATION_TOKEN" && e["valueFrom"]["secretKeyRef"]["key"] == "delegation"));
        assert!(!env.iter().any(|e| ["ANTHROPIC_API_KEY", "ANTHROPIC_BASE_URL", "KUBECLAW_EMBEDDINGS_BASE_URL", "KUBECLAW_CHAT_BASE_URL"]
            .iter().any(|n| e["name"] == *n)));
        assert!(!String::from_utf8_lossy(&bodies.lock().unwrap()[1]).contains("dtok"), "token only in the Secret");
        // Control / golden: the identical tool without the flag carries none of it.
        let (client, _calls, bodies) = mock_client_recording(script());
        let _ = runner_with_catalog(client, gateway_catalog())
            .attempt(&tool(), &invocation(), &principal(), &[], Some("dtok"), None)
            .await;
        let env = env_of(&bodies);
        assert!(!env.iter().any(|e| e["name"] == "KUBECLAW_GATEWAY_URL" || e["name"] == "KUBECLAW_DELEGATION_TOKEN"), "{env:?}");
    }

    /// R2 (embeddings) and chat spec §3.9: the Job `attempt` builds for an embeddings-only or a
    /// chat-only tool carries the computed gateway URL, the delegation by secretKeyRef and no
    /// ANTHROPIC env; a tool declaring BOTH operations gets both URLs from the one derivation;
    /// control: a `uses.llm` tool gets the reverse.
    #[tokio::test]
    async fn a_gateway_op_tool_job_gets_the_computed_gateway_url_and_no_anthropic_env() {
        let script = || {
            vec![
                MockResponse::EchoRequest,
                MockResponse::EchoRequest,
                MockResponse::Fail(500),
            ]
        };
        let env_of = |bodies: &Bodies| {
            let b = bodies.lock().unwrap().clone();
            let job: serde_json::Value = serde_json::from_slice(&b[1]).unwrap();
            job["spec"]["template"]["spec"]["containers"][0]["env"]
                .as_array()
                .unwrap()
                .clone()
        };
        let mut both = op_tool("chat");
        both.uses.embeddings = true;
        let mut cases: Vec<(ToolManifestRow, Vec<&str>)> = GATEWAY_OPS
            .iter()
            .map(|(op, url)| (op_tool(op), vec![*url]))
            .collect();
        cases.push((both, GATEWAY_OPS.iter().map(|(_, url)| *url).collect()));
        for (tool, want) in cases {
            let (client, _calls, bodies) = mock_client_recording(script());
            let _ = runner_with_catalog(client, gateway_catalog())
                .attempt(&tool, &invocation(), &principal(), &[], Some("dtok"), None)
                .await;
            let env = env_of(&bodies);
            for n in &want {
                assert!(
                    env.iter()
                        .any(|e| e["name"] == *n && e["value"] == "http://b/kubeclaw-gateway"),
                    "{n}: {env:?}"
                );
            }
            for (_, url) in GATEWAY_OPS {
                assert_eq!(
                    env.iter().any(|e| e["name"] == url),
                    want.contains(&url),
                    "{url}: only a declared operation gets its URL"
                );
            }
            assert!(env.iter().any(|e| e["name"] == "KUBECLAW_DELEGATION_TOKEN"
                && e["valueFrom"]["secretKeyRef"]["key"] == "delegation"));
            assert!(!env
                .iter()
                .any(|e| e["name"] == "ANTHROPIC_BASE_URL" || e["name"] == "ANTHROPIC_API_KEY"));
            assert!(
                !String::from_utf8_lossy(&bodies.lock().unwrap()[1]).contains("dtok"),
                "token only in the Secret"
            );
        }
        let (client, _calls, bodies) = mock_client_recording(script());
        let _ = runner_with_catalog(client, gateway_catalog())
            .attempt(
                &llm_tool(),
                &invocation(),
                &principal(),
                &[],
                Some("dtok"),
                None,
            )
            .await;
        let env = env_of(&bodies);
        assert!(env.iter().any(|e| e["name"] == "ANTHROPIC_BASE_URL"));
        assert!(!env
            .iter()
            .any(|e| GATEWAY_OPS.iter().any(|(_, u)| e["name"] == *u)
                || e["name"] == "KUBECLAW_DELEGATION_TOKEN"));
    }

    /// A missing gateway entry, or one without ANTHROPIC_BASE_URL, fails only this call for an
    /// embeddings tool and a chat tool alike: the Job `attempt` fails opaquely BEFORE any Secret is
    /// created; the derivation's message names the `uses` key; positive control: with the entry the
    /// same tool reaches the Secret and Job creates.
    #[tokio::test]
    async fn a_gateway_op_tool_without_a_gateway_base_url_fails_only_this_call() {
        for (op, _) in GATEWAY_OPS {
            for catalog in [
                Catalog { entries: vec![] },
                Catalog {
                    entries: vec![catalog_entry(
                        "kubeclaw-gateway",
                        &[("OTHER_BASE_URL", "http://b/x")],
                    )],
                },
            ] {
                let (client, calls) =
                    mock_client(vec![MockResponse::EchoRequest, MockResponse::Fail(500)]);
                assert_opaque_tool_failure(
                    runner_with_catalog(client, catalog.clone())
                        .attempt(
                            &op_tool(op),
                            &invocation(),
                            &principal(),
                            &[],
                            Some("d"),
                            None,
                        )
                        .await,
                );
                assert_eq!(calls.load(Ordering::SeqCst), 0, "{op}: no Secret create");
                let err = gateway_operation_base_url(&catalog, &format!("uses.{op}"))
                    .unwrap_err()
                    .to_string();
                assert!(err.contains("kubeclaw-gateway"), "{err}");
            }
            let err = gateway_operation_base_url(&Catalog { entries: vec![] }, &format!("uses.{op}"))
                .unwrap_err()
                .to_string();
            assert!(err.contains(&format!("uses.{op}")), "{err}");
            // positive control: with the entry it goes on to the Secret and Job creates
            let (client, calls) =
                mock_client(vec![MockResponse::EchoRequest, MockResponse::Fail(500)]);
            assert_opaque_tool_failure(
                runner_with_catalog(client, gateway_catalog())
                    .attempt(
                        &op_tool(op),
                        &invocation(),
                        &principal(),
                        &[],
                        Some("d"),
                        None,
                    )
                    .await,
            );
            assert_eq!(
                calls.load(Ordering::SeqCst),
                2,
                "{op}: control reaches Job create"
            );
            assert_eq!(
                gateway_operation_base_url(&gateway_catalog(), &format!("uses.{op}")).unwrap(),
                "http://b/kubeclaw-gateway"
            );
        }
    }

    #[tokio::test]
    async fn background_reporting_adds_the_gateway_url_only_and_names_itself_when_the_entry_is_missing() {
        let (client, _) = mock_client(vec![]);
        let runner = runner_with_catalog(client, gateway_catalog());
        let mut t = tool();
        t.background_deadline_seconds = Some(60);
        t.background_reporting = true;
        let envs = runner.resolved_envs(&t, &ServiceGrant::default()).unwrap();
        assert_eq!(envs.get("KUBECLAW_GATEWAY_URL").map(String::as_str), Some("http://b/kubeclaw-gateway"));
        for other in ["KUBECLAW_EMBEDDINGS_BASE_URL", "KUBECLAW_CHAT_BASE_URL", "ANTHROPIC_BASE_URL"] {
            assert!(!envs.contains_key(other), "{other}: reporting alone adds only the gateway URL");
        }
        // control: a plain tool gets none
        assert!(!runner.resolved_envs(&tool(), &ServiceGrant::default()).unwrap().contains_key("KUBECLAW_GATEWAY_URL"));
        // missing entry: the reporting text; with uses.attachments declared too, the attachments text wins (checked first)
        let (client, _) = mock_client(vec![]);
        let empty = runner_with_catalog(client, Catalog { entries: vec![] });
        let err = empty.resolved_envs(&t, &ServiceGrant::default()).unwrap_err().to_string();
        assert_eq!(err, "tool declares background.reporting but the catalog has no 'kubeclaw-gateway' entry");
        t.uses.attachments = true;
        let err = empty.resolved_envs(&t, &ServiceGrant::default()).unwrap_err().to_string();
        assert!(err.contains("uses.attachments"), "{err}");
        // both declared with the entry present: ONE url (the map insert is idempotent)
        let (client, _) = mock_client(vec![]);
        let both = runner_with_catalog(client, gateway_catalog()).resolved_envs(&t, &ServiceGrant::default()).unwrap();
        assert_eq!(both.get("KUBECLAW_GATEWAY_URL").map(String::as_str), Some("http://b/kubeclaw-gateway"));
    }

    /// A9: the Job env wires `ANTHROPIC_API_KEY` to the delegation Secret by
    /// `secretKeyRef`; a catalog entry whose `base_url_envs` also sets that name
    /// would produce a duplicate env entry, so the tool is refused before any
    /// Secret exists.
    #[tokio::test]
    async fn a_base_url_env_named_anthropic_api_key_is_refused_before_any_create() {
        let catalog = |key: &str| Catalog {
            entries: vec![
                catalog_entry(
                    "kubeclaw-gateway",
                    &[("ANTHROPIC_BASE_URL", "http://b/kubeclaw-gateway")],
                ),
                catalog_entry("anthropic", &[(key, "http://b/anthropic")]),
            ],
        };
        let mut t = llm_tool();
        t.credentials = vec!["anthropic".to_string()];
        // Positive control: an ordinary key reaches the Secret and Job creates.
        let (client, calls) = mock_client(vec![MockResponse::EchoRequest, MockResponse::Fail(500)]);
        let result = runner_with_catalog(client, catalog("OTHER_BASE_URL"))
            .attempt(&t, &invocation(), &principal(), &[], Some("d"), None)
            .await;
        assert_opaque_tool_failure(result);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "control reaches Job create"
        );

        // All five reserved names, written out LITERALLY (never the constant: a mutant that shrinks
        // `RESERVED_DELEGATION_ENVS` must die here), for an llm tool AND an embeddings tool.
        let mut e = op_tool("embeddings");
        e.credentials = vec!["anthropic".to_string()];
        // positive control for the embeddings tool: an ordinary key reaches Job create
        let (client, calls) = mock_client(vec![MockResponse::EchoRequest, MockResponse::Fail(500)]);
        assert_opaque_tool_failure(
            runner_with_catalog(client, catalog("OTHER_BASE_URL"))
                .attempt(&e, &invocation(), &principal(), &[], Some("d"), None)
                .await,
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "control reaches Job create"
        );
        for reserved in [
            "ANTHROPIC_API_KEY",
            "KUBECLAW_DELEGATION_TOKEN",
            "KUBECLAW_EMBEDDINGS_BASE_URL",
            "KUBECLAW_CHAT_BASE_URL",
            "KUBECLAW_GATEWAY_URL",
        ] {
            for tool in [&t, &e] {
                let (client, calls) =
                    mock_client(vec![MockResponse::EchoRequest, MockResponse::Fail(500)]);
                assert_opaque_tool_failure(
                    runner_with_catalog(client, catalog(reserved))
                        .attempt(tool, &invocation(), &principal(), &[], Some("d"), None)
                        .await,
                );
                assert_eq!(
                    calls.load(Ordering::SeqCst),
                    0,
                    "{reserved}: refused before any create"
                );
            }
        }
    }

    fn a_grant(descriptor: kubeclaw_broker::token::SvcDescriptor) -> crate::jobs::ServiceGrant {
        let mut g = crate::jobs::ServiceGrant::default();
        g.service_ids.push("crm".to_string());
        g.envs.insert(
            "KUBECLAW_SERVICE_CRM_URL".to_string(),
            format!("http://broker.test:8443/s/{}", descriptor.id),
        );
        g.descriptors.push(descriptor);
        g
    }

    fn a_descriptor(owner: Option<uuid::Uuid>) -> kubeclaw_broker::token::SvcDescriptor {
        kubeclaw_broker::token::SvcDescriptor {
            id: uuid::Uuid::new_v4(),
            owner,
            host: "crm.acme.test".to_string(),
            port: 443,
            path_prefix: String::new(),
            position: kubeclaw_broker::token::ServicePosition::Bearer,
            secret: kubeclaw_broker::token::SvcSecret::Managed {
                key: "k".to_string(),
            },
            template: false,
        }
    }

    /// The token Secret the Job mounts carries the signed descriptors, the principal, and only the STATIC credentials in `creds`.
    #[tokio::test]
    async fn the_token_secret_carries_the_descriptors_and_leaves_service_names_out_of_creds() {
        let (client, _calls, bodies) =
            mock_client_recording(vec![MockResponse::EchoRequest, MockResponse::Fail(500)]);
        let ring = KeyRing::generate("k1");
        let runner = K8sJobRunner::new(
            client,
            "kubeclaw".to_string(),
            ring.clone(),
            Catalog::default(),
            "10.96.0.53".to_string(),
            "kubeclaw-coordinator:test".to_string(),
        );
        let p = principal();
        let d = a_descriptor(Some(p.0));
        let mut t = tool();
        t.credentials = vec!["crm".to_string()];
        let result = runner
            .attempt_with(&t, &invocation(), &p, &[], None, None, &a_grant(d.clone()))
            .await;
        assert_opaque_tool_failure(result); // the Job create is scripted to fail; the Secret create was the first call
        let secret: serde_json::Value = serde_json::from_slice(&bodies.lock().unwrap()[0]).unwrap();
        let token = secret["stringData"]["token"]
            .as_str()
            .expect("the token Secret carries a token");
        let claims = ring.verify(token).unwrap();
        assert_eq!(claims.svc, vec![d]);
        assert_eq!(claims.pri, p.0.to_string());
        assert!(
            claims.creds.is_empty(),
            "a service name is a descriptor, never a catalog credential id: {:?}",
            claims.creds
        );
        let now = chrono::Utc::now().timestamp();
        assert!(
            claims.svc_exp > now && claims.svc_exp <= now + 900 && claims.svc_exp <= claims.exp
        );
        assert!(
            (claims.exp - now - (t.timeout_seconds as i64 + TIMEOUT_SLACK.as_secs() as i64)).abs()
                <= 5,
            "the foreground token keeps timeout + slack"
        );
    }

    #[tokio::test]
    async fn resolved_envs_folds_service_envs_skips_service_ids_and_refuses_collisions() {
        let mut catalog = Catalog::default();
        catalog.entries.push(catalog_entry(
            "brave",
            &[("BRAVE_BASE_URL", "http://broker/brave")],
        ));
        let (client, _) = mock_client(vec![]);
        let runner = runner_with_catalog(client, catalog);
        let mut t = tool();
        t.credentials = vec!["brave".to_string(), "crm".to_string()];
        let grant = a_grant(a_descriptor(None));
        let envs = runner.resolved_envs(&t, &grant).unwrap();
        assert_eq!(
            envs.get("BRAVE_BASE_URL").map(String::as_str),
            Some("http://broker/brave")
        );
        assert!(envs["KUBECLAW_SERVICE_CRM_URL"].starts_with("http://broker.test:8443/s/"));
        // Without the grant the dangling name is still the old catalog error (the skip is by grant, not blanket).
        assert!(runner.resolved_envs(&t, &Default::default()).is_err());
        // A service env that collides with a catalog env, or names a reserved env, is refused.
        let mut clash = grant.clone();
        clash
            .envs
            .insert("BRAVE_BASE_URL".to_string(), "x".to_string());
        assert!(runner.resolved_envs(&t, &clash).is_err());
        let mut reserved = grant.clone();
        reserved
            .envs
            .insert("KUBECLAW_DELEGATION_TOKEN".to_string(), "x".to_string());
        assert!(runner.resolved_envs(&t, &reserved).is_err());
    }
}

#[cfg(test)]
mod background_tests {
    use super::*;
    use crate::jobs::{BgObservation, JobResult, ToolInvocation, ToolManifestRow};
    use serde_json::{json, Value};
    use std::collections::BTreeMap;

    const TASK: &str = "0b0f6a52-1111-4222-8333-444455556666";

    fn tid() -> TaskId {
        TaskId(uuid::Uuid::parse_str(TASK).unwrap())
    }

    fn tool() -> ToolManifestRow {
        ToolManifestRow {
            sandbox: None,
            volumes: Vec::new(),
        requires_approval: false,
        parallel_safe: false,
        user_services: false,
            uses: Default::default(),
            name: "scan_site".to_string(),
            image: "example.com/scan@sha256:1111111111111111111111111111111111111111111111111111111111111111".to_string(),
            description: "scans".to_string(),
            args_json_schema: json!({}),
            credentials: vec![],
            resources: json!({}),
            timeout_seconds: 30,
            needs_workspace: false,
            identity_claims: None,
            background_deadline_seconds: Some(14_400),
            background_reporting: false,
            scratch_mib: None,
            run_as: None,
            shm_mib: None,
            exec: None,
        }
    }

    fn inv() -> ToolInvocation {
        ToolInvocation {
            exec_spec: None,
            mounts: Vec::new(),
            job_id: None,
            tool: "scan_site".into(),
            arguments: json!({}),
            turn_id: "turn-1".into(),
            workspace: "/workspace/turn-1".into(),
        }
    }

    fn spec(bg: Option<&BackgroundSpec>) -> Value {
        let job = build_job_spec_with(
            "ns",
            TASK,
            &tool(),
            &inv(),
            &bg_secret_name(tid()),
            &BTreeMap::new(),
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
            bg,
            crate::config::DEFAULT_TOOL_SCRATCH_MAX_MIB,
            crate::config::DEFAULT_TOOL_SHM_MAX_MIB,
            None,
            None,
        )
        .unwrap();
        serde_json::to_value(job).unwrap()
    }

    fn bgspec(d: u64) -> BackgroundSpec {
        BackgroundSpec {
            task_id: TASK.to_string(),
            deadline_seconds: d,
        }
    }

    #[test]
    fn the_job_spec_uses_the_effective_deadline_not_timeout_seconds() {
        let j = spec(Some(&bgspec(14_400)));
        assert_eq!(
            j["spec"]["activeDeadlineSeconds"], 14_400,
            "the effective deadline, NOT timeout_seconds (30)"
        );
        assert_eq!(j["spec"]["ttlSecondsAfterFinished"], 3600);
        assert_eq!(j["spec"]["backoffLimit"], 0);
        for d in [1u64, 604_800] {
            assert_eq!(
                spec(Some(&bgspec(d)))["spec"]["activeDeadlineSeconds"],
                d,
                "boundary {d}"
            );
        }
        // Positive control: the foreground spec is unchanged (timeout_seconds, no TTL, no Job labels).
        let fg = spec(None);
        assert_eq!(fg["spec"]["activeDeadlineSeconds"], 30);
        assert!(fg["spec"].get("ttlSecondsAfterFinished").is_none());
        assert!(fg["metadata"].get("labels").is_none());
    }

    #[tokio::test]
    async fn both_runner_paths_clamp_with_the_runner_ceiling() {
        // Foreground (`attempt`) and background (`start_background`) both build the Job with the runner's ceiling.
        let size_in = |bodies: &[(String, String, bytes::Bytes)]| -> String {
            let (_, _, body) = bodies
                .iter()
                .find(|(m, p, _)| m == "POST" && path_of(p).ends_with("/jobs"))
                .expect("the Job create was attempted");
            let job: Value = serde_json::from_slice(body).unwrap();
            job["spec"]["template"]["spec"]["volumes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|v| v["name"] == "scratch")
                .unwrap()["emptyDir"]["sizeLimit"]
                .as_str()
                .unwrap()
                .to_string()
        };
        // background
        let (client, seen) = route_client(|method, path, _| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/jobs") => (500, status_json(500)),
            _ => (404, status_json(404)),
        });
        let _ = runner(client).with_scratch_max_mib(64).start_background(&start_req()).await;
        assert_eq!(size_in(&seen.lock().unwrap()), "64Mi", "background: the 256 MiB default clamped to 64");
        // foreground
        let (client, seen) = route_client(|method, path, _| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/jobs") => (500, status_json(500)),
            ("POST", p) if p.ends_with("/secrets") => (201, "{}".to_string()),
            _ => (404, status_json(404)),
        });
        let mut t = tool();
        t.scratch_mib = Some(4096);
        let _ = runner(client)
            .with_scratch_max_mib(1024)
            .attempt(&t, &inv(), &PrincipalId(uuid::Uuid::nil()), &[], None, None)
            .await;
        assert_eq!(size_in(&seen.lock().unwrap()), "1024Mi", "foreground: 4096 clamped to the ceiling");
    }

    #[tokio::test]
    async fn both_runner_paths_clamp_shm_with_the_runner_ceiling() {
        let shm_in = |bodies: &[(String, String, bytes::Bytes)]| -> String {
            let (_, _, body) = bodies
                .iter()
                .find(|(m, p, _)| m == "POST" && path_of(p).ends_with("/jobs"))
                .expect("the Job create was attempted");
            let job: Value = serde_json::from_slice(body).unwrap();
            job["spec"]["template"]["spec"]["volumes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|v| v["name"] == "shm")
                .expect("a shm volume")["emptyDir"]["sizeLimit"]
                .as_str()
                .unwrap()
                .to_string()
        };
        // background: 4096 MiB asked, ceiling 64
        let (client, seen) = route_client(|method, path, _| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/jobs") => (500, status_json(500)),
            _ => (404, status_json(404)),
        });
        let mut req = start_req();
        req.tool.shm_mib = Some(4096);
        let _ = runner(client).with_shm_max_mib(64).start_background(&req).await;
        assert_eq!(shm_in(&seen.lock().unwrap()), "64Mi", "background: clamped to the runner's ceiling");
        // foreground: 4096 MiB asked, ceiling 1024
        let (client, seen) = route_client(|method, path, _| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/jobs") => (500, status_json(500)),
            ("POST", p) if p.ends_with("/secrets") => (201, "{}".to_string()),
            _ => (404, status_json(404)),
        });
        let mut t = tool();
        t.shm_mib = Some(4096);
        let _ = runner(client)
            .with_shm_max_mib(1024)
            .attempt(&t, &inv(), &PrincipalId(uuid::Uuid::nil()), &[], None, None)
            .await;
        assert_eq!(shm_in(&seen.lock().unwrap()), "1024Mi", "foreground: clamped to the runner's ceiling");
        // no `with_shm_max_mib`: the default ceiling (1024) applies on the background path; 2000 MiB gives 1024Mi
        let (client, seen) = route_client(|method, path, _| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/jobs") => (500, status_json(500)),
            _ => (404, status_json(404)),
        });
        let mut req = start_req();
        req.tool.shm_mib = Some(2000);
        let _ = runner(client).start_background(&req).await;
        assert_eq!(shm_in(&seen.lock().unwrap()), "1024Mi", "the default ceiling is 1024");
    }

    fn proxy_runner(client: kube::Client, proxy: Option<&str>) -> K8sJobRunner {
        let cat = Catalog::from_json(&json!({ "entries": [
            { "id": "web", "public": { "hosts": ["api.example.org"] } },
            { "id": "db", "tcp": { "hosts": ["db.corp.example"], "ports": [5432] } },
            { "id": "echo", "host": "echo", "port": 8080, "scheme": "http", "position": "header", "base_url_envs": {} }
        ]})).unwrap();
        K8sJobRunner::new(client, "kubeclaw".into(), KeyRing::generate("k1"), cat, "10.96.0.53".into(), "kubeclaw-coordinator:test".into())
            .with_broker_proxy(proxy.map(str::to_string))
    }

    fn egress_runner(client: kube::Client, profiles: &str) -> K8sJobRunner {
        proxy_runner(client, None).with_egress_profiles(std::sync::Arc::new(
            crate::egress::EgressProfiles::parse(profiles).unwrap(),
        ))
    }

    fn profiles_for(name: &str, image: &str) -> String {
        json!({"profiles": [{
            "name": "scan", "tools": [{"name": name, "image": image}],
            "dns": "cluster", "ping": true, "capabilities": ["NET_RAW"]
        }]})
        .to_string()
    }

    #[tokio::test]
    async fn both_runner_paths_apply_the_bound_posture() {
        for bg in [false, true] {
            let (client, seen) = route_client(|method, path, _| match (method, path_of(path)) {
                ("POST", p) if p.ends_with("/jobs") => {
                    (201, json!({"metadata": {"name": "j", "uid": "u-1"}}).to_string())
                }
                ("POST", p) if p.ends_with("/secrets") => (201, "{}".to_string()),
                _ => (404, status_json(404)),
            });
            let t = tool();
            let r = egress_runner(client, &profiles_for(&t.name, &t.image));
            if bg {
                let mut req = start_req();
                req.tool = t.clone();
                let _ = r.start_background(&req).await;
            } else {
                let _ = r.attempt(&t, &inv(), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await;
            }
            let seen = seen.lock().unwrap();
            let (_, _, body) =
                seen.iter().find(|(m, p, _)| m == "POST" && path_of(p).ends_with("/jobs")).expect("a Job");
            let job: Value = serde_json::from_slice(body).unwrap();
            let pod = &job["spec"]["template"]["spec"];
            let labels = &job["spec"]["template"]["metadata"]["labels"];
            assert_eq!(labels["kubeclaw.io/egress-profile"], "scan", "bg={bg}");
            assert_eq!(pod["dnsPolicy"], "ClusterFirst", "bg={bg}");
            assert!(pod.get("dnsConfig").is_none(), "bg={bg}");
            assert_eq!(pod["securityContext"]["sysctls"][0]["name"], "net.ipv4.ping_group_range", "bg={bg}");
            assert_eq!(pod["containers"][0]["securityContext"]["capabilities"]["add"], json!(["NET_RAW"]), "bg={bg}");
            assert_eq!(pod["containers"][0]["securityContext"]["allowPrivilegeEscalation"], true, "bg={bg}");
        }
    }

    /// A captured-log writer for the P11 spawn line (same `MakeWriter` pattern as `tests/catalog_drift.rs`).
    #[derive(Clone, Default)]
    pub(super) struct LogBuf(pub(super) std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for LogBuf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuf {
        type Writer = LogBuf;
        fn make_writer(&'a self) -> LogBuf {
            self.clone()
        }
    }

    /// The process-wide capture buffer. A scoped `set_default` is unreliable in this many-threaded lib test binary (the
    /// callsite interest cache races other threads and the INFO line is intermittently dropped), so one global
    /// subscriber is installed once; each assertion filters by its own unique tool name.
    pub(super) fn global_log() -> LogBuf {
        static LOG: std::sync::OnceLock<LogBuf> = std::sync::OnceLock::new();
        LOG.get_or_init(|| {
            let buf = LogBuf::default();
            let sub = tracing_subscriber::fmt().with_writer(buf.clone()).with_ansi(false).finish();
            let _ = tracing::subscriber::set_global_default(sub);
            buf
        })
        .clone()
    }

    /// P11: a profiled Job logs `egress_profile=<p> tool=<t> image=<i> job=<j>` on both runner paths; an unprofiled
    /// Job logs no such line (the profiled runs are the control: the capture works, so absence is meaningful).
    #[tokio::test]
    async fn a_profiled_spawn_logs_the_profile_tool_image_and_job_and_an_unprofiled_one_does_not() {
        let log = global_log();
        for bg in [false, true] {
            for profiled in [true, false] {
                let (client, _seen) = route_client(|method, path, _| match (method, path_of(path)) {
                    ("POST", p) if p.ends_with("/jobs") => {
                        (201, json!({"metadata": {"name": "j", "uid": "u-1"}}).to_string())
                    }
                    ("POST", p) if p.ends_with("/secrets") => (201, "{}".to_string()),
                    _ => (404, status_json(404)),
                });
                let mut t = tool();
                t.name = format!("logprobe_{}_{}", if bg { "bg" } else { "fg" }, if profiled { "p" } else { "u" });
                let r = if profiled {
                    egress_runner(client, &profiles_for(&t.name, &t.image))
                } else {
                    proxy_runner(client, None)
                };
                if bg {
                    let mut req = start_req();
                    req.tool = t.clone();
                    let _ = r.start_background(&req).await;
                } else {
                    let _ = r.attempt(&t, &inv(), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await;
                }
                let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
                let mine: Vec<&str> = text.lines().filter(|l| l.contains(&t.name)).collect();
                let want = format!("egress_profile=scan tool={} image={} job=", t.name, t.image);
                assert_eq!(mine.iter().any(|l| l.contains(&want)), profiled, "bg={bg} profiled={profiled}: {mine:?}");
                assert!(profiled || !mine.iter().any(|l| l.contains("egress_profile=")), "bg={bg}: {mine:?}");
            }
        }
    }

    /// The runner re-resolves the binding itself (a second lock behind the tool-call gate), so a
    /// mismatched image creates neither a Secret nor a Job on either path.
    #[tokio::test]
    async fn both_runner_paths_refuse_a_mismatched_image_before_creating_anything() {
        for bg in [false, true] {
            let (client, seen) = route_client(|_, _, _| (201, "{}".to_string()));
            let t = tool();
            let r = egress_runner(client, &profiles_for(&t.name, "example.com/scan@sha256:other"));
            if bg {
                let mut req = start_req();
                req.tool = t.clone();
                match r.start_background(&req).await.expect("a failed start is not an Err") {
                    StartOutcome::Failed(_) => {}
                    other => panic!("bg: expected Failed, got {other:?}"),
                }
            } else {
                let out = r.attempt(&t, &inv(), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await.unwrap();
                assert!(matches!(out, JobResult::Error { .. }), "fg: {out:?}");
            }
            let creates = seen.lock().unwrap().iter().filter(|(m, _, _)| m == "POST").count();
            assert_eq!(creates, 0, "bg={bg}: nothing may be created for a mismatched image");
        }
    }

    /// Runs one call and returns (Job body, Secret body) as JSON. The mock accepts the Secret (201) and the Job
    /// (201 with a uid, which the background path needs for the ownerReference) and 404s everything else.
    async fn captured(bg: bool, creds: &[&str], proxy: Option<&str>) -> (Value, Value) {
        let (client, seen) = route_client(|method, path, _| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/jobs") => (201, json!({"metadata": {"name": "j", "uid": "u-1"}}).to_string()),
            ("POST", p) if p.ends_with("/secrets") => (201, "{}".to_string()),
            _ => (404, status_json(404)),
        });
        let mut t = tool();
        t.credentials = creds.iter().map(|c| c.to_string()).collect();
        let r = proxy_runner(client, proxy);
        if bg {
            let mut req = start_req();
            req.tool = t;
            let _ = r.start_background(&req).await;
        } else {
            let _ = r.attempt(&t, &inv(), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await;
        }
        let seen = seen.lock().unwrap();
        let body_of = |suffix: &str| -> Value {
            let (_, _, b) = seen.iter().find(|(m, p, _)| m == "POST" && path_of(p).ends_with(suffix)).unwrap_or_else(|| panic!("no POST {suffix}"));
            serde_json::from_slice(b).unwrap()
        };
        (body_of("/jobs"), body_of("/secrets"))
    }

    fn env_names(job: &Value) -> Vec<String> {
        job["spec"]["template"]["spec"]["containers"][0]["env"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap().to_string()).collect()
    }

    #[tokio::test]
    async fn both_runner_paths_inject_the_proxy_only_with_the_variable_and_a_connect_credential() {
        for bg in [false, true] {
            let (job, secret) = captured(bg, &["web"], Some("broker.ns.svc:8443")).await;
            let n = env_names(&job);
            let at = n.iter().position(|x| x == "KUBECLAW_PROXY_TOKEN").unwrap_or_else(|| panic!("bg={bg}: {n:?}"));
            assert_eq!(n[at..], ["KUBECLAW_PROXY_TOKEN", "HTTPS_PROXY", "https_proxy", "KUBECLAW_PROXY_HOSTPORT", "HOME", "TMPDIR"], "bg={bg}");
            let token_env = &job["spec"]["template"]["spec"]["containers"][0]["env"][at];
            assert_eq!(token_env["valueFrom"]["secretKeyRef"]["key"], "token");
            assert_eq!(token_env["valueFrom"]["secretKeyRef"]["name"], secret["metadata"]["name"], "bg={bg}: the Job references the Secret it created");
            // Positive control: the Secret carries the minted JWT; the Job body never does.
            let jwt = secret["stringData"]["token"].as_str().unwrap();
            assert!(jwt.starts_with("eyJ"), "bg={bg}: {jwt}");
            assert!(!job.to_string().contains(jwt), "bg={bg}: the token text is in the Job body");
            // A tcp credential alone gets all four variables too, HOSTPORT being the bare authority.
            let (job, _) = captured(bg, &["db"], Some("broker.ns.svc:8443")).await;
            let n = env_names(&job);
            let at = n.iter().position(|x| x == "KUBECLAW_PROXY_TOKEN").unwrap_or_else(|| panic!("bg={bg} tcp: {n:?}"));
            assert_eq!(
                n[at..],
                ["KUBECLAW_PROXY_TOKEN", "HTTPS_PROXY", "https_proxy", "KUBECLAW_PROXY_HOSTPORT", "HOME", "TMPDIR"],
                "bg={bg} tcp"
            );
            let hp = &job["spec"]["template"]["spec"]["containers"][0]["env"][at + 3];
            assert_eq!(*hp, json!({"name": "KUBECLAW_PROXY_HOSTPORT", "value": "broker.ns.svc:8443"}), "bg={bg}");
            // A non-public credential, and a runner without the variable, get no proxy env.
            let (job, _) = captured(bg, &["echo"], Some("broker.ns.svc:8443")).await;
            assert!(!env_names(&job).iter().any(|x| x == "HTTPS_PROXY" || x == "KUBECLAW_PROXY_TOKEN" || x == "KUBECLAW_PROXY_HOSTPORT"), "bg={bg}: non-public credential");
            let (job, _) = captured(bg, &["web"], None).await;
            assert!(!env_names(&job).iter().any(|x| x == "HTTPS_PROXY" || x == "KUBECLAW_PROXY_TOKEN" || x == "KUBECLAW_PROXY_HOSTPORT"), "bg={bg}: no variable");
        }
    }

    #[test]
    fn the_job_has_deterministic_names_labels_and_the_foreground_pod_template() {
        let j = spec(Some(&bgspec(60)));
        assert_eq!(j["metadata"]["name"], format!("kubeclaw-bg-{TASK}"));
        assert_eq!(bg_job_name(tid()).len(), 48);
        assert_eq!(bg_secret_name(tid()), format!("kubeclaw-bg-token-{TASK}"));
        assert_eq!(bg_secret_name(tid()).len(), 54);
        assert_eq!(
            j["metadata"]["labels"],
            json!({"kubeclaw.io/source": "background", "kubeclaw.io/task-id": TASK, "kubeclaw.io/tool": "scan_site"})
        );
        assert!(
            j["metadata"].get("annotations").is_none(),
            "kubeclaw.io/fed is absent until fed"
        );
        // The T3 posture: the pod template is BYTE-FOR-BYTE the foreground one (`workload=true` is load-bearing).
        assert_eq!(j["spec"]["template"], spec(None)["spec"]["template"]);
        assert_eq!(
            j["spec"]["template"]["metadata"]["labels"]["kubeclaw.io/workload"],
            "true"
        );
        assert_eq!(
            j["spec"]["template"]["spec"]["volumes"][0]["secret"]["secretName"],
            bg_secret_name(tid())
        );
    }

    #[test]
    fn the_token_secret_is_owned_by_the_job_without_block_owner_deletion() {
        let s = bg_secret_json(
            "ns",
            &bg_secret_name(tid()),
            &bg_job_name(tid()),
            "uid-123",
            json!({"token": "t"}),
        );
        assert_eq!(s["metadata"]["name"], bg_secret_name(tid()));
        assert_eq!(
            s["metadata"]["ownerReferences"],
            json!([{"apiVersion": "batch/v1", "kind": "Job", "name": bg_job_name(tid()), "uid": "uid-123", "controller": false}])
        );
        assert!(
            s["metadata"]["ownerReferences"][0]
                .get("blockOwnerDeletion")
                .is_none(),
            "SD7"
        );
        assert_eq!(s["stringData"], json!({"token": "t"}));
    }

    // ----- classify_background: one fixture per shape of spec §9.2 -----

    fn job(annotations: Value, conditions: Value, deleting: bool) -> K8sJob {
        let mut v = json!({"metadata": {"name": bg_job_name(tid())}, "spec": {"template": {"spec": {"containers": []}}}, "status": {"conditions": conditions}});
        if !annotations.is_null() {
            v["metadata"]["annotations"] = annotations;
        }
        if deleting {
            v["metadata"]["deletionTimestamp"] = json!("2026-10-07T00:00:00Z");
        }
        serde_json::from_value(v).unwrap()
    }
    fn fed_ann() -> Value {
        json!({"kubeclaw.io/fed": "true"})
    }
    fn cs(state: Value) -> Value {
        json!([{"name": "tool", "ready": false, "restartCount": 0, "image": "i", "imageID": "", "state": state}])
    }
    fn pod(phase: &str, statuses: Value) -> Pod {
        let mut v = json!({"metadata": {"name": "p1"}, "status": {"phase": phase}});
        if !statuses.is_null() {
            v["status"]["containerStatuses"] = statuses;
        }
        serde_json::from_value(v).unwrap()
    }
    /// A pod carrying the kubelet's eviction verdict at pod level.
    fn evicted_pod(statuses: Value) -> Pod {
        let mut v = json!({"metadata": {"name": "p1"}, "status": {"phase": "Failed", "reason": "Evicted",
            "message": "Pod ephemeral local storage usage exceeds the total limit of containers 8Mi."}});
        if !statuses.is_null() {
            v["status"]["containerStatuses"] = statuses;
        }
        serde_json::from_value(v).unwrap()
    }
    fn running() -> Value {
        cs(json!({"running": {"startedAt": "2026-10-07T00:00:00Z"}}))
    }
    fn terminated(code: i32, reason: &str, started: bool) -> Value {
        let mut t = json!({"exitCode": code, "reason": reason});
        if started {
            t["startedAt"] = json!("2026-10-07T00:00:00Z");
            t["finishedAt"] = json!("2026-10-07T00:00:01Z");
        }
        cs(json!({"terminated": t}))
    }
    fn waiting(reason: &str) -> Value {
        cs(json!({"waiting": {"reason": reason}}))
    }
    fn complete() -> Value {
        json!([{"type": "Complete", "status": "True"}])
    }
    fn failed(reason: &str) -> Value {
        json!([{"type": "Failed", "status": "True", "reason": reason}])
    }
    fn none() -> Value {
        json!([])
    }

    #[test]
    fn classify_background_maps_every_row_of_the_decision_table() {
        use BgObservation::*;
        let f = |fed: bool| if fed { fed_ann() } else { Value::Null };
        // 1: a definitive 404.
        assert_eq!(classify_background(None, &[]), Missing);
        // 2: deletionTimestamp with no terminal condition.
        assert_eq!(
            classify_background(
                Some(&job(f(true), none(), true)),
                &[pod("Running", running())]
            ),
            Terminating
        );
        // 3: DeadlineExceeded wins over a terminated container with exit 137 (and over a pod that is gone).
        assert_eq!(
            classify_background(
                Some(&job(f(true), failed("DeadlineExceeded"), false)),
                &[pod("Failed", terminated(137, "Error", true))]
            ),
            DeadlineExceeded
        );
        assert_eq!(
            classify_background(Some(&job(f(true), failed("DeadlineExceeded"), false)), &[]),
            DeadlineExceeded
        );
        // 4: Complete / Failed(other), main terminated, fed.
        assert_eq!(
            classify_background(
                Some(&job(f(true), complete(), false)),
                &[pod("Succeeded", terminated(0, "Completed", true))]
            ),
            Finished {
                exit_code: 0,
                reason: Some("Completed".into()),
                fed: true
            }
        );
        assert_eq!(
            classify_background(
                Some(&job(f(true), failed("BackoffLimitExceeded"), false)),
                &[pod("Failed", terminated(1, "Error", true))]
            ),
            Finished {
                exit_code: 1,
                reason: Some("Error".into()),
                fed: true
            }
        );
        // 5: terminal and the pod is absent.
        assert_eq!(
            classify_background(Some(&job(f(true), complete(), false)), &[]),
            PodLost
        );
        // 6 / 7: active, main terminated: fed -> Finished{fed:true}; NOT fed -> Finished{fed:false} (decide fails it).
        assert_eq!(
            classify_background(
                Some(&job(f(true), none(), false)),
                &[pod("Running", terminated(0, "Completed", true))]
            ),
            Finished {
                exit_code: 0,
                reason: Some("Completed".into()),
                fed: true
            }
        );
        assert_eq!(
            classify_background(
                Some(&job(f(false), none(), false)),
                &[pod("Running", terminated(0, "Completed", true))]
            ),
            Finished {
                exit_code: 0,
                reason: Some("Completed".into()),
                fed: false
            }
        );
        // 8: pod phase Failed with only the SYNTHETIC terminated state (started_at null): evicted / node shutdown.
        assert_eq!(
            classify_background(
                Some(&job(f(true), none(), false)),
                &[pod(
                    "Failed",
                    terminated(137, "ContainerStatusUnknown", false)
                )]
            ),
            PodLost
        );
        assert_eq!(
            classify_background(
                Some(&job(f(true), none(), false)),
                &[pod("Failed", Value::Null)]
            ),
            PodLost
        );
        // OOMKilled with a real termination record is a RESULT (exit 137), not a lost pod.
        assert_eq!(
            classify_background(
                Some(&job(f(true), none(), false)),
                &[pod("Failed", terminated(137, "OOMKilled", true))]
            ),
            Finished {
                exit_code: 137,
                reason: Some("OOMKilled".into()),
                fed: true
            }
        );
        // 9 / 10: active, pod absent: fed -> PodLost; not fed -> Pending{fed:false}.
        assert_eq!(
            classify_background(Some(&job(f(true), none(), false)), &[]),
            PodLost
        );
        assert_eq!(
            classify_background(Some(&job(f(false), none(), false)), &[]),
            Pending { fed: false }
        );
        // 11 / 12: Pending, ContainerCreating, ImagePullBackOff, Unschedulable: not fed -> Pending{false}; fed -> Pending{true}.
        for w in [
            "ContainerCreating",
            "ImagePullBackOff",
            "ErrImagePull",
            "PodInitializing",
        ] {
            assert_eq!(
                classify_background(
                    Some(&job(f(false), none(), false)),
                    &[pod("Pending", waiting(w))]
                ),
                Pending { fed: false },
                "{w}"
            );
            assert_eq!(
                classify_background(
                    Some(&job(f(true), none(), false)),
                    &[pod("Pending", waiting(w))]
                ),
                Pending { fed: true },
                "{w} fed"
            );
        }
        assert_eq!(
            classify_background(
                Some(&job(f(false), none(), false)),
                &[pod("Pending", Value::Null)]
            ),
            Pending { fed: false },
            "unschedulable: no container statuses yet"
        );
        // 13 / 14: main running.
        assert_eq!(
            classify_background(
                Some(&job(f(true), none(), false)),
                &[pod("Running", running())]
            ),
            Running { fed: true }
        );
        assert_eq!(
            classify_background(
                Some(&job(f(false), none(), false)),
                &[pod("Running", running())]
            ),
            Running { fed: false }
        );
        // 15: phase Unknown (node unreachable): never a lost pod by itself.
        assert_eq!(
            classify_background(
                Some(&job(f(true), none(), false)),
                &[pod("Unknown", running())]
            ),
            Running { fed: true }
        );
        assert_eq!(
            classify_background(
                Some(&job(f(true), none(), false)),
                &[pod("Unknown", Value::Null)]
            ),
            Running { fed: true }
        );
        assert_eq!(
            classify_background(
                Some(&job(f(false), none(), false)),
                &[pod("Unknown", Value::Null)]
            ),
            Pending { fed: false }
        );
        // The annotation must be exactly "true" (a malformed value is NOT fed).
        let odd = job(json!({"kubeclaw.io/fed": "True"}), none(), false);
        assert_eq!(
            classify_background(Some(&odd), &[pod("Running", running())]),
            Running { fed: false }
        );
    }

    #[test]
    fn classify_background_maps_an_evicted_pod_to_pod_lost_and_deadline_exceeded_still_wins() {
        use BgObservation::*;
        let fed = || job(fed_ann(), none(), false);
        // Evicted with a REAL terminated state (exit 137, started): a lost pod, not a "tool exited 137" result.
        assert_eq!(
            classify_background(Some(&fed()), &[evicted_pod(terminated(137, "Error", true))]),
            PodLost
        );
        // Evicted, synthetic state only, and with no container status at all.
        assert_eq!(
            classify_background(Some(&fed()), &[evicted_pod(terminated(137, "ContainerStatusUnknown", false))]),
            PodLost
        );
        assert_eq!(classify_background(Some(&fed()), &[evicted_pod(Value::Null)]), PodLost);
        // Evicted with a clean exit 0 (the tool trapped SIGTERM): still lost.
        assert_eq!(
            classify_background(Some(&fed()), &[evicted_pod(terminated(0, "Completed", true))]),
            PodLost
        );
        // Not fed yet: still PodLost (the pod is gone either way; `decide` fails it).
        assert_eq!(
            classify_background(Some(&job(Value::Null, none(), false)), &[evicted_pod(Value::Null)]),
            PodLost
        );
        // DeadlineExceeded keeps precedence over the eviction; so does Terminating.
        assert_eq!(
            classify_background(
                Some(&job(fed_ann(), failed("DeadlineExceeded"), false)),
                &[evicted_pod(terminated(137, "Error", true))]
            ),
            DeadlineExceeded
        );
        assert_eq!(
            classify_background(Some(&job(fed_ann(), none(), true)), &[evicted_pod(Value::Null)]),
            Terminating
        );
        // Controls: a Failed pod that is NOT evicted with a real terminated state is still a result,
        // and a Failed+Evicted reason on a Running phase is not an eviction.
        assert_eq!(
            classify_background(Some(&fed()), &[pod("Failed", terminated(137, "OOMKilled", true))]),
            Finished { exit_code: 137, reason: Some("OOMKilled".into()), fed: true }
        );
        let mut running_with_reason = json!({"metadata": {"name": "p1"}, "status": {"phase": "Running", "reason": "Evicted"}});
        running_with_reason["status"]["containerStatuses"] = running();
        let running_with_reason: Pod = serde_json::from_value(running_with_reason).unwrap();
        assert_eq!(classify_background(Some(&fed()), &[running_with_reason]), Running { fed: true });
    }

    // ----- log_read_to_result: the 8 MiB boundary, UTF-8 and the 404 / 5xx split -----

    fn api_err(code: u16) -> kube::Error {
        kube::Error::Api(kube::core::ErrorResponse {
            status: "Failure".into(),
            message: "m".into(),
            reason: "r".into(),
            code,
        })
    }

    #[test]
    fn the_log_boundary_is_exact_and_a_cut_multibyte_character_is_too_large_not_invalid_utf8() {
        let json_of = |n: usize| {
            let pad = n - r#"{"p":""}"#.len();
            format!(r#"{{"p":"{}"}}"#, "a".repeat(pad))
        };
        let exact = json_of(BACKGROUND_LOG_LIMIT_BYTES);
        assert_eq!(exact.len(), BACKGROUND_LOG_LIMIT_BYTES);
        assert!(
            matches!(
                log_read_to_result(0, Some("Completed"), Ok(exact), BACKGROUND_LOG_LIMIT_BYTES).unwrap(),
                JobResult::Ok(_)
            ),
            "exactly 8 MiB parses"
        );
        let over = json_of(BACKGROUND_LOG_LIMIT_BYTES + 1);
        assert_eq!(
            log_read_to_result(0, Some("Completed"), Ok(over), BACKGROUND_LOG_LIMIT_BYTES).unwrap(),
            JobResult::Error {
                exit_code: 0,
                stderr_tail: "tool output too large".into()
            },
            "8 MiB + 1 byte"
        );
        // `limit_bytes` cut inside a multi-byte character: the read FAILS with FromUtf8 and carries the raw bytes.
        let mut cut = vec![b'x'; BACKGROUND_LOG_LIMIT_BYTES];
        cut.push(0xC3); // first byte of a two-byte character; the limit (LIMIT + 1) ends here
        let e = kube::Error::FromUtf8(String::from_utf8(cut).unwrap_err());
        assert_eq!(
            log_read_to_result(0, None, Err(e), BACKGROUND_LOG_LIMIT_BYTES).unwrap(),
            JobResult::Error { exit_code: 0, stderr_tail: "tool output too large".into() },
            "a truncated oversized log is too large, never an 'invalid UTF-8' success-looking error"
        );
        // A genuinely invalid short log is a definitive error carrying the container's own exit code.
        let bad = kube::Error::FromUtf8(String::from_utf8(vec![b'o', b'k', 0xFF]).unwrap_err());
        assert_eq!(
            log_read_to_result(0, None, Err(bad), BACKGROUND_LOG_LIMIT_BYTES).unwrap(),
            JobResult::Error {
                exit_code: 0,
                stderr_tail: "tool output was not valid UTF-8".into()
            }
        );
        // A non-zero exit keeps its real code in the too-large arms (spec 4.6): `tool exited 3: tool output too large`.
        let over = "x".repeat(BACKGROUND_LOG_LIMIT_BYTES + 1);
        assert_eq!(
            log_read_to_result(3, None, Ok(over), BACKGROUND_LOG_LIMIT_BYTES).unwrap(),
            JobResult::Error { exit_code: 3, stderr_tail: "tool output too large".into() }
        );
        let mut cut = vec![b'x'; BACKGROUND_LOG_LIMIT_BYTES];
        cut.push(0xC3);
        let e = kube::Error::FromUtf8(String::from_utf8(cut).unwrap_err());
        assert_eq!(
            log_read_to_result(137, Some("OOMKilled"), Err(e), BACKGROUND_LOG_LIMIT_BYTES).unwrap(),
            JobResult::Error { exit_code: 137, stderr_tail: "tool output too large".into() }
        );
        // the 404 arm is NOT a process result: it keeps the fixed placeholder 1
        assert!(matches!(
            log_read_to_result(0, None, Err(api_err(404)), BACKGROUND_LOG_LIMIT_BYTES).unwrap(),
            JobResult::Error { exit_code: 1, .. }
        ));
    }

    #[test]
    fn the_log_result_distinguishes_a_definitive_404_from_a_retryable_error_and_keeps_the_foreground_mapping(
    ) {
        let gone = log_read_to_result(0, None, Err(api_err(404)), BACKGROUND_LOG_LIMIT_BYTES).unwrap();
        assert_eq!(
            gone,
            JobResult::Error {
                exit_code: 1,
                stderr_tail: "the tool could not be run".into()
            }
        );
        for code in [500u16, 503, 429, 403] {
            assert!(
                log_read_to_result(0, None, Err(api_err(code)), BACKGROUND_LOG_LIMIT_BYTES).is_err(),
                "{code} is retried, not a result"
            );
        }
        assert_eq!(
            log_read_to_result(0, None, Ok(r#"{"a": 1}"#.into()), BACKGROUND_LOG_LIMIT_BYTES).unwrap(),
            JobResult::Ok(json!({"a": 1}))
        );
        assert!(matches!(
            log_read_to_result(0, None, Ok("not json".into()), BACKGROUND_LOG_LIMIT_BYTES).unwrap(),
            JobResult::Error { exit_code: 0, .. }
        ));
        assert!(
            matches!(
                log_read_to_result(0, None, Ok("{\"a\":1}\nWARN x".into()), BACKGROUND_LOG_LIMIT_BYTES).unwrap(),
                JobResult::Error { exit_code: 0, .. }
            ),
            "trailing garbage after the JSON"
        );
        assert!(
            matches!(
                log_read_to_result(0, None, Ok("{\"a\":1}\u{0}".into()), BACKGROUND_LOG_LIMIT_BYTES).unwrap(),
                JobResult::Error { exit_code: 0, .. }
            ),
            "a stray NUL"
        );
        match log_read_to_result(137, Some("OOMKilled"), Ok("partial".into()), BACKGROUND_LOG_LIMIT_BYTES).unwrap() {
            JobResult::Error {
                exit_code: 137,
                stderr_tail,
            } => assert!(stderr_tail.contains("OOMKilled")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_coordinator_role_may_patch_jobs() {
        let rbac = include_str!("../../../../deploy/base/coordinator-rbac.yaml");
        let after = rbac
            .split("resources: [\"jobs\"]")
            .nth(1)
            .expect("the jobs rule");
        let verbs = after
            .lines()
            .find(|l| l.contains("verbs:"))
            .expect("its verbs");
        let list = verbs
            .split_once('[')
            .and_then(|(_, r)| r.split_once(']'))
            .map(|(l, _)| l)
            .expect("a verbs list");
        let mut got: Vec<&str> = list
            .split(',')
            .map(|v| v.trim().trim_matches('"'))
            .collect();
        got.sort_unstable();
        assert_eq!(
            got,
            ["create", "delete", "get", "list", "patch", "watch"],
            "exactly these verbs, nothing broader: {verbs}"
        );
    }
    // ----- a route-addressed mock apiserver (the sequential mock_client cannot express uids, lists or ordering) -----

    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use std::sync::Arc;

    pub(super) type Seen = Arc<std::sync::Mutex<Vec<(String, String, Bytes)>>>;

    pub(super) fn route_client(
        handler: impl Fn(&str, &str, &Bytes) -> (u16, String) + Send + Sync + 'static,
    ) -> (kube::Client, Seen) {
        let seen: Seen = Arc::default();
        let handler = Arc::new(handler);
        let seen_for_svc = seen.clone();
        let svc = tower::service_fn(move |req: http::Request<kube::client::Body>| {
            let (handler, seen) = (handler.clone(), seen_for_svc.clone());
            async move {
                let method = req.method().to_string();
                let path = req
                    .uri()
                    .path_and_query()
                    .map(|p| p.to_string())
                    .unwrap_or_default();
                let body = req
                    .into_body()
                    .collect()
                    .await
                    .expect("request body")
                    .to_bytes();
                seen.lock()
                    .unwrap()
                    .push((method.clone(), path.clone(), body.clone()));
                let (status, text) = handler(&method, &path, &body);
                Ok::<_, std::convert::Infallible>(
                    http::Response::builder()
                        .status(status)
                        .header("content-type", "application/json")
                        .body(Full::new(Bytes::from(text)))
                        .unwrap(),
                )
            }
        });
        (kube::Client::new(svc, "kubeclaw".to_string()), seen)
    }

    pub(super) fn runner(client: kube::Client) -> K8sJobRunner {
        runner_with(client, KeyRing::generate("k1"))
    }

    fn runner_with(client: kube::Client, ring: KeyRing) -> K8sJobRunner {
        K8sJobRunner::new(
            client,
            "kubeclaw".into(),
            ring,
            Catalog::default(),
            "10.96.0.53".into(),
            "kubeclaw-coordinator:test".into(),
        )
    }

    pub(super) fn status_json(code: u16) -> String {
        json!({"kind": "Status", "apiVersion": "v1", "metadata": {}, "status": "Failure", "message": "x", "reason": "r", "code": code}).to_string()
    }

    fn pod_list(pods: Vec<Value>) -> String {
        json!({"apiVersion": "v1", "kind": "PodList", "metadata": {}, "items": pods}).to_string()
    }

    fn pod_json(phase: &str, statuses: Value) -> Value {
        let mut v = json!({"metadata": {"name": "p1"}, "status": {"phase": phase}});
        if !statuses.is_null() {
            v["status"]["containerStatuses"] = statuses;
        }
        v
    }

    fn start_req() -> BackgroundStart {
        BackgroundStart {
            services: Default::default(),
            task: tid(),
            tool: tool(),
            inv: inv(),
            principal: PrincipalId(uuid::Uuid::new_v4()),
            attachments: vec![],
            delegation: Some("deleg".into()),
            identity: None,
            deadline_seconds: 14_400,
            created_at: chrono::Utc::now(),
        }
    }

    pub(super) fn path_of(p: &str) -> &str {
        p.split('?').next().unwrap()
    }

    #[tokio::test]
    async fn start_creates_the_job_then_the_secret_owned_by_it_and_marks_fed_only_after_the_stdin_write(
    ) {
        let (client, seen) = route_client(|method, path, body| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/jobs") => {
                let mut j: Value = serde_json::from_slice(body).unwrap();
                j["metadata"]["uid"] = json!("job-uid-1");
                (201, j.to_string())
            }
            ("POST", p) if p.ends_with("/secrets") => {
                (201, String::from_utf8_lossy(body).to_string())
            }
            ("GET", p) if p.ends_with("/pods") => {
                (200, pod_list(vec![pod_json("Running", running())]))
            }
            ("GET", p) if p.contains("/attach") => (500, status_json(500)), // the stdin write FAILS
            _ => (404, status_json(404)),
        });
        let ring = KeyRing::generate("k1");
        let out = runner_with(client, ring.clone())
            .start_background(&start_req())
            .await
            .unwrap();
        assert_eq!(
            out,
            crate::jobs::StartOutcome::Failed(JobResult::Error {
                exit_code: 1,
                stderr_tail: "the tool could not be run".into()
            }),
            "a failed attach is a failed START (never an Err that ends the turn)"
        );
        let s = seen.lock().unwrap().clone();
        let seq: Vec<(String, String)> = s
            .iter()
            .map(|(m, p, _)| (m.clone(), path_of(p).to_string()))
            .collect();
        // Job BEFORE Secret (mutation 22), then the pod wait, then the attach.
        assert_eq!(
            seq[0],
            (
                "POST".into(),
                "/apis/batch/v1/namespaces/kubeclaw/jobs".into()
            )
        );
        assert_eq!(
            seq[1],
            ("POST".into(), "/api/v1/namespaces/kubeclaw/secrets".into())
        );
        assert!(seq.iter().any(|(m, p)| m == "GET" && p.ends_with("/pods")));
        assert!(
            seq.iter().any(|(_, p)| p.contains("/attach")),
            "the attach was attempted"
        );
        // The Secret is owned by the Job: kind/name/uid from the create RESPONSE, controller false, no blockOwnerDeletion.
        let secret: Value = serde_json::from_slice(&s[1].2).unwrap();
        assert_eq!(secret["metadata"]["name"], bg_secret_name(tid()));
        assert_eq!(secret["metadata"]["ownerReferences"][0]["uid"], "job-uid-1");
        assert_eq!(
            secret["metadata"]["ownerReferences"][0]["name"],
            bg_job_name(tid())
        );
        assert_eq!(
            secret["metadata"]["ownerReferences"][0]["controller"],
            false
        );
        assert!(secret["metadata"]["ownerReferences"][0]
            .get("blockOwnerDeletion")
            .is_none());
        assert_eq!(secret["stringData"]["delegation"], "deleg");
        let staged = secret["stringData"]["token"]
            .as_str()
            .expect("the broker token is staged");
        // `start_bg` mints with `background_token_ttl(deadline_seconds)` (14 400 + 60 s), not the foreground ttl.
        let remaining =
            ring.verify(staged).expect("a token of this ring").exp - chrono::Utc::now().timestamp();
        assert!(
            (remaining - (14_400 + 60)).abs() <= 5,
            "exp is the effective deadline + 60 s, got {remaining}"
        );
        // The Job body: labels, TTL, the effective deadline.
        let job: Value = serde_json::from_slice(&s[0].2).unwrap();
        assert_eq!(job["spec"]["activeDeadlineSeconds"], 14_400);
        assert_eq!(job["metadata"]["labels"]["kubeclaw.io/task-id"], TASK);
        // "fed" is patched ONLY after a successful stdin write: none was issued here (mutation 21).
        assert!(
            !s.iter().any(|(m, _, _)| m == "PATCH"),
            "no fed PATCH before/without the stdin write"
        );
        // Nothing was deleted by the runner (only the reaper deletes, D7).
        assert!(!s.iter().any(|(m, _, _)| m == "DELETE"));
    }

    /// The background start mints through `mint_with_services`: descriptors and `pri` are signed in, the token lives
    /// deadline + 60 s while `svc_exp` is capped at `SERVICE_TOKEN_MAX_TTL`, and service names never reach `creds`.
    #[tokio::test]
    async fn start_bg_token_carries_the_descriptors_pri_and_caps_only_the_descriptors_at_fifteen_minutes(
    ) {
        let (client, seen) = route_client(|method, path, body| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/jobs") => {
                let mut j: Value = serde_json::from_slice(body).unwrap();
                j["metadata"]["uid"] = json!("job-uid-1");
                (201, j.to_string())
            }
            ("POST", p) if p.ends_with("/secrets") => {
                (201, String::from_utf8_lossy(body).to_string())
            }
            ("GET", p) if p.ends_with("/pods") => {
                (200, pod_list(vec![pod_json("Running", running())]))
            }
            _ => (500, status_json(500)),
        });
        let ring = KeyRing::generate("k1");
        let mut req = start_req();
        req.tool.credentials = vec!["crm".to_string()];
        let d = kubeclaw_broker::token::SvcDescriptor {
            id: uuid::Uuid::new_v4(),
            owner: Some(req.principal.0),
            host: "crm.acme.test".to_string(),
            port: 443,
            path_prefix: String::new(),
            position: kubeclaw_broker::token::ServicePosition::Bearer,
            secret: kubeclaw_broker::token::SvcSecret::Managed {
                key: "k".to_string(),
            },
            template: true,
        };
        req.services.descriptors.push(d.clone());
        req.services.service_ids.push("crm".to_string());
        req.services.envs.insert(
            "KUBECLAW_SERVICE_CRM_URL".to_string(),
            format!("http://broker.test:8443/s/{}", d.id),
        );
        let _ = runner_with(client, ring.clone())
            .start_background(&req)
            .await;
        let s = seen.lock().unwrap().clone();
        let secret: Value = serde_json::from_slice(
            &s.iter()
                .find(|(m, p, _)| m == "POST" && path_of(p).ends_with("/secrets"))
                .expect("the token Secret was created")
                .2,
        )
        .unwrap();
        let claims = ring
            .verify(
                secret["stringData"]["token"]
                    .as_str()
                    .expect("a staged token"),
            )
            .unwrap();
        assert_eq!(claims.svc, vec![d]);
        assert_eq!(claims.pri, req.principal.0.to_string());
        assert!(
            claims.creds.is_empty(),
            "service names are not credentials: {:?}",
            claims.creds
        );
        let now = chrono::Utc::now().timestamp();
        let remaining = claims.exp - now;
        assert!(
            (remaining - (req.deadline_seconds as i64 + 60)).abs() <= 5,
            "the token lives deadline + 60 s, not 15 minutes: {remaining}"
        );
        assert!(
            req.deadline_seconds > 900,
            "the fixture must outlive the descriptor cap"
        );
        let svc_remaining = claims.svc_exp - now;
        assert!(
            (svc_remaining - 900).abs() <= 5,
            "only the descriptors are capped at 15 minutes: {svc_remaining}"
        );
    }

    #[tokio::test]
    async fn mark_fed_patches_the_fed_annotation_and_a_failed_patch_is_an_error() {
        let job_body = json!({"apiVersion": "batch/v1", "kind": "Job", "metadata": {"name": bg_job_name(tid())}}).to_string();
        let (client, seen) = route_client(move |method, path, _| match (method, path_of(path)) {
            ("PATCH", p) if p.ends_with(&bg_job_name(tid())) => (200, job_body.clone()),
            _ => (404, status_json(404)),
        });
        runner(client)
            .mark_fed(&bg_job_name(tid()))
            .await
            .expect("a 200 is success");
        let s = seen.lock().unwrap().clone();
        assert_eq!(s.len(), 1);
        let body: Value = serde_json::from_slice(&s[0].2).unwrap();
        assert_eq!(body["metadata"]["annotations"][FED_ANNOTATION], "true");
        // A failed PATCH is an Err (`start_bg` maps it to a Failed start: the safe direction, risk 198).
        let (client, _) = route_client(|_, _, _| (500, status_json(500)));
        assert!(runner(client).mark_fed(&bg_job_name(tid())).await.is_err());
    }

    #[tokio::test]
    async fn a_job_create_rejection_is_a_failed_start_not_an_error_and_no_secret_is_created() {
        for code in [422u16, 500, 403] {
            let (client, seen) =
                route_client(move |method, path, _| match (method, path_of(path)) {
                    ("POST", p) if p.ends_with("/jobs") => (code, status_json(code)),
                    _ => (404, status_json(404)),
                });
            // An invalid label value (a tool named `_x` / longer than 63 characters) is refused by the apiserver with 422.
            let out = runner(client)
                .start_background(&start_req())
                .await
                .expect("never an Err for an apiserver refusal");
            assert!(
                matches!(
                    out,
                    crate::jobs::StartOutcome::Failed(JobResult::Error { exit_code: 1, .. })
                ),
                "{code}"
            );
            let s = seen.lock().unwrap();
            assert_eq!(s.len(), 1, "{code}: only the Job create was attempted");
            assert!(!s.iter().any(|(_, p, _)| p.contains("/secrets")));
        }
    }

    #[tokio::test]
    async fn a_secret_create_failure_leaves_the_job_to_the_reaper() {
        let (client, seen) = route_client(|method, path, body| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/jobs") => {
                let mut j: Value = serde_json::from_slice(body).unwrap();
                j["metadata"]["uid"] = json!("u");
                (201, j.to_string())
            }
            ("POST", p) if p.ends_with("/secrets") => (500, status_json(500)),
            _ => (404, status_json(404)),
        });
        let out = runner(client).start_background(&start_req()).await.unwrap();
        assert!(matches!(out, crate::jobs::StartOutcome::Failed(_)));
        // A JobCleanupGuard would delete from a detached task on Drop: give any such task time to run.
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        let s = seen.lock().unwrap();
        assert!(
            !s.iter().any(|(m, _, _)| m == "DELETE"),
            "no delete issued by the runner: no JobCleanupGuard (mutation 9)"
        );
    }

    #[tokio::test]
    async fn observe_maps_404_to_missing_and_any_other_api_error_to_err() {
        let (client, _) = route_client(|_, _, _| (404, status_json(404)));
        assert_eq!(
            runner(client).observe_background(tid()).await.unwrap(),
            BgObservation::Missing
        );
        for code in [500u16, 503, 403] {
            let (client, _) = route_client(move |_, _, _| (code, status_json(code)));
            assert!(
                runner(client).observe_background(tid()).await.is_err(),
                "{code}: a failed observation is never a state"
            );
        }
        // The Job exists but the pod LIST fails: also an Err (never Pending / PodLost).
        let job_body = json!({"apiVersion": "batch/v1", "kind": "Job", "metadata": {"name": bg_job_name(tid())}, "spec": {"template": {"spec": {"containers": []}}}}).to_string();
        let (client, _) = route_client(move |method, path, _| match (method, path_of(path)) {
            ("GET", p) if p.ends_with("/pods") => (500, status_json(500)),
            ("GET", _) => (200, job_body.clone()),
            _ => (404, status_json(404)),
        });
        assert!(runner(client).observe_background(tid()).await.is_err());
        // Positive control: Job + a running fed pod -> Running{fed:true}.
        let job_body = json!({"apiVersion": "batch/v1", "kind": "Job", "metadata": {"name": bg_job_name(tid()), "annotations": {"kubeclaw.io/fed": "true"}}, "spec": {"template": {"spec": {"containers": []}}}}).to_string();
        let (client, _) = route_client(move |method, path, _| match (method, path_of(path)) {
            ("GET", p) if p.ends_with("/pods") => {
                (200, pod_list(vec![pod_json("Running", running())]))
            }
            ("GET", _) => (200, job_body.clone()),
            _ => (404, status_json(404)),
        });
        assert_eq!(
            runner(client).observe_background(tid()).await.unwrap(),
            BgObservation::Running { fed: true }
        );
    }

    #[tokio::test]
    async fn collect_reads_the_tool_container_log_with_limit_bytes_one_past_the_cap() {
        let (client, seen) = route_client(|method, path, _| match (method, path_of(path)) {
            ("GET", p) if p.ends_with("/pods") => (
                200,
                pod_list(vec![pod_json(
                    "Succeeded",
                    terminated(0, "Completed", true),
                )]),
            ),
            ("GET", p) if p.ends_with("/log") => (200, r#"{"echoed": 1}"#.to_string()),
            _ => (404, status_json(404)),
        });
        let res = runner(client).collect_background(tid()).await.unwrap();
        assert_eq!(res, JobResult::Ok(json!({"echoed": 1})));
        {
            // Scoped: a MutexGuard held across the later `.await`s is clippy::await_holding_lock.
            let s = seen.lock().unwrap();
            let log = s
                .iter()
                .find(|(_, p, _)| path_of(p).ends_with("/log"))
                .expect("a log read");
            assert!(
                log.1.contains("limitBytes=8388609"),
                "LIMIT + 1 (mutation 16): {}",
                log.1
            );
            assert!(log.1.contains("container=tool"), "{}", log.1);
        }
        // A log that is gone with its pod (404) is a definitive failed result; a 500 is an Err (retried next poll).
        let (client, _) = route_client(|method, path, _| match (method, path_of(path)) {
            ("GET", p) if p.ends_with("/pods") => (
                200,
                pod_list(vec![pod_json(
                    "Succeeded",
                    terminated(0, "Completed", true),
                )]),
            ),
            _ => (404, status_json(404)),
        });
        assert_eq!(
            runner(client).collect_background(tid()).await.unwrap(),
            JobResult::Error {
                exit_code: 1,
                stderr_tail: "the tool could not be run".into()
            }
        );
        let (client, _) = route_client(|method, path, _| match (method, path_of(path)) {
            ("GET", p) if p.ends_with("/pods") => (
                200,
                pod_list(vec![pod_json(
                    "Succeeded",
                    terminated(0, "Completed", true),
                )]),
            ),
            _ => (500, status_json(500)),
        });
        assert!(runner(client).collect_background(tid()).await.is_err());
    }

    #[tokio::test]
    async fn delete_uses_background_propagation_and_maps_404_to_not_found() {
        let ok = json!({"kind": "Status", "apiVersion": "v1", "metadata": {}, "status": "Success"})
            .to_string();
        let (client, seen) = route_client(move |method, path, _| match (method, path_of(path)) {
            ("DELETE", p) if p.ends_with(&bg_job_name(tid())) => (200, ok.clone()),
            _ => (404, status_json(404)),
        });
        assert_eq!(
            runner(client).delete_background(tid()).await.unwrap(),
            crate::jobs::DeleteOutcome::Deleted
        );
        let body: Value = serde_json::from_slice(&seen.lock().unwrap()[0].2).unwrap();
        assert_eq!(body["propagationPolicy"], "Background");
        let (client, _) = route_client(|_, _, _| (404, status_json(404)));
        assert_eq!(
            runner(client).delete_background(tid()).await.unwrap(),
            crate::jobs::DeleteOutcome::NotFound
        );
        let (client, _) = route_client(|_, _, _| (500, status_json(500)));
        assert!(
            runner(client).delete_background(tid()).await.is_err(),
            "a 500 is an error, not 'deleted'"
        );
    }

    #[test]
    fn the_background_broker_token_lives_the_effective_deadline_plus_sixty_seconds_with_no_clamp() {
        let ring = KeyRing::generate("k1");
        for deadline in [1u64, 60, 86_400, 604_800] {
            let ttl = background_token_ttl(deadline);
            assert_eq!(
                ttl,
                Duration::from_secs(deadline + 60),
                "deadline {deadline}"
            );
            // `KeyRing::mint` applies no lower clamp: a 7-day + 60 s token mints and verifies as minted.
            let tok = ring.mint(TASK, "user", &[], ttl).unwrap();
            let remaining = ring.verify(&tok).expect("a multi-hour token verifies").exp
                - chrono::Utc::now().timestamp();
            assert!(
                (remaining - (deadline as i64 + 60)).abs() <= 3,
                "deadline {deadline}: exp is deadline + 60 s, got {remaining}"
            );
        }
        // The foreground ttl (timeout + 15 s) is a different, much shorter number.
        assert_ne!(
            background_token_ttl(3600),
            Duration::from_secs(3600) + TIMEOUT_SLACK
        );
    }

    // ----- S6/S18: sandbox Jobs through the runner -----

    fn sandbox_tool(network: crate::jobs::SandboxNetwork) -> ToolManifestRow {
        let mut t = tool();
        t.name = "sandbox-box".into();
        t.background_deadline_seconds = None;
        t.exec = Some(json!({"argv": ["/bin/true"]}));
        t.sandbox = Some(crate::jobs::SandboxJob {
            name: "box".into(),
            network,
            egress_name: "sandbox:box".into(),
            runtime_class: None,
            work_mib: 64,
        });
        t
    }

    fn created_api() -> (kube::Client, Seen) {
        route_client(|method, path, _| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/jobs") => (201, json!({"metadata": {"name": "j", "uid": "u-1"}}).to_string()),
            ("POST", p) if p.ends_with("/secrets") => (201, "{}".to_string()),
            ("GET", p) if p.ends_with("/networkpolicies/kubeclaw-sandbox-deny") => (200, policy_body()),
            _ => (404, status_json(404)),
        })
    }

    fn policy_body() -> String {
        json!({"apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicy", "metadata": {"name": "kubeclaw-sandbox-deny"}, "spec": {"podSelector": {}}}).to_string()
    }

    /// Like `created_api` but the base deny policy does not exist.
    fn created_api_without_policy() -> (kube::Client, Seen) {
        route_client(|method, path, _| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/jobs") => (201, json!({"metadata": {"name": "j", "uid": "u-1"}}).to_string()),
            ("POST", p) if p.ends_with("/secrets") => (201, "{}".to_string()),
            _ => (404, status_json(404)),
        })
    }

    fn posted_job(seen: &Seen) -> Option<Value> {
        let seen = seen.lock().unwrap();
        seen.iter()
            .find(|(m, p, _)| m == "POST" && path_of(p).ends_with("/jobs"))
            .map(|(_, _, b)| serde_json::from_slice(b).unwrap())
    }

    fn touched_secrets(seen: &Seen) -> bool {
        seen.lock().unwrap().iter().any(|(_, p, _)| path_of(p).contains("/secrets"))
    }

    #[tokio::test]
    async fn a_none_sandbox_creates_no_token_secret_and_deletes_none() {
        let (client, seen) = created_api();
        let t = sandbox_tool(crate::jobs::SandboxNetwork::None);
        let r = runner(client);
        // Credentials, delegation and identity passed by a confused caller are ignored.
        let _ = r.attempt(&t, &inv(), &PrincipalId(uuid::Uuid::new_v4()), &[], Some("d"), Some("i")).await;
        // The cleanup guard's spawned deletes: poll until the Job DELETE is observed (a positive control that the guard ran).
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !seen.lock().unwrap().iter().any(|(m, p, _)| m == "DELETE" && path_of(p).contains("/jobs/")) {
            assert!(std::time::Instant::now() < deadline, "the Job DELETE was never sent: {:?}", seen.lock().unwrap());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let job = posted_job(&seen).expect("a Job was created");
        assert!(!job.to_string().contains("kubeclaw-tool-token"), "{job}");
        assert!(!touched_secrets(&seen), "no Secret create, no Secret delete: {:?}", seen.lock().unwrap().iter().map(|(m, p, _)| format!("{m} {p}")).collect::<Vec<_>>());
        let pod = &job["spec"]["template"]["spec"];
        assert_eq!(pod["runtimeClassName"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn a_none_sandbox_is_refused_by_the_runner_itself_while_the_policy_is_missing() {
        let log = global_log();
        let (client, seen) = created_api_without_policy();
        let r = runner(client);
        let mut t = sandbox_tool(crate::jobs::SandboxNetwork::None);
        t.name = "sandbox-readyprobe-fg".into();
        t.sandbox.as_mut().unwrap().name = "readyprobe-fg".into();
        t.sandbox.as_mut().unwrap().egress_name = "sandbox:readyprobe-fg".into();
        let res = r.attempt(&t, &inv(), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await.unwrap();
        assert_eq!(res, JobResult::Error { exit_code: 1, stderr_tail: crate::jobs::SANDBOX_POLICY_MISSING.into() });
        assert!(posted_job(&seen).is_none(), "no Job POST");
        // Background path, same runner (the negative answer is cached, which is fine: still not ready).
        let mut req = start_req();
        req.tool = t.clone();
        assert!(matches!(r.start_background(&req).await.unwrap(), StartOutcome::Failed(_)));
        assert!(posted_job(&seen).is_none(), "no Job POST from start_background either");
        assert!(!touched_secrets(&seen));
        let text = String::from_utf8_lossy(&log.0.lock().unwrap()).to_string();
        assert!(
            text.lines().any(|l| l.contains("ERROR") && l.contains("sandbox network policy missing; refusing a network: none sandbox Job") && l.contains("sandbox-readyprobe-fg")),
            "{text}"
        );
        // A broker row is unaffected by the missing policy.
        let (client, seen) = created_api_without_policy();
        let r = runner(client);
        let b = sandbox_tool(crate::jobs::SandboxNetwork::Broker);
        let _ = r.attempt(&b, &inv(), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await;
        assert!(posted_job(&seen).is_some(), "a broker row still creates its Job");
    }

    #[tokio::test]
    async fn broker_and_profile_sandboxes_still_mint_and_create_the_token_secret() {
        // `Profile` is refused at spawn without a binding, so only `broker` reaches the apiserver here; the `profile` Job's
        // token volume is pinned in `sandbox_tests`.
        let (client, seen) = created_api();
        let t = sandbox_tool(crate::jobs::SandboxNetwork::Broker);
        let r = runner(client);
        let _ = r.attempt(&t, &inv(), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await;
        let job = posted_job(&seen).expect("a Job was created");
        assert!(seen.lock().unwrap().iter().any(|(m, p, _)| m == "POST" && path_of(p).ends_with("/secrets")));
        assert_eq!(job["spec"]["template"]["spec"]["volumes"][0]["name"], "token");
        assert_eq!(job["spec"]["template"]["metadata"]["labels"]["kubeclaw.io/workload"], "true");
        assert!(job["spec"]["template"]["metadata"]["labels"].get("kubeclaw.io/egress-profile").is_none());
    }

    #[tokio::test]
    async fn a_profile_sandbox_with_no_binding_is_refused_before_anything_is_created() {
        let t = sandbox_tool(crate::jobs::SandboxNetwork::Profile);
        // No profiles at all, and a profile bound to a TOOL of the same bare name: neither satisfies `sandbox:box`.
        for profiles in [None, Some(profiles_for("box", &t.image))] {
            let (client, seen) = created_api();
            let r = match &profiles {
                Some(p) => egress_runner(client, p),
                None => runner(client),
            };
            assert_eq!(JobRunner::egress_gate(&r, &t), crate::egress::EgressGate::Unbound);
            let res = r.attempt(&t, &inv(), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await.unwrap();
            match res {
                JobResult::Error { stderr_tail, .. } => {
                    assert_eq!(stderr_tail, crate::jobs::SANDBOX_REFUSED, "the model-facing text is the fixed refusal marker; the cause is logged")
                }
                other => panic!("expected a refusal, got {other:?}"),
            }
            assert!(seen.lock().unwrap().is_empty(), "nothing was sent to the apiserver");
            // The operator-facing cause is the clear one (logged at ERROR by tool_job_failed).
            let e = r.egress_for(&t).unwrap_err().to_string();
            assert!(e.contains("sandbox 'box' has network: profile but no egress profile binds 'sandbox:box'"), "{e}");
        }
    }

    #[tokio::test]
    async fn none_and_broker_sandboxes_never_apply_a_profile_even_one_bound_to_their_row_or_tool_name() {
        for network in [crate::jobs::SandboxNetwork::Broker, crate::jobs::SandboxNetwork::None] {
            let (client, seen) = created_api();
            let t = sandbox_tool(network);
            let r = egress_runner(client, &profiles_for("box", &t.image));
            assert!(r.egress_for(&t).unwrap().is_none());
            assert_eq!(JobRunner::egress_gate(&r, &t), crate::egress::EgressGate::Unbound);
            let _ = r.attempt(&t, &inv(), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await;
            let job = posted_job(&seen).expect("a Job was created");
            assert!(job["spec"]["template"]["metadata"]["labels"].get("kubeclaw.io/egress-profile").is_none(), "{network:?}");
            assert_eq!(job["spec"]["template"]["spec"]["dnsPolicy"], "None", "{network:?}");
        }
    }

    #[tokio::test]
    async fn a_none_sandbox_with_credentials_uses_or_services_is_refused_before_anything_is_sent() {
        let (client, seen) = created_api();
        let r = runner(client);
        let mut t = sandbox_tool(crate::jobs::SandboxNetwork::None);
        t.uses.attachments = true;
        t.credentials = vec!["web".into()];
        let who = PrincipalId(uuid::Uuid::new_v4());
        let res = r.attempt(&t, &inv(), &who, &[], None, None).await.unwrap();
        assert_eq!(res, JobResult::Error { exit_code: 1, stderr_tail: crate::jobs::SANDBOX_REFUSED.into() });
        let mut grant = crate::jobs::ServiceGrant::default();
        grant.envs.insert("SVC_URL".into(), "http://s".into());
        let t2 = sandbox_tool(crate::jobs::SandboxNetwork::None);
        let res = r.attempt_with(&t2, &inv(), &who, &[], None, None, &grant).await.unwrap();
        assert!(matches!(res, JobResult::Error { .. }));
        let mut t3 = sandbox_tool(crate::jobs::SandboxNetwork::Broker);
        t3.exec = None;
        assert!(matches!(r.attempt(&t3, &inv(), &who, &[], None, None).await.unwrap(), JobResult::Error { .. }));
        let mut req = start_req();
        req.tool = t;
        assert!(matches!(r.start_background(&req).await.unwrap(), StartOutcome::Failed(_)));
        assert!(seen.lock().unwrap().is_empty(), "nothing reached the apiserver");
    }

    fn policy_api(code: u16) -> (kube::Client, Seen) {
        route_client(move |method, path, _| match (method, path_of(path)) {
            ("GET", p) if p.ends_with("/networkpolicies/kubeclaw-sandbox-deny") => {
                if code == 200 {
                    (200, json!({"apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicy", "metadata": {"name": "kubeclaw-sandbox-deny"}, "spec": {"podSelector": {}}}).to_string())
                } else {
                    (code, status_json(code))
                }
            }
            _ => (404, status_json(404)),
        })
    }

    #[tokio::test]
    async fn the_runner_reads_the_deny_policy_once_per_thirty_seconds() {
        for (code, want) in [(200, true), (404, false), (500, false), (403, false)] {
            let (client, seen) = policy_api(code);
            let r = runner(client);
            assert_eq!(r.sandbox_network_ready().await, want, "status {code}");
            assert_eq!(r.sandbox_network_ready().await, want, "status {code} (cached)");
            let gets = seen.lock().unwrap().iter().filter(|(m, p, _)| m == "GET" && path_of(p).ends_with("/networkpolicies/kubeclaw-sandbox-deny")).count();
            assert_eq!(gets, 1, "status {code}: the second answer comes from the cache");
            assert!(seen.lock().unwrap().iter().all(|(m, _, _)| m == "GET"), "only a get");
        }
    }
}

/// Integration tests for `attach_and_feed_stdin` against a local fake attach websocket server (a real
/// `kube::Client` over plain http, speaking kube's `v4.channel.k8s.io` subprotocol).
#[cfg(test)]
mod stdin_delivery_tests {
    use super::*;
    use futures::StreamExt;
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
    use tokio_tungstenite::tungstenite::Message;

    #[derive(Clone, Copy)]
    enum Mode {
        /// Drop the TCP connection (no close handshake) right after the first binary stdin frame.
        DropAfterFirstFrame,
        /// Read every frame until the client's close frame.
        ReadUntilClose,
    }

    /// Serves one attach upgrade; returns the port and the stdin bytes (channel byte stripped) received.
    async fn fake_attach_server(mode: Mode) -> (u16, Arc<Mutex<Vec<u8>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let got: Arc<Mutex<Vec<u8>>> = Arc::default();
        let got_task = got.clone();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_hdr_async(tcp, |_: &Request, mut resp: Response| {
                resp.headers_mut()
                    .insert("sec-websocket-protocol", "v4.channel.k8s.io".parse().unwrap());
                Ok(resp)
            })
            .await
            .expect("ws upgrade");
            while let Some(Ok(msg)) = ws.next().await {
                match msg {
                    Message::Binary(b) if b.first() == Some(&0) => {
                        got_task.lock().unwrap().extend_from_slice(&b[1..]);
                        if matches!(mode, Mode::DropAfterFirstFrame) {
                            drop(ws); // abrupt: no close frame
                            return;
                        }
                    }
                    Message::Close(_) => return,
                    _ => {}
                }
            }
        });
        (port, got)
    }

    async fn feed(port: u16, payload: &[u8]) -> anyhow::Result<()> {
        let cfg = kube::Config::new(format!("http://127.0.0.1:{port}").parse().unwrap());
        let client = kube::Client::try_from(cfg).unwrap();
        let runner = K8sJobRunner::new(
            client.clone(),
            "kubeclaw".into(),
            KeyRing::generate("k1"),
            Catalog::default(),
            "10.96.0.53".into(),
            "kubeclaw-coordinator:test".into(),
        );
        let pods: Api<Pod> = Api::namespaced(client, "kubeclaw");
        runner.attach_and_feed_stdin(&pods, "p", "tool", payload).await
    }

    fn big_payload() -> Vec<u8> {
        (0..1500u32).map(|i| b'a' + (i % 26) as u8).collect()
    }

    #[tokio::test]
    async fn a_stream_dying_mid_delivery_is_an_error_not_a_truncated_success() {
        let (port, got) = fake_attach_server(Mode::DropAfterFirstFrame).await;
        let r = feed(port, &big_payload()).await;
        let err = r.expect_err("the attach stream died before the full payload was delivered");
        assert!(format!("{err:#}").contains("container 'tool'"), "error must name the container: {err:#}");
        assert!(got.lock().unwrap().len() < 1500, "the server really did see a truncated payload");
    }

    #[tokio::test]
    async fn a_fully_delivered_payload_succeeds() {
        let (port, got) = fake_attach_server(Mode::ReadUntilClose).await;
        let payload = big_payload();
        feed(port, &payload).await.expect("full delivery");
        // join() returns once the close frame is SENT; give the server task up to 5 s to finish reading.
        for _ in 0..250 {
            if got.lock().unwrap().len() == payload.len() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(*got.lock().unwrap(), payload);
    }
}

/// Command-template tools (docs/specs/2026-11-26-v2-exec-templates.md E1): the executor install init container, volume, mount and command, the
/// feed of the spec, and the install-failure text. The wrapper-tool goldens elsewhere in this file stay unchanged.
#[cfg(test)]
mod exec_tests {
    use super::*;
    use crate::jobs::{JobResult, ToolInvocation, ToolManifestRow};
    use serde_json::{json, Value};

    fn tool(exec: Option<Value>, needs_workspace: bool) -> ToolManifestRow {
        ToolManifestRow {
            sandbox: None,
            volumes: Vec::new(),
            requires_approval: false,
            parallel_safe: false,
            user_services: false,
            uses: Default::default(),
            name: "x_tool".to_string(),
            image: "example.com/x@sha256:1111111111111111111111111111111111111111111111111111111111111111".to_string(),
            description: "d".to_string(),
            args_json_schema: json!({}),
            credentials: vec![],
            resources: json!({}),
            timeout_seconds: 30,
            needs_workspace,
            identity_claims: None,
            background_deadline_seconds: None,
            background_reporting: false,
            scratch_mib: None,
            run_as: None,
            shm_mib: None,
            exec,
        }
    }

    fn inv(spec: Option<Value>) -> ToolInvocation {
        ToolInvocation {
            exec_spec: spec,
            mounts: Vec::new(),
            job_id: None,
            tool: "x_tool".into(),
            arguments: json!({"a": 1}),
            turn_id: "turn-1".into(),
            workspace: "/workspace/turn-1".into(),
        }
    }

    fn spec(t: &ToolManifestRow, attachments: Option<u64>) -> Value {
        let job = build_job_spec(
            "ns",
            "job-1",
            t,
            &inv(None),
            "kubeclaw-tool-token-job-1",
            &BTreeMap::new(),
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            attachments,
            false,
            false,
        )
        .unwrap();
        serde_json::to_value(job).unwrap()
    }

    fn pod(v: &Value) -> &Value {
        &v["spec"]["template"]["spec"]
    }

    fn by_name<'a>(list: &'a Value, name: &str) -> &'a Value {
        list.as_array().unwrap().iter().find(|e| e["name"] == name).unwrap_or_else(|| panic!("no {name} in {list}"))
    }

    fn install_container() -> Value {
        json!({
            "name": "kubeclaw-exec-install",
            "image": "kubeclaw-coordinator:e2e",
            "command": ["/usr/local/bin/kubeclaw-exec"],
            "args": ["install", "/.kubeclaw/exec"],
            "securityContext": {
                "readOnlyRootFilesystem": true,
                "allowPrivilegeEscalation": false,
                "capabilities": {"drop": ["ALL"]}
            },
            "resources": {
                "requests": {"cpu": "200m", "memory": "128Mi"},
                "limits": {"cpu": "200m", "memory": "128Mi"}
            },
            "volumeMounts": [{"name": "kubeclaw-exec", "mountPath": "/.kubeclaw"}]
        })
    }

    #[test]
    fn an_exec_tool_gets_the_install_init_container_the_volume_the_mount_and_the_command() {
        let t = tool(Some(json!({"argv": ["/bin/true"]})), false);
        let v = spec(&t, None);
        let init = &pod(&v)["initContainers"];
        assert_eq!(init.as_array().unwrap().len(), 1);
        assert_eq!(init[0], install_container(), "the install container, field for field");

        assert_eq!(by_name(&pod(&v)["volumes"], "kubeclaw-exec"), &json!({"name": "kubeclaw-exec", "emptyDir": {"sizeLimit": "16Mi"}}));
        let tool_c = &pod(&v)["containers"][0];
        assert_eq!(tool_c["command"], json!(["/.kubeclaw/exec"]));
        assert_eq!(tool_c["args"], json!([]));
        assert_eq!(
            by_name(&tool_c["volumeMounts"], "kubeclaw-exec"),
            &json!({"name": "kubeclaw-exec", "mountPath": "/.kubeclaw", "readOnly": true})
        );
        // The same fixed requests == limits as the workspace init container (the pod's QoS class is unchanged).
        let ws = tool(None, true);
        let w = spec(&ws, Some(10));
        let ws_init = by_name(&pod(&w)["initContainers"], "kubeclaw-workspace-init");
        assert_eq!(init[0]["resources"], ws_init["resources"]);
        assert_eq!(init[0]["securityContext"], ws_init["securityContext"]);
        // An install container needs no stdin.
        assert!(init[0].get("stdin").is_none() && init[0].get("stdinOnce").is_none());
    }

    /// The exec Job is the wrapper Job plus exactly the documented additions.
    #[test]
    fn an_exec_job_differs_from_the_wrapper_job_only_by_the_documented_additions() {
        let mut expected = spec(&tool(None, false), None);
        let p = &mut expected["spec"]["template"]["spec"];
        p["initContainers"] = json!([install_container()]);
        p["volumes"].as_array_mut().unwrap().push(json!({"name": "kubeclaw-exec", "emptyDir": {"sizeLimit": "16Mi"}}));
        let c = &mut p["containers"][0];
        c["volumeMounts"].as_array_mut().unwrap().push(json!({"name": "kubeclaw-exec", "mountPath": "/.kubeclaw", "readOnly": true}));
        c["command"] = json!(["/.kubeclaw/exec"]);
        c["args"] = json!([]);
        assert_eq!(spec(&tool(Some(json!({"argv": ["/bin/true"]})), false), None), expected);
    }

    #[test]
    fn with_attachments_the_install_container_is_first_and_the_workspace_init_is_found_by_name() {
        let t = tool(Some(json!({"argv": ["/bin/true"]})), true);
        let v = spec(&t, Some(1024));
        let init = &pod(&v)["initContainers"];
        let names: Vec<&str> = init.as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["kubeclaw-exec-install", "kubeclaw-workspace-init"]);
        let ws = by_name(init, "kubeclaw-workspace-init");
        assert_eq!(ws["args"], json!(["unpack-workspace", "/workspace/turn-1/attachments"]));
        assert_eq!(ws["stdin"], json!(true), "the workspace init still takes the attach feed");
        assert!(ws.get("command").is_none(), "the workspace init keeps the image entrypoint");
        assert_eq!(init[0], install_container());
        // Both volumes, one workspace mount for the tool, the executor mount read-only.
        let vols: Vec<&str> = pod(&v)["volumes"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert!(vols.contains(&"kubeclaw-exec") && vols.contains(&"workspace"), "{vols:?}");
        let ws_mount = by_name(&pod(&v)["containers"][0]["volumeMounts"], "workspace");
        assert_eq!(ws_mount["mountPath"], "/workspace/turn-1");
    }

    #[test]
    fn a_wrapper_job_has_no_executor_pieces() {
        let v = spec(&tool(None, true), Some(1024));
        let s = v.to_string();
        assert!(!s.contains("kubeclaw-exec") && !s.contains(".kubeclaw"), "{s}");
        assert!(pod(&v)["containers"][0].get("command").is_none() && pod(&v)["containers"][0].get("args").is_none());
    }

    #[test]
    fn the_tool_container_is_fed_the_spec_for_an_exec_tool_and_the_invocation_otherwise() {
        let exec = tool(Some(json!({"argv": ["/bin/true"]})), false);
        let s = json!({"v": 1, "argv": ["/bin/true"], "stdin": "", "cwd": "/tmp", "timeout_ms": 25000, "output_max_bytes": 262144});
        assert_eq!(serde_json::from_slice::<Value>(&stdin_document(&exec, &inv(Some(s.clone()))).unwrap()).unwrap(), s);
        assert!(stdin_document(&exec, &inv(None)).is_err(), "an exec tool without its spec is never fed the invocation");
        let wrapper = tool(None, false);
        let doc = serde_json::from_slice::<Value>(&stdin_document(&wrapper, &inv(None)).unwrap()).unwrap();
        assert_eq!(doc, json!({"tool": "x_tool", "arguments": {"a": 1}, "turn_id": "turn-1", "workspace": "/workspace/turn-1"}));
        // Even a stray spec never changes a wrapper's document.
        assert_eq!(stdin_document(&wrapper, &inv(Some(s))).unwrap(), serde_json::to_vec(&inv(None)).unwrap());
    }

    fn pod_with(init: Value) -> Pod {
        serde_json::from_value(json!({"metadata": {"name": "p1"}, "status": {"phase": "Pending", "initContainerStatuses": [init]}})).unwrap()
    }

    fn status(name: &str, state: Value) -> Value {
        json!({"name": name, "image": "i", "imageID": "", "ready": false, "restartCount": 0, "state": state})
    }

    #[test]
    fn install_failures_are_read_by_container_name() {
        const STARTED: &str = "2026-11-26T10:00:00Z";
        let n = "kubeclaw-exec-install";
        let reason = |state: Value| install_failure(&pod_with(status(n, state)));
        assert_eq!(reason(json!({"terminated": {"exitCode": 1, "reason": "Error", "startedAt": STARTED}})).as_deref(), Some("Error, exit code 1"));
        assert_eq!(reason(json!({"terminated": {"exitCode": 128, "startedAt": STARTED}})).as_deref(), Some("exit code 128"));
        for w in ["InvalidImageName", "CreateContainerError", "CreateContainerConfigError", "RunContainerError"] {
            assert_eq!(reason(json!({"waiting": {"reason": w}})).as_deref(), Some(w));
        }
        // The kubelet retries pulls; the call times out as for any image.
        for w in ["ErrImagePull", "ImagePullBackOff"] {
            assert_eq!(reason(json!({"waiting": {"reason": w}})), None, "{w}");
        }
        // Killed at the Job deadline before it ever started (synthetic terminated state, no startedAt): not an install failure.
        assert_eq!(
            reason(json!({"terminated": {"exitCode": 137, "reason": "ContainerStatusUnknown", "message": "The container could not be located when the pod was terminated"}})),
            None
        );
        assert_eq!(reason(json!({"terminated": {"exitCode": 0, "reason": "Completed"}})), None, "success is not a failure");
        assert_eq!(reason(json!({"waiting": {"reason": "PodInitializing"}})), None);
        assert_eq!(reason(json!({"running": {}})), None);
        // A failing workspace init is not an install failure.
        let ws = pod_with(status("kubeclaw-workspace-init", json!({"terminated": {"exitCode": 1, "reason": "Error"}})));
        assert_eq!(install_failure(&ws), None);
    }

    #[test]
    fn a_failed_install_ends_the_pod_wait_and_reads_as_tool_exited_1() {
        let failed = pod_with(status("kubeclaw-exec-install", json!({"terminated": {"exitCode": 1, "reason": "Error", "startedAt": "2026-11-26T10:00:00Z"}})));
        match classify_pod_wait(&failed, "kubeclaw-workspace-init").unwrap() {
            Some(PodWait::InstallFailed(r)) => assert_eq!(r, "Error, exit code 1"),
            _ => panic!("an install failure must end the wait"),
        }
        // Killed before it ever started (deadline): keep waiting, so `run()`'s own timeout reports it.
        let never = pod_with(status("kubeclaw-exec-install", json!({"terminated": {"exitCode": 137, "reason": "ContainerStatusUnknown"}})));
        assert!(classify_pod_wait(&never, "kubeclaw-workspace-init").unwrap().is_none());

        // Ordering: the install failure wins over a failing workspace init (the install runs first)...
        let both: Pod = serde_json::from_value(json!({"metadata": {"name": "p1"}, "status": {"phase": "Pending", "initContainerStatuses": [
            status("kubeclaw-exec-install", json!({"terminated": {"exitCode": 1, "reason": "Error", "startedAt": "2026-11-26T10:00:00Z"}})),
            status("kubeclaw-workspace-init", json!({"terminated": {"exitCode": 2, "reason": "Error", "startedAt": "2026-11-26T10:00:00Z"}})),
        ]}})).unwrap();
        assert!(matches!(classify_pod_wait(&both, "kubeclaw-workspace-init").unwrap(), Some(PodWait::InstallFailed(_))));
        // ...and a workspace-init failure alone is still InitFailedAfterFeed.
        let ws_only: Pod = serde_json::from_value(json!({"metadata": {"name": "p1"}, "status": {"phase": "Pending", "initContainerStatuses": [
            status("kubeclaw-exec-install", json!({"terminated": {"exitCode": 0, "reason": "Completed", "startedAt": "2026-11-26T10:00:00Z"}})),
            status("kubeclaw-workspace-init", json!({"terminated": {"exitCode": 2, "reason": "Error", "startedAt": "2026-11-26T10:00:00Z"}})),
        ]}})).unwrap();
        assert!(matches!(classify_pod_wait(&ws_only, "kubeclaw-workspace-init").unwrap(), Some(PodWait::InitFailedAfterFeed { exit_code: 2, .. })));
        // An install failure with the main container already running: the running container wins (the check order).
        let running: Pod = serde_json::from_value(json!({"metadata": {"name": "p1"}, "status": {"phase": "Running",
            "initContainerStatuses": [status("kubeclaw-exec-install", json!({"terminated": {"exitCode": 1, "reason": "Error", "startedAt": "2026-11-26T10:00:00Z"}}))],
            "containerStatuses": [{"name": "tool", "image": "i", "imageID": "", "ready": true, "restartCount": 0, "started": true, "state": {"running": {"startedAt": "2026-11-26T10:00:01Z"}}}]
        }})).unwrap();
        assert!(matches!(classify_pod_wait(&running, "kubeclaw-workspace-init").unwrap(), Some(PodWait::Running(_))));
        let ok = pod_with(status("kubeclaw-exec-install", json!({"terminated": {"exitCode": 0, "reason": "Completed"}})));
        assert!(classify_pod_wait(&ok, "kubeclaw-workspace-init").unwrap().is_none(), "a finished install keeps the wait going");

        let t = tool(Some(json!({"argv": ["/bin/true"]})), false);
        let result = install_failed("job-1", &t, &inv(None), "ErrImagePull");
        let content = crate::turn::job_result_to_content(result.clone());
        assert_eq!(
            content["content"][0]["text"],
            "tool exited 1: the command-template executor could not be installed (ErrImagePull)"
        );
        assert_eq!(content["isError"], true);
        assert!(matches!(&result, JobResult::Error { exit_code: 1, .. }));
        assert_eq!(crate::turn::failure::from_job_result(&result), Some(crate::turn::failure::FailureCode::ToolUnavailable));
    }
}

/// S6-S8/S18: the Job JSON of a sandbox row, and the readiness cache. The runner-level behaviour (no Secret for `none`, profile
/// resolution by `egress_name`) is in `background_tests`, which owns the mock apiserver.
#[cfg(test)]
mod sandbox_tests {
    use super::*;
    use crate::jobs::{SandboxJob, SandboxNetwork, ToolInvocation, ToolManifestRow};
    use super::background_tests::global_log;
    use serde_json::{json, Value};

    pub(super) fn sandbox_row(network: SandboxNetwork, runtime_class: Option<&str>) -> ToolManifestRow {
        ToolManifestRow {
            name: "sandbox-box".to_string(),
            image: "example.com/x@sha256:1111111111111111111111111111111111111111111111111111111111111111".to_string(),
            description: "d".to_string(),
            args_json_schema: json!({}),
            credentials: vec![],
            resources: json!({}),
            timeout_seconds: 30,
            needs_workspace: false,
            uses: Default::default(),
            identity_claims: None,
            background_deadline_seconds: None,
            background_reporting: false,
            user_services: false,
            requires_approval: false,
            parallel_safe: false,
            scratch_mib: None,
            run_as: None,
            shm_mib: None,
            exec: Some(json!({"argv": ["/bin/true"]})),
            sandbox: Some(SandboxJob {
                name: "box".into(),
                network,
                egress_name: "sandbox:box".into(),
                runtime_class: runtime_class.map(str::to_string),
                work_mib: 128,
            }),
            volumes: Vec::new(),
        }
    }

    fn inv() -> ToolInvocation {
        ToolInvocation {
            exec_spec: None,
            mounts: Vec::new(),
            job_id: None,
            tool: "sandbox-box".into(),
            arguments: json!({}),
            turn_id: "turn-1".into(),
            workspace: "/workspace/turn-1".into(),
        }
    }

    fn job(t: &ToolManifestRow, proxy: Option<&str>, deleg: bool, egress: Option<&crate::egress::Profile>) -> Value {
        let j = build_job_spec_with(
            "ns",
            "job-1",
            t,
            &inv(),
            "kubeclaw-tool-token-job-1",
            &BTreeMap::new(),
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            deleg,
            deleg,
            None,
            crate::config::DEFAULT_TOOL_SCRATCH_MAX_MIB,
            crate::config::DEFAULT_TOOL_SHM_MAX_MIB,
            proxy,
            egress,
        )
        .unwrap();
        serde_json::to_value(j).unwrap()
    }

    fn pod(v: &Value) -> &Value {
        &v["spec"]["template"]["spec"]
    }
    fn labels(v: &Value) -> &Value {
        &v["spec"]["template"]["metadata"]["labels"]
    }

    #[test]
    fn labels_per_network_mode() {
        for (n, mode, workload) in [
            (SandboxNetwork::None, "none", false),
            (SandboxNetwork::Broker, "broker", true),
            (SandboxNetwork::Profile, "profile", true),
        ] {
            let v = job(&sandbox_row(n, None), None, false, None);
            let l = labels(&v);
            assert_eq!(l["kubeclaw.io/source"], "sandbox");
            assert_eq!(l["kubeclaw.io/sandbox"], mode);
            assert_eq!(l["kubeclaw.io/tool"], "sandbox-box");
            assert_eq!(l["kubeclaw.io/tier"], "t3");
            assert_eq!(l.get("kubeclaw.io/workload").is_some(), workload, "{mode}: {l}");
            assert!(v["metadata"]["name"].as_str().unwrap().starts_with("kubeclaw-tool-sandbox-box-"), "{v}");
        }
    }

    #[test]
    fn a_none_sandbox_has_no_token_volume_mount_env_or_secret_reference() {
        // Even a caller that says delegation, identity and a proxy are wanted gets none of them.
        let v = job(&sandbox_row(SandboxNetwork::None, None), Some("broker:3128"), true, None);
        let s = v.to_string();
        assert!(!s.contains("kubeclaw-tool-token") && !s.contains("secretKeyRef") && !s.contains("\"secret\""), "{s}");
        assert!(!s.contains("KUBECLAW_PROXY") && !s.contains("HTTPS_PROXY") && !s.contains("DELEGATION"), "{s}");
        let names: Vec<&str> = pod(&v)["volumes"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["scratch", "kubeclaw-exec", "work"]);
        let mounts: Vec<&str> = pod(&v)["containers"][0]["volumeMounts"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();
        assert_eq!(mounts, ["scratch", "kubeclaw-exec", "work"]);
    }

    #[test]
    fn a_broker_sandbox_has_the_token_and_the_proxy_env_only_with_a_connect_credential() {
        let t = sandbox_row(SandboxNetwork::Broker, None);
        let with = job(&t, Some("broker:3128"), false, None);
        assert_eq!(pod(&with)["volumes"][0]["name"], "token");
        assert_eq!(pod(&with)["volumes"][0]["secret"]["secretName"], "kubeclaw-tool-token-job-1");
        let env = pod(&with)["containers"][0]["env"].as_array().unwrap().clone();
        assert!(env.iter().any(|e| e["name"] == "KUBECLAW_PROXY_TOKEN"));
        let without = job(&t, None, false, None);
        assert_eq!(pod(&without)["volumes"][0]["name"], "token", "the token mount is there either way");
        assert!(!without.to_string().contains("KUBECLAW_PROXY_TOKEN"));
    }

    #[test]
    fn runtime_class_work_volume_and_home() {
        let v = job(&sandbox_row(SandboxNetwork::None, Some("gvisor")), None, false, None);
        assert_eq!(pod(&v)["runtimeClassName"], "gvisor");
        let vols = pod(&v)["volumes"].as_array().unwrap();
        let work = vols.iter().find(|e| e["name"] == "work").unwrap();
        assert_eq!(work, &json!({"name": "work", "emptyDir": {"sizeLimit": "128Mi"}}), "disk-backed: no medium");
        let c = &pod(&v)["containers"][0];
        let m = c["volumeMounts"].as_array().unwrap().iter().find(|e| e["name"] == "work").unwrap().clone();
        assert_eq!(m, json!({"name": "work", "mountPath": "/work"}), "read-write");
        assert!(c["volumeMounts"].as_array().unwrap().iter().any(|e| e["name"] == "scratch" && e["mountPath"] == "/tmp"));
        let env = c["env"].as_array().unwrap();
        let homes: Vec<&Value> = env.iter().filter(|e| e["name"] == "HOME").collect();
        assert_eq!(homes.len(), 1, "one HOME: {env:?}");
        assert_eq!(homes[0]["value"], "/work");
        assert_eq!(env.last().unwrap()["name"], "HOME", "last, so it wins");
        assert!(env.iter().any(|e| e["name"] == "TMPDIR" && e["value"] == "/tmp"));
        // Without a runtime class the key is absent; the hardened context is unchanged.
        let plain = job(&sandbox_row(SandboxNetwork::None, None), None, false, None);
        assert!(pod(&plain).get("runtimeClassName").is_none());
        assert_eq!(pod(&plain)["enableServiceLinks"], false, "a sandbox pod sees no *_SERVICE_HOST envs");
        assert_eq!(pod(&plain)["containers"][0]["securityContext"], json!({"readOnlyRootFilesystem": true, "allowPrivilegeEscalation": false, "capabilities": {"drop": ["ALL"]}}));
        assert_eq!(pod(&plain)["securityContext"]["runAsUser"], 65532);
    }

    /// A none sandbox Job is the equivalent exec Job plus exactly the documented changes.
    #[test]
    fn a_none_sandbox_job_differs_from_the_equivalent_exec_job_only_by_the_documented_changes() {
        let mut exec_row = sandbox_row(SandboxNetwork::None, None);
        exec_row.sandbox = None;
        let mut expected = job(&exec_row, None, false, None);
        // Documented changes: pod labels, no token volume/mount, /work volume + mount, HOME=/work.
        let l = expected["spec"]["template"]["metadata"]["labels"].as_object_mut().unwrap();
        l.remove("kubeclaw.io/workload");
        l.insert("kubeclaw.io/source".into(), json!("sandbox"));
        l.insert("kubeclaw.io/sandbox".into(), json!("none"));
        let p = &mut expected["spec"]["template"]["spec"];
        p["enableServiceLinks"] = json!(false);
        let vols = p["volumes"].as_array_mut().unwrap();
        vols.retain(|e| e["name"] != "token");
        vols.push(json!({"name": "work", "emptyDir": {"sizeLimit": "128Mi"}}));
        let c = &mut p["containers"][0];
        let mounts = c["volumeMounts"].as_array_mut().unwrap();
        mounts.retain(|e| e["name"] != "token");
        mounts.push(json!({"name": "work", "mountPath": "/work"}));
        let env = c["env"].as_array_mut().unwrap();
        env.retain(|e| e["name"] != "HOME");
        env.push(json!({"name": "HOME", "value": "/work"}));
        // The row name is the same in both, so the job name is too.
        assert_eq!(job(&sandbox_row(SandboxNetwork::None, None), None, false, None), expected);
    }

    fn a_profile() -> crate::egress::Profile {
        serde_json::from_value(json!({"name": "scan", "tools": [{"name": "x", "image": "i"}], "dns": "cluster", "ping": true, "capabilities": ["NET_RAW"]})).unwrap()
    }

    #[test]
    fn only_a_profile_sandbox_takes_a_profile_and_the_key_is_the_egress_name() {
        let p = a_profile();
        let prof = job(&sandbox_row(SandboxNetwork::Profile, None), None, false, Some(&p));
        assert_eq!(labels(&prof)["kubeclaw.io/egress-profile"], "scan");
        assert_eq!(pod(&prof)["dnsPolicy"], "ClusterFirst");
        assert_eq!(pod(&prof)["volumes"][0]["name"], "token", "a profile sandbox keeps the token");
        assert_eq!(labels(&prof)["kubeclaw.io/workload"], "true");
        for n in [SandboxNetwork::None, SandboxNetwork::Broker] {
            let v = job(&sandbox_row(n, None), None, false, Some(&p));
            assert!(labels(&v).get("kubeclaw.io/egress-profile").is_none(), "{n:?}");
            assert_eq!(pod(&v)["dnsPolicy"], "None", "{n:?}");
        }
        // A registry tool still resolves by its own name.
        let mut tool = sandbox_row(SandboxNetwork::None, None);
        tool.sandbox = None;
        assert_eq!(egress_key(&tool), Some("sandbox-box"));
        assert_eq!(egress_key(&sandbox_row(SandboxNetwork::Profile, None)), Some("sandbox:box"));
        assert_eq!(egress_key(&sandbox_row(SandboxNetwork::Broker, None)), None);
        assert_eq!(egress_key(&sandbox_row(SandboxNetwork::None, None)), None);
    }

    #[test]
    fn work_mib_is_clamped_to_the_operator_scratch_ceiling() {
        let mut t = sandbox_row(SandboxNetwork::None, None);
        t.sandbox.as_mut().unwrap().work_mib = 100_000;
        let limit = |t: &ToolManifestRow, ceiling: u32| {
            let j = build_job_spec_with(
                "ns", "job-1", t, &inv(), "tok", &BTreeMap::new(), "10.96.0.53", "img", None, false, false, None,
                ceiling, crate::config::DEFAULT_TOOL_SHM_MAX_MIB, None, None,
            )
            .unwrap();
            let v = serde_json::to_value(j).unwrap();
            pod(&v)["volumes"].as_array().unwrap().iter().find(|e| e["name"] == "work").unwrap()["emptyDir"]["sizeLimit"].clone()
        };
        assert_eq!(limit(&t, 2048), "2048Mi", "above the ceiling yields the ceiling");
        assert_eq!(limit(&t, crate::config::DEFAULT_TOOL_SCRATCH_MAX_MIB), format!("{}Mi", crate::config::DEFAULT_TOOL_SCRATCH_MAX_MIB));
        t.sandbox.as_mut().unwrap().work_mib = 64;
        assert_eq!(limit(&t, 2048), "64Mi", "below the ceiling is kept");
        t.sandbox.as_mut().unwrap().work_mib = u32::MAX;
        assert_eq!(limit(&t, 2048), "2048Mi", "a huge value (beyond i32) is clamped, not defaulted");
    }

    #[test]
    fn a_tool_named_like_a_sandbox_gets_no_sandbox_labels() {
        let mut t = sandbox_row(SandboxNetwork::None, None);
        t.sandbox = None;
        let v = job(&t, None, false, None);
        assert!(labels(&v).get("kubeclaw.io/source").is_none() && labels(&v).get("kubeclaw.io/sandbox").is_none());
        assert_eq!(labels(&v)["kubeclaw.io/workload"], "true");
        assert!(pod(&v).get("runtimeClassName").is_none());
        assert!(pod(&v).get("enableServiceLinks").is_none(), "wrapper/template specs are unchanged");
        assert!(!pod(&v)["volumes"].to_string().contains("\"work\""));
    }

    // ----- ReadyCache -----

    #[tokio::test]
    async fn the_ready_cache_keeps_positives_thirty_seconds_and_negatives_five() {
        for (answer, ttl) in [(true, 30), (false, 5)] {
            let c = ReadyCache::default();
            let calls = std::sync::atomic::AtomicUsize::new(0);
            let t0 = std::time::Instant::now();
            let chk = || async {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok::<bool, String>(answer)
            };
            assert_eq!(c.get(t0, || t0, chk).await, answer);
            assert_eq!(c.get(t0 + Duration::from_secs(ttl - 1), || t0, chk).await, answer);
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1, "answer={answer}: cached");
            assert_eq!(c.get(t0 + Duration::from_secs(ttl), || t0, chk).await, answer);
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2, "answer={answer}: refreshed at {ttl} s");
        }
    }

    #[tokio::test]
    async fn the_ready_cache_turns_an_error_into_not_ready_cached_five_seconds_and_recovers() {
        let c = ReadyCache::default();
        let t0 = std::time::Instant::now();
        assert!(!c.get(t0, || t0, || async { Err::<bool, _>("boom".to_string()) }).await);
        // Within the negative TTL the (now true) check is not even asked.
        assert!(!c.get(t0 + Duration::from_secs(4), || t0, || async { Ok::<_, String>(true) }).await);
        assert!(c.get(t0 + Duration::from_secs(5), || t0 + Duration::from_secs(5), || async { Ok::<_, String>(true) }).await, "recovers after 5 s");
        // A positive then survives until 30 s after ITS check.
        assert!(c.get(t0 + Duration::from_secs(34), || t0 + Duration::from_secs(34), || async { Ok::<_, String>(false) }).await);
        assert!(!c.get(t0 + Duration::from_secs(35), || t0, || async { Ok::<_, String>(false) }).await);
    }

    #[tokio::test]
    async fn the_ready_cache_tells_a_missing_policy_from_a_failed_check() {
        use crate::jobs::NetworkState;
        let now = std::time::Instant::now();
        let c = ReadyCache::default();
        assert_eq!(c.get_state(now, || now, || async { Ok::<_, String>(false) }).await, NetworkState::Missing);
        let c = ReadyCache::default();
        assert_eq!(c.get_state(now, || now, || async { Err::<bool, _>("boom".to_string()) }).await, NetworkState::Unknown);
        let c = ReadyCache::default();
        assert_eq!(c.get_state(now, || now, || async { Ok::<_, String>(true) }).await, NetworkState::Ready);
    }

    #[tokio::test]
    async fn a_missing_policy_is_logged_at_error() {
        let log = global_log();
        let c = ReadyCache::default();
        let now = std::time::Instant::now();
        assert!(!c.get(now, || now, || async { Ok::<_, String>(false) }).await);
        let text = String::from_utf8_lossy(&log.0.lock().unwrap()).to_string();
        assert!(text.contains("ERROR") && text.contains("sandbox network policy is missing"), "{text}");
        // A failed check logs the (unique) cause at ERROR as well.
        let marker = format!("probe-{}", uuid::Uuid::new_v4());
        let c = ReadyCache::default();
        assert!(!c.get(now, || now, || async { Err::<bool, _>(marker.clone()) }).await);
        let text = String::from_utf8_lossy(&log.0.lock().unwrap()).to_string();
        assert!(
            text.lines().any(|l| l.contains("ERROR") && l.contains(&marker) && l.contains("could not check the sandbox network policy")),
            "{text}"
        );
    }

    #[tokio::test]
    async fn the_ready_cache_stamps_the_entry_after_the_check_so_a_slow_negative_is_not_born_expired() {
        let c = ReadyCache::default();
        let t0 = std::time::Instant::now();
        // The check "took" 5 s (the get timeout): the entry is stamped at its end, t0 + 5.
        let done = t0 + SANDBOX_GET_TIMEOUT;
        assert!(!c.get(t0, || done, || async { Err::<bool, _>("timed out".to_string()) }).await);
        // 1 s after the check finished the negative is still served (stamped at `t0`, it would have expired already).
        assert!(!c.get(done + Duration::from_secs(1), || done, || async { Ok::<_, String>(true) }).await);
        assert!(c.get(done + SANDBOX_NOT_READY_TTL, || done + SANDBOX_NOT_READY_TTL, || async { Ok::<_, String>(true) }).await);
    }

    fn gateway_none_row() -> ToolManifestRow {
        let mut t = sandbox_row(SandboxNetwork::None, None);
        t.uses.attachments = true;
        t.credentials = vec!["web".into()];
        t
    }

    #[test]
    fn a_none_row_gets_no_gateway_or_service_envs_even_if_the_caller_resolved_some() {
        let envs: BTreeMap<String, String> = [("KUBECLAW_GATEWAY_URL", "http://gw"), ("WEB_BASE_URL", "http://x")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let t = gateway_none_row();
        let j = build_job_spec_with("ns", "job-1", &t, &inv(), "tok", &envs, "10.96.0.53", "img", None, true, true, None, 256, 64, Some("b:1"), None).unwrap();
        let s = serde_json::to_string(&j).unwrap();
        assert!(!s.contains("KUBECLAW_") && !s.contains("WEB_BASE_URL"), "{s}");
        // A broker row keeps them.
        let mut b = t.clone();
        b.sandbox.as_mut().unwrap().network = SandboxNetwork::Broker;
        let j = build_job_spec_with("ns", "job-1", &b, &inv(), "tok", &envs, "10.96.0.53", "img", None, false, false, None, 256, 64, None, None).unwrap();
        assert!(serde_json::to_string(&j).unwrap().contains("KUBECLAW_GATEWAY_URL"));
    }

    #[test]
    fn check_sandbox_row_refuses_what_a_sandbox_may_not_carry() {
        use crate::jobs::{check_sandbox_row, ServiceGrant};
        let none = ServiceGrant::default();
        assert!(check_sandbox_row(&sandbox_row(SandboxNetwork::None, None), &none).is_ok());
        let mut plain = sandbox_row(SandboxNetwork::None, None);
        plain.sandbox = None;
        plain.exec = None;
        plain.needs_workspace = true;
        assert!(check_sandbox_row(&plain, &none).is_ok(), "a non-sandbox row is not this check's business");
        assert!(check_sandbox_row(&gateway_none_row(), &none).unwrap_err().to_string().contains("credentials"));
        let mut t = sandbox_row(SandboxNetwork::None, None);
        t.uses.attachments = true;
        assert!(check_sandbox_row(&t, &none).unwrap_err().to_string().contains("uses"));
        let mut t = sandbox_row(SandboxNetwork::None, None);
        t.background_reporting = true;
        assert!(check_sandbox_row(&t, &none).is_err());
        let mut t = sandbox_row(SandboxNetwork::None, None);
        t.user_services = true;
        assert!(check_sandbox_row(&t, &none).is_err());
        let mut grant = ServiceGrant::default();
        grant.envs.insert("SVC_URL".into(), "http://s".into());
        assert!(check_sandbox_row(&sandbox_row(SandboxNetwork::None, None), &grant).unwrap_err().to_string().contains("services"));
        // A broker sandbox may carry credentials and uses.
        let mut b = gateway_none_row();
        b.sandbox.as_mut().unwrap().network = SandboxNetwork::Broker;
        assert!(check_sandbox_row(&b, &none).is_ok());
        // The row and egress names must follow from the sandbox name; the work volume is at least 1 MiB.
        let mut t = sandbox_row(SandboxNetwork::None, None);
        t.name = "other".into();
        assert!(check_sandbox_row(&t, &none).unwrap_err().to_string().contains("sandbox-box"));
        let mut t = sandbox_row(SandboxNetwork::Profile, None);
        t.sandbox.as_mut().unwrap().egress_name = "sandbox-box".into();
        assert!(check_sandbox_row(&t, &none).unwrap_err().to_string().contains("egress name"));
        let mut t = sandbox_row(SandboxNetwork::None, None);
        t.sandbox.as_mut().unwrap().work_mib = 0;
        assert!(check_sandbox_row(&t, &none).unwrap_err().to_string().contains("work volume"));
        t.sandbox.as_mut().unwrap().work_mib = 1;
        assert!(check_sandbox_row(&t, &none).is_ok());
        // Every network: no exec marker, or a workspace.
        for n in [SandboxNetwork::None, SandboxNetwork::Broker, SandboxNetwork::Profile] {
            let mut t = sandbox_row(n, None);
            t.exec = None;
            assert!(check_sandbox_row(&t, &none).unwrap_err().to_string().contains("exec"), "{n:?}");
            assert!(stdin_document(&t, &inv()).is_err(), "{n:?}: never fed the plain invocation");
            let mut t = sandbox_row(n, None);
            t.needs_workspace = true;
            assert!(check_sandbox_row(&t, &none).unwrap_err().to_string().contains("workspace"), "{n:?}");
        }
    }

    #[tokio::test]
    async fn the_fake_runner_refuses_malformed_sandbox_rows_too() {
        use crate::jobs::{FakeJobRunner, JobRunner};
        let f = FakeJobRunner::new([("sandbox-box".to_string(), JobResult::Ok(json!({})))].into_iter().collect());
        let who = kubeclaw_store::PrincipalId(uuid::Uuid::new_v4());
        let mut t = sandbox_row(SandboxNetwork::None, None);
        t.exec = None;
        assert!(f.run(&t, &inv(), &who, &[], None, None).await.is_err());
        assert!(f.run(&gateway_none_row(), &inv(), &who, &[], None, None).await.is_err());
        let ok = sandbox_row(SandboxNetwork::None, None);
        let mut i = inv();
        i.exec_spec = Some(json!({"v": 1}));
        assert!(f.run(&ok, &i, &who, &[], None, None).await.is_ok());
        // The fake's own second lock: a none row is refused while not ready; a broker row is not.
        f.set_sandbox_network_ready(false);
        assert!(f.run(&ok, &i, &who, &[], None, None).await.is_err());
        assert!(f.run(&sandbox_row(SandboxNetwork::Broker, None), &i, &who, &[], None, None).await.is_ok());
    }

    #[tokio::test]
    async fn fake_and_disabled_runners_answer_per_the_spec() {
        use crate::jobs::{DisabledJobRunner, FakeJobRunner, JobRunner};
        let f = FakeJobRunner::new(Default::default());
        assert!(f.sandbox_network_ready().await, "the fake defaults to ready");
        f.set_sandbox_network_ready(false);
        assert!(!f.sandbox_network_ready().await);
        f.set_sandbox_network_ready(true);
        assert!(f.sandbox_network_ready().await);
        assert!(!DisabledJobRunner.sandbox_network_ready().await, "fail closed");
    }
}

#[cfg(test)]
mod warm_tests {
    use super::sandbox_tests::sandbox_row;
    use super::*;
    use crate::jobs::{SandboxNetwork, WarmPodSpec, WorkSource};
    use serde_json::{json, Value};

    fn spec(network: SandboxNetwork) -> WarmPodSpec {
        WarmPodSpec {
            pod_name: "kc-warm-1".into(),
            warm_id: uuid::Uuid::from_u128(7),
            tool: sandbox_row(network, Some("gvisor")),
            lifetime: Duration::from_secs(3600),
            work: WorkSource::EmptyDir,
        }
    }

    fn inv() -> ToolInvocation {
        ToolInvocation {
            exec_spec: None,
            mounts: Vec::new(),
            job_id: None,
            tool: "sandbox-box".into(),
            arguments: json!({}),
            turn_id: "turn-1".into(),
            workspace: "/workspace/turn-1".into(),
        }
    }

    fn per_call_job(t: &ToolManifestRow) -> Value {
        let j = build_job_spec_with(
            "ns",
            "job-1",
            t,
            &inv(),
            "tok",
            &BTreeMap::new(),
            "10.96.0.53",
            "img:init",
            None,
            false,
            false,
            None,
            crate::config::DEFAULT_TOOL_SCRATCH_MAX_MIB,
            crate::config::DEFAULT_TOOL_SHM_MAX_MIB,
            None,
            None,
        )
        .unwrap();
        serde_json::to_value(j).unwrap()
    }

    fn warm_pod(s: &WarmPodSpec) -> Value {
        let p = build_warm_pod(
            "ns",
            s,
            "10.96.0.53",
            "img:init",
            crate::config::DEFAULT_TOOL_SCRATCH_MAX_MIB,
            crate::config::DEFAULT_TOOL_SHM_MAX_MIB,
            None,
        )
        .unwrap();
        serde_json::to_value(p).unwrap()
    }

    fn drop_token(pod_spec: &mut Value) {
        let vols = pod_spec["volumes"].as_array_mut().unwrap();
        vols.retain(|v| v["name"] != "token");
        let mounts = pod_spec["containers"][0]["volumeMounts"].as_array_mut().unwrap();
        mounts.retain(|m| m["name"] != "token");
    }

    /// Goldens: the per-call Job of each sandbox mode, captured from `build_job_spec_with` BEFORE the shared builder
    /// refactor (daa8fe06~1), with the arguments of `per_call_job`. They catch drift the shared builder could otherwise
    /// introduce unseen. Update them only for a deliberate change to the per-call Job.
    #[test]
    fn the_per_call_jobs_are_byte_for_byte_the_pre_refactor_output() {
        for (network, golden) in [
            (SandboxNetwork::None, include_str!("testdata/per_call_job_none.json")),
            (SandboxNetwork::Broker, include_str!("testdata/per_call_job_broker.json")),
            (SandboxNetwork::Profile, include_str!("testdata/per_call_job_profile.json")),
        ] {
            let golden: Value = serde_json::from_str(golden).unwrap();
            assert_eq!(per_call_job(&spec(network).tool), golden, "{network:?}");
        }
    }

    #[test]
    fn the_warm_pod_is_the_per_call_sandbox_template_except_the_documented_differences() {
        for network in [SandboxNetwork::None, SandboxNetwork::Broker, SandboxNetwork::Profile] {
            let s = spec(network);
            let job = per_call_job(&s.tool);
            let pod = warm_pod(&s);
            assert_eq!(pod["kind"], "Pod");
            assert_eq!(pod["apiVersion"], "v1");
            assert!(pod["metadata"].get("ownerReferences").is_none(), "ownerless");
            assert_eq!(pod["metadata"]["name"], "kc-warm-1");

            // Expected = the per-call template with exactly the documented differences applied.
            let mut expect_spec = job["spec"]["template"]["spec"].clone();
            if network != SandboxNetwork::None {
                drop_token(&mut expect_spec);
            }
            expect_spec["containers"][0]["command"] = json!(["/.kubeclaw/exec", "serve"]);
            let c = expect_spec["containers"][0].as_object_mut().unwrap();
            for k in ["stdin", "stdinOnce", "tty"] {
                c.remove(k);
            }
            expect_spec["activeDeadlineSeconds"] = json!(3600);
            assert_eq!(pod["spec"], expect_spec, "{network:?}");

            let mut expect_labels = job["spec"]["template"]["metadata"]["labels"].clone();
            expect_labels["kubeclaw.io/warm"] = json!("true");
            expect_labels["kubeclaw.io/warm-id"] = json!(uuid::Uuid::from_u128(7).to_string());
            assert_eq!(pod["metadata"]["labels"], expect_labels, "{network:?}");
        }
    }

    #[test]
    fn labels_deadline_command_and_restrictions_of_the_warm_pod() {
        for network in [SandboxNetwork::None, SandboxNetwork::Broker, SandboxNetwork::Profile] {
            let pod = warm_pod(&spec(network));
            let l = &pod["metadata"]["labels"];
            assert_eq!(l["kubeclaw.io/source"], "sandbox");
            assert_eq!(l["kubeclaw.io/sandbox"], network.as_str());
            assert_eq!(l["kubeclaw.io/warm"], "true");
            assert_eq!(l["kubeclaw.io/warm-id"], "00000000-0000-0000-0000-000000000007");
            assert_eq!(pod["spec"]["activeDeadlineSeconds"], 3600);
            assert_eq!(pod["spec"]["restartPolicy"], "Never");
            assert_eq!(pod["spec"]["enableServiceLinks"], false);
            assert_eq!(pod["spec"]["automountServiceAccountToken"], false);
            assert_eq!(pod["spec"]["runtimeClassName"], "gvisor");
            assert_eq!(pod["spec"]["containers"][0]["command"], json!(["/.kubeclaw/exec", "serve"]));
            assert_eq!(pod["spec"]["containers"][0]["name"], crate::jobs::TOOL_CONTAINER_NAME);
            assert!(pod["spec"]["containers"][0].get("stdin").is_none());
            // The install init container is still there, writing /.kubeclaw/exec.
            assert_eq!(pod["spec"]["initContainers"][0]["args"], json!(["install", "/.kubeclaw/exec"]));
            // /work comes from the WorkSource (emptyDir, clamped).
            let work = pod["spec"]["volumes"].as_array().unwrap().iter().find(|v| v["name"] == "work").unwrap();
            assert_eq!(work["emptyDir"]["sizeLimit"], "128Mi");
            // No token anywhere, in any mode.
            assert!(!pod.to_string().contains("\"token\""), "{network:?}");
            // `none`: no workload label (the deny policy selects it by the sandbox label).
            assert_eq!(l.get("kubeclaw.io/workload").is_none(), network == SandboxNetwork::None);
        }
    }

    #[test]
    fn a_non_sandbox_row_is_refused_and_the_per_call_job_keeps_its_shape() {
        let mut s = spec(SandboxNetwork::None);
        s.tool.sandbox = None;
        assert!(build_warm_pod("ns", &s, "d", "i", 256, 64, None).is_err());
        for network in [SandboxNetwork::None, SandboxNetwork::Broker, SandboxNetwork::Profile] {
            let t = sandbox_row(network, None);
            let job = per_call_job(&t);
            assert_eq!(job["kind"], "Job");
            assert_eq!(job["spec"]["template"]["spec"]["containers"][0]["stdin"], true);
            assert_eq!(job["spec"]["template"]["spec"]["containers"][0]["command"], json!(["/.kubeclaw/exec"]));
            assert_eq!(job["spec"]["template"]["spec"]["restartPolicy"], "Never");
            assert_eq!(job["spec"]["activeDeadlineSeconds"], 30);
        }
    }

    #[test]
    fn warm_exec_line_is_one_newline_terminated_line() {
        // Compact serde_json escapes newlines inside strings, so a serialised spec never holds a raw one.
        let spec = json!({"v":1,"argv":["/bin/sh","-c","a\nb\r\nc"],"stdin":"x\ny\n","cwd":"/work","env":{"K":"l1\nl2"}});
        let bytes = serde_json::to_vec(&spec).unwrap();
        assert!(!bytes.contains(&b'\n'), "compact JSON has no raw newline");
        let line = warm_exec_line(&bytes).unwrap();
        assert_eq!(line.iter().filter(|b| **b == b'\n').count(), 1);
        assert_eq!(line.last(), Some(&b'\n'));
        assert_eq!(serde_json::from_slice::<Value>(&line).unwrap(), spec);
        // A caller-supplied trailing newline is not doubled; an embedded one is refused.
        assert_eq!(warm_exec_line(&line).unwrap(), line);
        assert!(warm_exec_line(b"{\"v\":\n1}").is_err());
    }

    #[tokio::test]
    async fn read_capped_returns_the_bytes_up_to_the_cap_and_aborts_beyond_it() {
        let data = vec![7u8; 20_000];
        assert_eq!(read_capped(&data[..], 20_000).await.unwrap(), data);
        assert_eq!(read_capped(&b""[..], 0).await.unwrap(), Vec::<u8>::new());
        assert!(matches!(read_capped(&data[..], 19_999).await, Err(crate::jobs::WarmExecError::OutputTooLarge)));
        assert!(matches!(read_capped(&data[..], 0).await, Err(crate::jobs::WarmExecError::OutputTooLarge)));
        // An endless reader is cut off at the cap (never buffered without bound).
        let r = tokio::io::repeat(1u8);
        assert!(matches!(read_capped(r, 100_000).await, Err(crate::jobs::WarmExecError::OutputTooLarge)));
    }

    #[test]
    fn warm_pod_of_maps_phase_labels_and_deletion() {
        let p: Pod = serde_json::from_value(json!({
            "metadata": {"name": "p", "creationTimestamp": "2026-11-26T10:00:00Z",
                "labels": {"kubeclaw.io/warm-id": "00000000-0000-0000-0000-000000000007"},
                "deletionTimestamp": "2026-11-26T11:00:00Z"},
            "status": {"phase": "Running"}
        }))
        .unwrap();
        let w = warm_pod_of(&p);
        assert_eq!(w.phase, crate::jobs::WarmPhase::Running);
        assert_eq!(w.warm_id, Some(uuid::Uuid::from_u128(7)));
        assert!(w.deleting);
        assert_eq!(w.created.to_rfc3339(), "2026-11-26T10:00:00+00:00");
        let q: Pod = serde_json::from_value(json!({"metadata": {"name": "q", "labels": {"kubeclaw.io/warm-id": "nope"}}})).unwrap();
        let w = warm_pod_of(&q);
        assert_eq!((w.phase, w.warm_id, w.deleting), (crate::jobs::WarmPhase::Unknown, None, false));
    }

    #[tokio::test]
    async fn warm_pod_calls_hit_the_namespaced_pod_api() {
        use super::background_tests::{path_of, route_client, runner, status_json};
        use crate::jobs::JobRunner;
        let not_found = json!({"apiVersion": "v1", "kind": "Status", "status": "Failure", "reason": "NotFound", "code": 404, "message": "pods \"gone\" not found"}).to_string();
        let (client, seen) = route_client(move |method, path, _| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/namespaces/kubeclaw/pods") => (201, json!({"metadata": {"name": "kc-warm-1"}}).to_string()),
            ("DELETE", p) if p.ends_with("/pods/gone") => (404, not_found.clone()),
            ("GET", p) if p.ends_with("/pods/gone") => (404, not_found.clone()),
            ("DELETE", p) if p.ends_with("/pods/there") => (200, json!({"metadata": {"name": "there"}}).to_string()),
            ("GET", p) if p.ends_with("/pods/there") => (200, json!({"metadata": {"name": "there"}, "status": {"phase": "Running"}}).to_string()),
            ("GET", p) if p.ends_with("/pods/pending") => (200, json!({"metadata": {"name": "pending"}, "status": {"phase": "Failed"}}).to_string()),
            ("GET", p) if p.ends_with("/pods") => (200, json!({"apiVersion": "v1", "kind": "PodList", "metadata": {}, "items": [
                {"metadata": {"name": "a", "creationTimestamp": "2026-11-26T10:00:00Z", "labels": {"kubeclaw.io/warm-id": "00000000-0000-0000-0000-000000000007"}}, "status": {"phase": "Pending"}}
            ]}).to_string()),
            _ => (404, status_json(404)),
        });
        let r = runner(client);
        assert!(!r.warm_available(), "unavailable until the probe allowed it");
        r.warm_start(&spec(SandboxNetwork::Broker)).await.unwrap();
        {
            let seen = seen.lock().unwrap();
            let (_, _, body) = seen.iter().find(|(m, p, _)| m == "POST" && p.contains("/namespaces/kubeclaw/pods")).unwrap();
            let pod: Value = serde_json::from_slice(body).unwrap();
            assert_eq!(pod["kind"], "Pod");
            assert_eq!(pod["metadata"]["labels"]["kubeclaw.io/warm"], "true");
        }
        r.warm_delete("there").await.unwrap();
        r.warm_delete("gone").await.unwrap();
        {
            let seen = seen.lock().unwrap();
            let (_, p, body) = seen.iter().find(|(m, p, _)| m == "DELETE" && p.contains("/pods/there")).unwrap();
            let v: Value = serde_json::from_slice(body).unwrap();
            assert_eq!(v["gracePeriodSeconds"], 5, "{p}");
        }
        assert!(r.warm_pod_exists("there").await.unwrap());
        assert!(!r.warm_pod_exists("gone").await.unwrap());
        r.warm_wait_running("there", Duration::from_secs(2)).await.unwrap();
        assert!(r.warm_wait_running("pending", Duration::from_secs(2)).await.is_err(), "Failed ends the wait");
        let pods = r.warm_pods().await.unwrap();
        assert_eq!(pods.len(), 1);
        assert_eq!(pods[0].phase, crate::jobs::WarmPhase::Pending);
        let seen = seen.lock().unwrap();
        let list = seen.iter().find(|(m, p, _)| m == "GET" && p.contains("labelSelector")).expect("a label-selected list");
        assert!(list.1.contains("kubeclaw.io%2Fsource%3Dsandbox%2Ckubeclaw.io%2Fwarm%3Dtrue") || list.1.contains("kubeclaw.io/source=sandbox,kubeclaw.io/warm=true"), "{}", list.1);
    }

    #[tokio::test]
    async fn the_probe_caches_the_access_review_answer() {
        use super::background_tests::{path_of, route_client, runner};
        use crate::jobs::JobRunner;
        for allowed in [true, false] {
            let (client, seen) = route_client(move |method, path, _| match (method, path_of(path)) {
                ("POST", p) if p.ends_with("/selfsubjectaccessreviews") => (201, json!({"apiVersion": "authorization.k8s.io/v1", "kind": "SelfSubjectAccessReview", "metadata": {}, "spec": {}, "status": {"allowed": allowed}}).to_string()),
                _ => (500, String::new()),
            });
            let r = runner(client);
            assert_eq!(r.probe_warm_exec().await, allowed);
            assert_eq!(r.warm_available(), allowed);
            let seen = seen.lock().unwrap();
            let body: Value = serde_json::from_slice(&seen[0].2).unwrap();
            assert_eq!(body["spec"]["resourceAttributes"], json!({"namespace": "kubeclaw", "verb": "create", "resource": "pods", "subresource": "exec"}));
        }
    }

    #[tokio::test]
    async fn the_default_runner_methods_refuse_and_the_fake_keeps_state() {
        use crate::jobs::{DisabledJobRunner, FakeJobRunner, JobRunner, WarmExecError};
        let d = DisabledJobRunner;
        let s = spec(SandboxNetwork::None);
        assert!(!d.warm_available());
        assert!(d.warm_start(&s).await.unwrap_err().to_string().contains("warm sandboxes are not available"));
        assert!(d.warm_pods().await.is_err() && d.warm_delete("p").await.is_err() && d.warm_pod_exists("p").await.is_err());
        assert!(matches!(d.warm_exec("p", vec![], Duration::from_secs(1), 10).await, Err(WarmExecError::Connection(_))));

        let f = FakeJobRunner::new(Default::default());
        assert!(f.warm_available());
        f.warm_start(&s).await.unwrap();
        f.warm_wait_running("kc-warm-1", Duration::from_secs(1)).await.unwrap();
        assert!(f.warm_pod_exists("kc-warm-1").await.unwrap());
        assert_eq!(f.warm_pods().await.unwrap().len(), 1);
        let out = f.warm_exec("kc-warm-1", br#"{"v":1,"argv":["/bin/ls","/work"]}"#.to_vec(), Duration::from_secs(1), 4096).await.unwrap();
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["content"][0]["text"], "/bin/ls /work");
        assert_eq!(v["_meta"]["kubeclaw/exec"]["exit_code"], 0);
        f.script_warm_exec(Err(WarmExecError::Deadline));
        assert!(matches!(f.warm_exec("kc-warm-1", vec![], Duration::from_secs(1), 4096).await, Err(WarmExecError::Deadline)));
        assert!(matches!(f.warm_exec("kc-warm-1", br#"{"argv":["a"]}"#.to_vec(), Duration::from_secs(1), 5).await, Err(WarmExecError::OutputTooLarge)));
        assert_eq!((f.warm_starts(), f.warm_execs()), (1, 3));
        f.warm_delete("kc-warm-1").await.unwrap();
        f.warm_delete("kc-warm-1").await.unwrap();
        assert_eq!((f.warm_deletes(), f.warm_pod_exists("kc-warm-1").await.unwrap()), (2, false));
        f.set_warm_start_fails(true);
        assert!(f.warm_start(&s).await.is_err());
        f.set_warm_start_fails(false);
        f.set_warm_wait_fails(true);
        f.warm_start(&s).await.unwrap();
        assert!(f.warm_wait_running("kc-warm-1", Duration::from_secs(1)).await.is_err());
    }

    use super::background_tests::status_json;

    fn access_review(allowed: bool) -> (u16, String) {
        (201, json!({"apiVersion": "authorization.k8s.io/v1", "kind": "SelfSubjectAccessReview", "metadata": {}, "spec": {}, "status": {"allowed": allowed}}).to_string())
    }

    #[tokio::test]
    async fn a_transient_probe_failure_is_not_cached_and_a_later_probe_decides() {
        use super::background_tests::{path_of, route_client, runner};
        use crate::jobs::JobRunner;
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c = calls.clone();
        let (client, _seen) = route_client(move |method, path, _| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/selfsubjectaccessreviews") => {
                if c.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 { (500, status_json(500)) } else { access_review(true) }
            }
            _ => (500, String::new()),
        });
        let r = runner(client);
        assert!(!r.probe_warm_exec().await, "the first probe failed");
        assert!(!r.warm_available(), "unknown counts as unavailable, and is not a cached denial");
        assert_eq!(r.warm_probe.state.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(r.probe_warm_exec().await, "the next probe is allowed");
        assert!(r.warm_available());
    }

    #[tokio::test]
    async fn warm_available_reprobes_in_the_background_while_the_answer_is_unknown() {
        use super::background_tests::{path_of, route_client, runner};
        use crate::jobs::JobRunner;
        let (client, seen) = route_client(move |method, path, _| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/selfsubjectaccessreviews") => access_review(true),
            _ => (500, String::new()),
        });
        let r = runner(client);
        assert!(!r.warm_available(), "the first call answers false and starts a probe");
        let t = std::time::Instant::now();
        while !r.warm_available() {
            assert!(t.elapsed() < Duration::from_secs(5), "the background probe never landed");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(seen.lock().unwrap().iter().filter(|(m, _, _)| m == "POST").count(), 1, "one probe, not one per call");
    }

    #[tokio::test]
    async fn wait_running_tolerates_three_transient_errors_but_not_a_missing_or_deleting_pod() {
        use super::background_tests::{path_of, route_client, runner};
        use crate::jobs::JobRunner;
        let n = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (n1, n2) = (n.clone(), n.clone());
        let (client, _s) = route_client(move |method, path, _| match (method, path_of(path)) {
            ("GET", p) if p.ends_with("/pods/flaky") => {
                if n1.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 3 { (500, status_json(500)) } else { (200, json!({"metadata": {"name": "flaky"}, "status": {"phase": "Running"}}).to_string()) }
            }
            ("GET", p) if p.ends_with("/pods/down") => {
                n2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                (500, status_json(500))
            }
            ("GET", p) if p.ends_with("/pods/dying") => (200, json!({"metadata": {"name": "dying", "deletionTimestamp": "2026-11-26T10:00:00Z"}, "status": {"phase": "Running"}}).to_string()),
            _ => (404, status_json(404)),
        });
        let r = runner(client);
        r.warm_wait_running("flaky", Duration::from_secs(20)).await.unwrap();
        assert_eq!(n.load(std::sync::atomic::Ordering::SeqCst), 4);
        n.store(0, std::sync::atomic::Ordering::SeqCst);
        assert!(r.warm_wait_running("down", Duration::from_secs(20)).await.is_err());
        assert_eq!(n.load(std::sync::atomic::Ordering::SeqCst), 4, "the 4th consecutive error is fatal");
        let e = r.warm_wait_running("dying", Duration::from_secs(20)).await.unwrap_err();
        assert!(e.to_string().contains("deleted"), "{e}");
        let e = r.warm_wait_running("missing", Duration::from_secs(20)).await.unwrap_err();
        assert!(e.to_string().contains("does not exist"), "{e}");
    }

    #[tokio::test]
    async fn a_403_on_create_is_recognised_as_not_enabled_and_other_errors_are_not() {
        use super::background_tests::{path_of, route_client, runner};
        use crate::jobs::JobRunner;
        for (code, forbidden) in [(403u16, true), (500, false)] {
            let (client, _s) = route_client(move |method, path, _| match (method, path_of(path)) {
                ("POST", p) if p.ends_with("/namespaces/kubeclaw/pods") => (code, status_json(code)),
                _ => (404, status_json(404)),
            });
            let e = runner(client).warm_start(&spec(SandboxNetwork::Broker)).await.unwrap_err();
            assert_eq!(warm_forbidden(&e), forbidden, "{e:#}");
        }
        assert!(!warm_forbidden(&anyhow::anyhow!("plain")));
    }

    #[test]
    fn a_warm_pod_needs_a_lifetime_of_at_least_a_second() {
        let mut s = spec(SandboxNetwork::None);
        s.lifetime = Duration::from_millis(900);
        assert!(build_warm_pod("ns", &s, "d", "i", 256, 64, None).is_err());
        s.lifetime = Duration::from_secs(1);
        assert_eq!(warm_pod(&s)["spec"]["activeDeadlineSeconds"], 1);
    }

    #[tokio::test]
    async fn the_fake_enforces_running_pods_one_line_specs_and_models_a_slow_delete() {
        use crate::jobs::{FakeJobRunner, JobRunner, WarmExecError, WarmPhase};
        let f = FakeJobRunner::new(Default::default());
        let s = spec(SandboxNetwork::None);
        f.warm_start(&s).await.unwrap();
        let ok = br#"{"v":1,"argv":["/bin/true"]}"#.to_vec();
        f.set_warm_phase("kc-warm-1", WarmPhase::Pending);
        assert!(matches!(f.warm_exec("kc-warm-1", ok.clone(), Duration::from_secs(1), 4096).await, Err(WarmExecError::Connection(_))));
        f.set_warm_phase("kc-warm-1", WarmPhase::Running);
        assert!(f.warm_exec("kc-warm-1", ok.clone(), Duration::from_secs(1), 4096).await.is_ok());
        let multi = b"{\"v\":1,\n\"argv\":[]}".to_vec();
        assert!(matches!(f.warm_exec("kc-warm-1", multi, Duration::from_secs(1), 4096).await, Err(WarmExecError::Connection(_))));

        f.set_warm_id_hidden("kc-warm-1", true);
        assert_eq!(f.warm_pods().await.unwrap()[0].warm_id, None);
        f.set_warm_id_hidden("kc-warm-1", false);
        assert_eq!(f.warm_pods().await.unwrap()[0].warm_id, Some(s.warm_id));

        f.set_warm_delete_leaves_pod(true);
        f.warm_delete("kc-warm-1").await.unwrap();
        assert!(f.warm_pod_exists("kc-warm-1").await.unwrap());
        assert!(f.warm_pods().await.unwrap()[0].deleting);
        f.set_warm_delete_leaves_pod(false);
        f.warm_delete("kc-warm-1").await.unwrap();
        assert!(!f.warm_pod_exists("kc-warm-1").await.unwrap());
    }
}

#[cfg(test)]
mod volume_tests {
    use super::background_tests::{path_of, route_client, runner, status_json};
    use super::*;
    use crate::jobs::{JobRunner, VolumeMount, VolumeSpec};
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn row() -> ToolManifestRow {
        serde_json::from_value(json!({
            "name": "voltool", "image": "example.com/x@sha256:1111111111111111111111111111111111111111111111111111111111111111",
            "description": "d", "args_json_schema": {}, "credentials": [], "resources": {}, "timeout_seconds": 30, "needs_workspace": false
        }))
        .unwrap()
    }

    fn inv(mounts: Vec<VolumeMount>) -> ToolInvocation {
        ToolInvocation {
            exec_spec: None,
            mounts,
            job_id: None,
            tool: "voltool".into(),
            arguments: json!({}),
            turn_id: "turn-00000001".into(),
            workspace: "/workspace/turn-00000001".into(),
        }
    }

    fn job(t: &ToolManifestRow, i: &ToolInvocation) -> Value {
        let j = build_job_spec("ns", "job-1", t, i, "tok", &BTreeMap::new(), "10.96.0.53", "img:init", None, false, false).unwrap();
        serde_json::to_value(j).unwrap()
    }

    /// An id whose first 12 hex digits (the PVC name suffix) are `n`.
    fn vid(n: u128) -> uuid::Uuid {
        uuid::Uuid::from_u128(n << 80)
    }

    fn managed(path: &str, ro: bool, id: u128) -> VolumeMount {
        let id = vid(id);
        VolumeMount { claim: crate::jobs::volume_pvc_name(id), path: path.into(), read_only: ro, volume_id: Some(id) }
    }

    fn deployment(path: &str) -> VolumeMount {
        VolumeMount { claim: "shared-data".into(), path: path.into(), read_only: true, volume_id: None }
    }

    #[test]
    fn mounts_append_volumes_and_mounts_after_every_existing_one_in_order() {
        let t = row();
        let base = job(&t, &inv(vec![]));
        let withm = job(&t, &inv(vec![managed("/data", false, 1), deployment("/ref")]));
        let pod = &withm["spec"]["template"]["spec"];
        let base_pod = &base["spec"]["template"]["spec"];
        let names: Vec<&str> = pod["volumes"].as_array().unwrap().iter().map(|v| v["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["token", "scratch", "vol-0", "vol-1"]);
        assert_eq!(pod["volumes"][2]["persistentVolumeClaim"], json!({"claimName": "kc-vol-000000000001", "readOnly": false}));
        assert_eq!(pod["volumes"][3]["persistentVolumeClaim"], json!({"claimName": "shared-data", "readOnly": true}));
        let mounts = pod["containers"][0]["volumeMounts"].as_array().unwrap();
        let base_mounts = base_pod["containers"][0]["volumeMounts"].as_array().unwrap();
        assert_eq!(&mounts[..base_mounts.len()], &base_mounts[..], "existing mounts keep their place");
        assert_eq!(mounts[base_mounts.len()], json!({"name": "vol-0", "mountPath": "/data", "readOnly": false}));
        assert_eq!(mounts[base_mounts.len() + 1], json!({"name": "vol-1", "mountPath": "/ref", "readOnly": true}));
        assert_eq!(&pod["volumes"].as_array().unwrap()[..2], &base_pod["volumes"].as_array().unwrap()[..]);
    }

    #[test]
    fn labels_and_fs_group_change_policy_appear_only_with_a_managed_mount() {
        let t = row();
        let none = job(&t, &inv(vec![]));
        assert!(none["spec"]["template"]["spec"]["securityContext"].get("fsGroupChangePolicy").is_none());
        let labels = none["spec"]["template"]["metadata"]["labels"].as_object().unwrap();
        assert!(!labels.keys().any(|k| k.starts_with("kubeclaw.io/volume")), "{labels:?}");

        // A deployment claim alone is not managed: no labels, no policy.
        let dep = job(&t, &inv(vec![deployment("/ref")]));
        assert!(dep["spec"]["template"]["spec"]["securityContext"].get("fsGroupChangePolicy").is_none());
        assert!(!dep["spec"]["template"]["metadata"]["labels"].as_object().unwrap().keys().any(|k| k.starts_with("kubeclaw.io/volume")));

        let (a, b) = (vid(0xa), vid(0xb));
        let m = job(&t, &inv(vec![managed("/a", false, 0xa), deployment("/ref"), managed("/b", true, 0xb)]));
        let sc = &m["spec"]["template"]["spec"]["securityContext"];
        assert_eq!(sc["fsGroupChangePolicy"], "OnRootMismatch");
        assert_eq!(sc["fsGroup"], 65532);
        let l = &m["spec"]["template"]["metadata"]["labels"];
        assert_eq!(l["kubeclaw.io/volumes"], "true");
        assert_eq!(l["kubeclaw.io/volume-id-0"], a.to_string());
        assert_eq!(l["kubeclaw.io/volume-id-2"], b.to_string(), "the label index is the mount's position");
        assert!(l.get("kubeclaw.io/volume-id-1").is_none(), "a deployment claim carries no id label");
        // The tier/tool/workload labels are untouched.
        assert_eq!(l["kubeclaw.io/workload"], "true");
        assert_eq!(l["kubeclaw.io/tool"], "voltool");
    }

    #[test]
    fn a_call_without_mounts_is_unchanged_from_the_golden() {
        // The goldens themselves (job-unprofiled.json, per_call_job_*.json) are checked by their own tests, which build with
        // no mounts; here: the mounts field alone changes nothing about the document.
        let t = row();
        let plain = job(&t, &inv(vec![]));
        let text = plain.to_string();
        assert!(!text.contains("persistentVolumeClaim") && !text.contains("fsGroupChangePolicy") && !text.contains("vol-0"));
    }

    fn sandbox_job(mounts: Vec<VolumeMount>) -> anyhow::Result<Value> {
        let sb = super::sandbox_tests::sandbox_row(crate::jobs::SandboxNetwork::Broker, None);
        let mut i = inv(mounts);
        i.tool = sb.name.clone();
        build_job_spec("ns", "job-1", &sb, &i, "tok", &BTreeMap::new(), "10.96.0.53", "img:init", None, false, false).map(|j| serde_json::to_value(j).unwrap())
    }

    #[test]
    fn a_sandbox_work_mount_replaces_the_emptydir_and_keeps_home_labels_and_policy() {
        let plain = sandbox_job(vec![]).unwrap();
        let j = sandbox_job(vec![managed("/work", false, 7)]).unwrap();
        let pod = &j["spec"]["template"]["spec"];
        let work: Vec<&Value> = pod["volumes"].as_array().unwrap().iter().filter(|v| v["name"] == "work").collect();
        assert_eq!(work.len(), 1, "exactly one work volume");
        assert_eq!(work[0], &json!({"name": "work", "persistentVolumeClaim": {"claimName": "kc-vol-000000000007", "readOnly": false}}));
        assert!(pod["volumes"].as_array().unwrap().iter().all(|v| v.get("emptyDir").is_none() || v["name"] != "work"));
        let mounts = pod["containers"][0]["volumeMounts"].as_array().unwrap();
        assert_eq!(mounts.iter().filter(|m| m["mountPath"] == "/work").count(), 1);
        assert_eq!(mounts.iter().find(|m| m["mountPath"] == "/work").unwrap()["name"], "work");
        let env = pod["containers"][0]["env"].as_array().unwrap();
        assert_eq!(env.last().unwrap(), &json!({"name": "HOME", "value": "/work"}));
        assert_eq!(pod["securityContext"]["fsGroupChangePolicy"], "OnRootMismatch");
        let l = &j["spec"]["template"]["metadata"]["labels"];
        assert_eq!(l["kubeclaw.io/volume-id-0"], vid(7).to_string());
        assert_eq!(l["kubeclaw.io/volumes"], "true");
        // Without the mount the work volume is the emptyDir, as before.
        assert!(plain["spec"]["template"]["spec"]["volumes"].as_array().unwrap().iter().any(|v| v["name"] == "work" && v.get("emptyDir").is_some()));
    }

    #[test]
    fn duplicate_mount_paths_and_a_non_sandbox_work_mount_are_refused() {
        let t = row();
        let dup = build_job_spec("ns", "j", &t, &inv(vec![managed("/d", false, 1), managed("/d", false, 2)]), "tok", &BTreeMap::new(), "10.96.0.53", "i", None, false, false);
        assert!(dup.unwrap_err().to_string().contains("share the path"));
        let w = build_job_spec("ns", "j", &t, &inv(vec![managed("/work", false, 1)]), "tok", &BTreeMap::new(), "10.96.0.53", "i", None, false, false);
        assert!(w.is_err());
        assert!(sandbox_job(vec![managed("/work", false, 1), deployment("/work")]).is_err());
    }

    fn spec(id: u128, sc: Option<&str>) -> VolumeSpec {
        let id = vid(id);
        VolumeSpec { pvc_name: crate::jobs::volume_pvc_name(id), volume_id: id, class: "scratch".into(), size_mib: 512, storage_class: sc.map(str::to_string) }
    }

    fn pvc_json(name: &str, labels: Value) -> Value {
        json!({"apiVersion": "v1", "kind": "PersistentVolumeClaim", "metadata": {"name": name, "labels": labels, "creationTimestamp": "2026-11-26T10:00:00Z"}, "spec": {"accessModes": ["ReadWriteOnce"]}})
    }

    #[tokio::test]
    async fn volume_create_posts_an_ownerless_labelled_rwo_claim_and_omits_the_default_storage_class() {
        let (client, seen) = route_client(|method, path, body| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/persistentvolumeclaims") => (201, String::from_utf8(body.to_vec()).unwrap()),
            _ => (500, String::new()),
        });
        let r = runner(client);
        r.volume_create(&spec(0x1234, None)).await.unwrap();
        r.volume_create(&spec(0x1234, Some("fast"))).await.unwrap();
        let seen = seen.lock().unwrap();
        let a: Value = serde_json::from_slice(&seen[0].2).unwrap();
        let b: Value = serde_json::from_slice(&seen[1].2).unwrap();
        let id = vid(0x1234).to_string();
        assert_eq!(a["metadata"]["name"], "kc-vol-000000001234");
        assert_eq!(a["metadata"]["labels"], json!({"kubeclaw.io/volume": "true", "kubeclaw.io/volume-id": id, "kubeclaw.io/volume-class": "scratch"}));
        assert!(a["metadata"].get("ownerReferences").is_none());
        assert_eq!(a["spec"]["accessModes"], json!(["ReadWriteOnce"]));
        assert_eq!(a["spec"]["resources"]["requests"]["storage"], "512Mi");
        assert!(a["spec"].get("storageClassName").is_none());
        assert_eq!(b["spec"]["storageClassName"], "fast");
    }

    #[tokio::test]
    async fn a_409_adopts_only_a_claim_with_the_same_volume_id() {
        let id = vid(0x1234).to_string();
        for (existing_id, adopted) in [(id.clone(), true), (uuid::Uuid::from_u128(0x9999).to_string(), false)] {
            let (client, _s) = route_client(move |method, path, _| match (method, path_of(path)) {
                ("POST", _) => (409, status_json(409)),
                ("GET", p) if p.ends_with("/persistentvolumeclaims/kc-vol-000000001234") => {
                    (200, pvc_json("kc-vol-000000001234", json!({"kubeclaw.io/volume-id": existing_id})).to_string())
                }
                _ => (404, status_json(404)),
            });
            let r = runner(client).volume_create(&spec(0x1234, None)).await;
            assert_eq!(r.is_ok(), adopted, "{r:?}");
        }
    }

    #[tokio::test]
    async fn volume_delete_refuses_unless_name_label_and_id_agree_and_treats_404_as_done() {
        let id = vid(0xabcdef).to_string();
        let good = "kc-vol-000000abcdef";
        let deletes = Arc::new(AtomicUsize::new(0));
        let d = deletes.clone();
        let idc = id.clone();
        let (client, seen) = route_client(move |method, path, _| match (method, path_of(path)) {
            ("DELETE", _) => {
                d.fetch_add(1, Ordering::SeqCst);
                (200, pvc_json(good, json!({})).to_string())
            }
            ("GET", p) if p.ends_with(good) => (200, pvc_json(good, json!({"kubeclaw.io/volume": "true", "kubeclaw.io/volume-id": idc})).to_string()),
            ("GET", p) if p.ends_with("kc-vol-000000000001") => (200, pvc_json("kc-vol-000000000001", json!({"kubeclaw.io/volume-id": "00000000-0000-0000-0000-000000000001"})).to_string()),
            ("GET", p) if p.ends_with("kc-vol-000000000002") => {
                (200, pvc_json("kc-vol-000000000002", json!({"kubeclaw.io/volume": "true", "kubeclaw.io/volume-id": idc})).to_string())
            }
            ("GET", p) if p.ends_with("kc-vol-000000000003") => (200, pvc_json("kc-vol-000000000003", json!({"kubeclaw.io/volume": "true"})).to_string()),
            _ => (404, status_json(404)),
        });
        let r = runner(client);
        // Wrong names never reach the API.
        for bad in ["postgres-data", "kc-vol-ABCDEF000000", "kc-vol-abc", "kc-vol-000000abcdef0", "kc-vol-"] {
            assert!(r.volume_delete(bad).await.is_err(), "{bad}");
        }
        assert!(seen.lock().unwrap().is_empty(), "refused before any request");
        // Missing volume label, mismatched id, missing id label.
        for bad in ["kc-vol-000000000001", "kc-vol-000000000002", "kc-vol-000000000003"] {
            assert!(r.volume_delete(bad).await.is_err(), "{bad}");
        }
        assert_eq!(deletes.load(Ordering::SeqCst), 0);
        // A 404 is done; a matching claim is deleted.
        r.volume_delete("kc-vol-00000000ffff").await.unwrap();
        assert_eq!(deletes.load(Ordering::SeqCst), 0);
        r.volume_delete(good).await.unwrap();
        assert_eq!(deletes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn exists_is_false_only_on_404_and_claim_info_maps_modes_and_labels() {
        let (client, _s) = route_client(|method, path, _| match (method, path_of(path)) {
            ("GET", p) if p.ends_with("/persistentvolumeclaims/shared") => {
                let mut v = pvc_json("shared", json!({"team": "data"}));
                v["spec"]["accessModes"] = json!(["ReadWriteMany", "ReadOnlyMany"]);
                (200, v.to_string())
            }
            ("GET", p) if p.ends_with("/persistentvolumeclaims/boom") => (500, status_json(500)),
            _ => (404, status_json(404)),
        });
        let r = runner(client);
        assert!(r.volume_exists("shared").await.unwrap());
        assert!(!r.volume_exists("gone").await.unwrap());
        assert!(r.volume_exists("boom").await.is_err(), "an error is not 'absent'");
        let info = r.volume_claim_info("shared").await.unwrap().unwrap();
        assert_eq!(info.access_modes, ["ReadWriteMany", "ReadOnlyMany"]);
        assert_eq!(info.labels, [("team".to_string(), "data".to_string())].into());
        assert!(r.volume_claim_info("gone").await.unwrap().is_none());
        assert!(r.volume_claim_info("boom").await.is_err());
    }

    #[tokio::test]
    async fn volumes_lists_by_label_and_maps_id_owner_and_deleting() {
        let (client, seen) = route_client(|method, path, _| match (method, path_of(path)) {
            ("GET", p) if p.ends_with("/persistentvolumeclaims") => {
                let mut owned = pvc_json("kc-vol-000000000002", json!({"kubeclaw.io/volume": "true"}));
                owned["metadata"]["ownerReferences"] = json!([{"apiVersion": "v1", "kind": "Pod", "name": "p", "uid": "u"}]);
                owned["metadata"]["deletionTimestamp"] = json!("2026-11-26T11:00:00Z");
                (200, json!({"apiVersion": "v1", "kind": "PersistentVolumeClaimList", "metadata": {}, "items": [
                    pvc_json("kc-vol-000000000001", json!({"kubeclaw.io/volume": "true", "kubeclaw.io/volume-id": "00000000-0000-0000-0000-000000000001"})),
                    owned
                ]}).to_string())
            }
            _ => (404, status_json(404)),
        });
        let v = runner(client).volumes().await.unwrap();
        assert!(seen.lock().unwrap()[0].1.contains("labelSelector=kubeclaw.io%2Fvolume%3Dtrue"), "{:?}", seen.lock().unwrap()[0].1);
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].volume_id, Some(uuid::Uuid::from_u128(1)));
        assert!(!v[0].owned && !v[0].deleting);
        assert_eq!(v[0].created.to_rfc3339(), "2026-11-26T10:00:00+00:00");
        assert_eq!(v[1].volume_id, None);
        assert!(v[1].owned && v[1].deleting);
    }

    fn pod_with_labels(name: &str, labels: Value) -> Value {
        json!({"metadata": {"name": name, "labels": labels}, "status": {"phase": "Succeeded"}})
    }

    fn pod_list(items: Vec<Value>) -> String {
        json!({"apiVersion": "v1", "kind": "PodList", "metadata": {}, "items": items}).to_string()
    }

    #[tokio::test]
    async fn pods_with_volume_counts_any_phase_pod_with_any_volume_id_label_equal_to_the_id() {
        let id = uuid::Uuid::from_u128(5);
        let (client, seen) = route_client(move |method, path, _| match (method, path_of(path)) {
            ("GET", p) if p.ends_with("/pods") => (
                200,
                pod_list(vec![
                    pod_with_labels("a", json!({"kubeclaw.io/volumes": "true", "kubeclaw.io/volume-id-0": id.to_string()})),
                    pod_with_labels("b", json!({"kubeclaw.io/volumes": "true", "kubeclaw.io/volume-id-0": "x", "kubeclaw.io/volume-id-3": id.to_string()})),
                    pod_with_labels("c", json!({"kubeclaw.io/volumes": "true", "kubeclaw.io/volume-id-0": uuid::Uuid::from_u128(6).to_string()})),
                    pod_with_labels("d", json!({"kubeclaw.io/volumes": "true", "other": id.to_string()})),
                ]),
            ),
            _ => (404, status_json(404)),
        });
        let r = runner(client);
        assert_eq!(r.pods_with_volume(id).await.unwrap(), 2);
        assert!(seen.lock().unwrap()[0].1.contains("labelSelector=kubeclaw.io%2Fvolumes%3Dtrue"));
    }

    fn access_review(allowed: bool) -> (u16, String) {
        (201, json!({"apiVersion": "authorization.k8s.io/v1", "kind": "SelfSubjectAccessReview", "metadata": {}, "spec": {}, "status": {"allowed": allowed}}).to_string())
    }

    #[tokio::test]
    async fn the_volume_probe_asks_for_create_pvcs_and_caches_only_definitive_answers() {
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        let (client, seen) = route_client(move |method, path, _| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/selfsubjectaccessreviews") => match c.fetch_add(1, Ordering::SeqCst) {
                0 => (500, status_json(500)),
                1 => access_review(false),
                _ => access_review(true),
            },
            _ => (500, String::new()),
        });
        let r = runner(client);
        assert!(!r.probe_volumes().await, "transient failure");
        assert_eq!(r.volume_probe.state.load(Ordering::SeqCst), 0, "not cached");
        assert!(!r.volume_available());
        assert!(!r.probe_volumes().await, "denied");
        assert_eq!(r.volume_probe.state.load(Ordering::SeqCst), 2);
        // A definitive denial is cached: no further probes from volume_available.
        let before = calls.load(Ordering::SeqCst);
        for _ in 0..3 {
            assert!(!r.volume_available());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(calls.load(Ordering::SeqCst), before);
        let body: Value = serde_json::from_slice(&seen.lock().unwrap()[0].2).unwrap();
        assert_eq!(body["spec"]["resourceAttributes"]["resource"], "persistentvolumeclaims");
        assert_eq!(body["spec"]["resourceAttributes"]["verb"], "create");
        assert!(body["spec"]["resourceAttributes"].get("subresource").is_none());
        assert_eq!(body["spec"]["resourceAttributes"]["namespace"], "kubeclaw");
    }

    #[tokio::test]
    async fn volume_available_reprobes_in_the_background_while_unknown_and_the_warm_probe_is_separate() {
        let (client, seen) = route_client(|method, path, _| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/selfsubjectaccessreviews") => access_review(true),
            _ => (500, String::new()),
        });
        let r = runner(client);
        assert!(!r.volume_available(), "the first call answers false and starts a probe");
        let t = std::time::Instant::now();
        while !r.volume_available() {
            assert!(t.elapsed() < Duration::from_secs(5), "the background probe never landed");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(seen.lock().unwrap().iter().filter(|(m, _, _)| m == "POST").count(), 1);
        assert_eq!(r.warm_probe.state.load(Ordering::SeqCst), 0, "warm answer untouched");
    }

    fn job_json(name: &str, deleting: bool) -> String {
        let mut v = json!({"apiVersion": "batch/v1", "kind": "Job", "metadata": {"name": name}, "spec": {"template": {"spec": {"containers": []}}}});
        if deleting {
            v["metadata"]["deletionTimestamp"] = json!("2026-11-26T11:00:00Z");
        }
        v.to_string()
    }

    #[tokio::test]
    async fn the_barrier_deletes_with_foreground_and_is_clear_once_the_job_is_404_and_no_pod_remains() {
        let id = uuid::Uuid::from_u128(5);
        let gets = Arc::new(AtomicUsize::new(0));
        let g = gets.clone();
        let (client, seen) = route_client(move |method, path, _| match (method, path_of(path)) {
            ("DELETE", p) if p.ends_with("/jobs/jb") => (200, job_json("jb", true)),
            ("GET", p) if p.ends_with("/jobs/jb") => {
                if g.fetch_add(1, Ordering::SeqCst) < 1 { (200, job_json("jb", true)) } else { (404, status_json(404)) }
            }
            ("GET", p) if p.ends_with("/pods") => (200, pod_list(vec![])),
            _ => (500, String::new()),
        });
        let r = runner(client);
        assert!(r.volume_release_barrier("jb", &[id], Duration::from_secs(10)).await.unwrap());
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].0, "DELETE");
        let body: Value = serde_json::from_slice(&seen[0].2).unwrap();
        assert_eq!(body["propagationPolicy"], "Foreground");
        assert!(gets.load(Ordering::SeqCst) >= 2, "polled until the Job was gone");
    }

    #[tokio::test]
    async fn the_barrier_is_false_while_a_labelled_pod_remains_and_true_when_it_goes() {
        let id = uuid::Uuid::from_u128(5);
        let lists = Arc::new(AtomicUsize::new(0));
        let l = lists.clone();
        let stay = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let stay_h = stay.clone();
        let (client, _s) = route_client(move |method, path, _| match (method, path_of(path)) {
            ("DELETE", _) => (404, status_json(404)),
            ("GET", p) if p.contains("/jobs/") => (404, status_json(404)),
            ("GET", p) if p.ends_with("/pods") => {
                let n = l.fetch_add(1, Ordering::SeqCst);
                // The pod is present (any phase) for the first two lists only when the test wants it to.
                if stay_h.load(Ordering::SeqCst) || n < 1 {
                    (200, pod_list(vec![pod_with_labels("p", json!({"kubeclaw.io/volumes": "true", "kubeclaw.io/volume-id-0": id.to_string()}))]))
                } else {
                    (200, pod_list(vec![]))
                }
            }
            _ => (500, String::new()),
        });
        let r = runner(client);
        let t = std::time::Instant::now();
        assert!(!r.volume_release_barrier("jb", &[id], Duration::from_millis(1300)).await.unwrap(), "pods present until the timeout");
        assert!(t.elapsed() >= Duration::from_millis(1200) && t.elapsed() < Duration::from_secs(4));
        stay.store(false, Ordering::SeqCst);
        lists.store(0, Ordering::SeqCst);
        assert!(r.volume_release_barrier("jb", &[id], Duration::from_secs(10)).await.unwrap(), "clear once the pod is gone");
    }

    #[tokio::test]
    async fn the_barrier_never_reports_clear_on_api_errors_and_retries_a_failed_delete() {
        let id = uuid::Uuid::from_u128(5);
        let deletes = Arc::new(AtomicUsize::new(0));
        let d = deletes.clone();
        let (client, _s) = route_client(move |method, path, _| match (method, path_of(path)) {
            ("DELETE", _) => {
                if d.fetch_add(1, Ordering::SeqCst) == 0 { (500, status_json(500)) } else { (200, job_json("jb", true)) }
            }
            ("GET", p) if p.contains("/jobs/") => (200, job_json("jb", false)),
            _ => (500, status_json(500)),
        });
        let r = runner(client);
        assert!(!r.volume_release_barrier("jb", &[id], Duration::from_millis(1100)).await.unwrap());
        assert!(deletes.load(Ordering::SeqCst) >= 2, "the delete was asked again while the Job showed no deletionTimestamp");
    }

    fn tool_with_mounts_inv(mounts: Vec<VolumeMount>, job_id: uuid::Uuid) -> ToolInvocation {
        let mut i = inv(mounts);
        i.job_id = Some(job_id);
        i
    }

    async fn failed_create_delete_body(mounts: Vec<VolumeMount>) -> (String, Value) {
        let job_id = uuid::Uuid::from_u128(0x77);
        let (client, seen) = route_client(|method, path, _| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/secrets") => (201, "{\"apiVersion\":\"v1\",\"kind\":\"Secret\",\"metadata\":{}}".to_string()),
            ("POST", p) if p.ends_with("/jobs") => (500, status_json(500)),
            _ => (200, "{}".to_string()),
        });
        let r = runner(client);
        let t = row();
        let i = tool_with_mounts_inv(mounts, job_id);
        let res = r.attempt(&t, &i, &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await.unwrap();
        assert!(matches!(res, JobResult::Error { .. }));
        let name = tool_job_name(&t.name, &i.turn_id, job_id);
        let start = std::time::Instant::now();
        loop {
            {
                let seen = seen.lock().unwrap();
                if let Some(d) = seen.iter().find(|(m, p, _)| m == "DELETE" && p.contains("/jobs/")) {
                    assert!(d.1.contains(&name), "{} vs {name}", d.1);
                    return (name, serde_json::from_slice(&d.2).unwrap());
                }
            }
            if start.elapsed() > Duration::from_secs(3) {
                return (name, Value::Null);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn a_job_with_a_managed_mount_is_reaped_with_a_foreground_delete_even_when_create_fails() {
        let (_, body) = failed_create_delete_body(vec![managed("/data", false, 1)]).await;
        assert_eq!(body["propagationPolicy"], "Foreground");
    }

    #[tokio::test]
    async fn a_job_without_a_managed_mount_keeps_the_background_reap_and_is_not_armed_before_create() {
        let (_, body) = failed_create_delete_body(vec![deployment("/ref")]).await;
        assert_eq!(body, Value::Null, "create failed, the guard was never given a name: no Job delete at all");
        let (_, body) = failed_create_delete_body(vec![]).await;
        assert_eq!(body, Value::Null);
    }

    #[test]
    fn the_job_name_is_deterministic_from_the_call_inputs() {
        let id = uuid::Uuid::from_u128(0xabcdef01_0000_0000_0000_000000000000);
        let t = row();
        let j = job_with_id(&t, id);
        assert_eq!(j["metadata"]["name"], tool_job_name(&t.name, "turn-00000001", id));
    }

    fn job_with_id(t: &ToolManifestRow, id: uuid::Uuid) -> Value {
        let j = build_job_spec("ns", &id.to_string(), t, &inv(vec![]), "tok", &BTreeMap::new(), "10.96.0.53", "img:init", None, false, false).unwrap();
        serde_json::to_value(j).unwrap()
    }

    #[tokio::test]
    async fn a_409_on_job_create_never_deletes_the_existing_job_but_deletes_its_own_secret() {
        let job_id = uuid::Uuid::from_u128(0x78);
        let (client, seen) = route_client(|method, path, _| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/secrets") => (201, "{\"apiVersion\":\"v1\",\"kind\":\"Secret\",\"metadata\":{}}".to_string()),
            ("POST", p) if p.ends_with("/jobs") => (409, status_json(409)),
            _ => (200, "{}".to_string()),
        });
        let r = runner(client);
        let t = row();
        let res = r.attempt(&t, &tool_with_mounts_inv(vec![managed("/data", false, 1)], job_id), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await.unwrap();
        assert!(matches!(res, JobResult::Error { .. }));
        tokio::time::sleep(Duration::from_millis(300)).await;
        let seen = seen.lock().unwrap();
        let deletes: Vec<_> = seen.iter().filter(|(m, _, _)| m == "DELETE").map(|(_, p, _)| path_of(p).to_string()).collect();
        assert!(deletes.iter().all(|p| p.contains("/secrets/")), "no Job DELETE: {deletes:?}");
        assert_eq!(deletes.len(), 1, "exactly our own Secret is deleted: {deletes:?}");
    }

    #[tokio::test]
    async fn a_managed_mount_without_a_job_id_is_refused_before_anything_is_created() {
        let (client, seen) = route_client(|_, _, _| (200, "{}".to_string()));
        let r = runner(client);
        let res = r.run(&row(), &inv(vec![managed("/data", false, 1)]), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await.unwrap();
        assert!(matches!(res, JobResult::Error { .. }));
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn adopting_a_terminating_pvc_is_refused_and_delete_carries_the_uid_precondition() {
        let id = vid(0x1234).to_string();
        let (client, seen) = route_client(move |method, path, _| match (method, path_of(path)) {
            ("POST", _) => (409, status_json(409)),
            ("GET", p) if p.ends_with("/kc-vol-000000001234") => {
                let mut v = pvc_json("kc-vol-000000001234", json!({"kubeclaw.io/volume": "true", "kubeclaw.io/volume-id": id}));
                v["metadata"]["deletionTimestamp"] = json!("2026-11-26T11:00:00Z");
                v["metadata"]["uid"] = json!("uid-1");
                (200, v.to_string())
            }
            ("DELETE", _) => (200, "{}".to_string()),
            _ => (404, status_json(404)),
        });
        let r = runner(client);
        let e = r.volume_create(&spec(0x1234, None)).await.unwrap_err();
        assert!(e.to_string().contains("terminating"), "{e}");
        r.volume_delete("kc-vol-000000001234").await.unwrap();
        let seen = seen.lock().unwrap();
        let d = seen.iter().find(|(m, _, _)| m == "DELETE").unwrap();
        let body: Value = serde_json::from_slice(&d.2).unwrap();
        assert_eq!(body["preconditions"]["uid"], "uid-1");
    }
}

/// The foreground log cap (`KUBECLAW_TOOL_OUTPUT_MAX_BYTES`): the error mapping of `log_read_to_result` / `foreground_result`, and the
/// cap through the real `attempt` path against a local fake apiserver (REST routes plus one attach websocket).
#[cfg(test)]
mod foreground_cap_tests {
    use super::*;
    use crate::jobs::{JobResult, SandboxJob, SandboxNetwork, ToolInvocation, ToolManifestRow};
    use crate::task::background_text::{TOOL_COULD_NOT_BE_RUN, TOOL_OUTPUT_TOO_LARGE};
    use futures::StreamExt;
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    fn api_err(code: u16) -> kube::Error {
        kube::Error::Api(kube::core::ErrorResponse {
            status: "Failure".into(),
            message: "m".into(),
            reason: "r".into(),
            code,
        })
    }

    fn utf8_err(raw: Vec<u8>) -> kube::Error {
        kube::Error::FromUtf8(String::from_utf8(raw).unwrap_err())
    }

    fn too_large(exit_code: i32) -> JobResult {
        JobResult::Error { exit_code, stderr_tail: TOOL_OUTPUT_TOO_LARGE.into() }
    }

    #[test]
    fn log_read_to_result_custom_limit() {
        // exactly the limit is fine, one byte more is too large, with the process's own exit code
        let ok = log_read_to_result(0, None, Ok(format!("{{\"p\":\"{}\"}}", "a".repeat(1000 - 8))), 1000).unwrap();
        assert!(matches!(ok, JobResult::Ok(_)), "{ok:?}");
        assert_eq!(log_read_to_result(0, None, Ok("x".repeat(1001)), 1000).unwrap(), too_large(0));
        assert_eq!(log_read_to_result(3, None, Ok("x".repeat(1001)), 1000).unwrap(), too_large(3));
        // a cut inside a multi-byte character reads as FromUtf8 with the raw bytes
        let mut raw = vec![b'x'; 1000];
        raw.push(0xC3);
        assert_eq!(log_read_to_result(0, None, Err(utf8_err(raw)), 1000).unwrap(), too_large(0));
        let mut short = vec![b'x'; 899];
        short.push(0xFF);
        assert_eq!(
            log_read_to_result(0, None, Err(utf8_err(short)), 1000).unwrap(),
            JobResult::Error { exit_code: 0, stderr_tail: TOOL_OUTPUT_NOT_UTF8.into() }
        );
        // a log gone with its pod is definitive; any other API error is an Err
        assert_eq!(
            log_read_to_result(0, None, Err(api_err(404)), 1000).unwrap(),
            JobResult::Error { exit_code: 1, stderr_tail: TOOL_COULD_NOT_BE_RUN.into() }
        );
        let e = log_read_to_result(0, None, Err(api_err(500)), 1000).unwrap_err();
        assert!(format!("{e:#}").contains("reading the tool Job's log"), "{e:#}");
    }

    #[test]
    fn log_read_to_result_multibyte_straddling_the_cut() {
        // 999 ASCII bytes then a 3-byte character, read with limit_bytes = limit + 1 = 1001: the cut keeps 2 of its 3 bytes
        let mut raw = vec![b'x'; 999];
        raw.extend_from_slice(&"\u{20AC}".as_bytes()[..2]);
        assert_eq!(raw.len(), 1001);
        assert_eq!(log_read_to_result(0, None, Err(utf8_err(raw)), 1000).unwrap(), too_large(0));
    }

    fn exited(code: i32) -> PodExit {
        PodExit::Exited { exit_code: code, reason: Some("Completed".into()) }
    }

    #[test]
    fn foreground_result_exited_maps_through_log_read() {
        let ok = foreground_result(exited(0), Ok(r#"{"a":1}"#.into()), 1000).unwrap();
        assert_eq!(ok, interpret_pod_exit(exited(0), r#"{"a":1}"#));
        assert_eq!(foreground_result(exited(0), Ok("x".repeat(1001)), 1000).unwrap(), too_large(0));
        assert!(foreground_result(exited(0), Err(api_err(503)), 1000).is_err());
    }

    #[test]
    fn foreground_result_oom_kill_wins_over_the_read() {
        use crate::turn::failure::{from_job_result, FailureCode};
        let oom = || PodExit::Exited { exit_code: 137, reason: Some(OOM_KILLED_REASON.into()) };
        let reads = [
            Ok("x".repeat(1001)),
            Err(api_err(404)),
            Err(api_err(500)),
            Err(utf8_err({
                let mut v = vec![b'x'; 1000];
                v.push(0xC3);
                v
            })),
        ];
        for read in reads {
            let res = foreground_result(oom(), read, 1000).unwrap();
            let JobResult::Error { exit_code, stderr_tail } = &res else { panic!("{res:?}") };
            assert_eq!(*exit_code, 137);
            assert!(stderr_tail.contains("killed: OOMKilled (exceeded its memory limit)"), "{stderr_tail}");
            assert!(!stderr_tail.contains(TOOL_OUTPUT_TOO_LARGE), "{stderr_tail}");
            assert_eq!(from_job_result(&res), Some(FailureCode::ToolResourceLimit));
        }
    }

    #[test]
    fn foreground_result_oom_keeps_its_tail_and_exit_zero_is_not_an_oom() {
        let oom = || PodExit::Exited { exit_code: 137, reason: Some(OOM_KILLED_REASON.into()) };
        let JobResult::Error { stderr_tail, .. } = foreground_result(oom(), Ok("last words".into()), 1000).unwrap() else {
            panic!("error")
        };
        assert!(stderr_tail.contains("killed: OOMKilled") && stderr_tail.ends_with("last words"), "{stderr_tail}");
        // exit 0 carrying the reason keeps the normal path: a successful result, or the read's own mapping
        let zero = || PodExit::Exited { exit_code: 0, reason: Some(OOM_KILLED_REASON.into()) };
        assert!(matches!(foreground_result(zero(), Ok(r#"{"a":1}"#.into()), 1000).unwrap(), JobResult::Ok(_)));
        assert_eq!(foreground_result(zero(), Ok("x".repeat(1001)), 1000).unwrap(), too_large(0));
    }

    #[test]
    fn foreground_result_eviction_keeps_the_message() {
        let evicted = || PodExit::Evicted { exit_code: 137, message: "Usage of EmptyDir exceeds".into() };
        let reads = [
            Err(api_err(500)),
            Ok("x".repeat(1001)),
            Err(utf8_err({
                let mut v = vec![b'x'; 1000];
                v.push(0xC3);
                v
            })),
        ];
        for read in reads {
            let JobResult::Error { exit_code, stderr_tail } = foreground_result(evicted(), read, 1000).unwrap() else {
                panic!("an eviction is always an error");
            };
            assert_eq!(exit_code, 137);
            assert!(stderr_tail.starts_with(KILLED_EVICTED_PREFIX), "{stderr_tail}");
            assert!(stderr_tail.contains("Usage of EmptyDir exceeds"), "{stderr_tail}");
            assert!(!stderr_tail.contains(TOOL_OUTPUT_TOO_LARGE), "{stderr_tail}");
        }
        // a small log keeps its tail after the message
        let JobResult::Error { stderr_tail, .. } = foreground_result(evicted(), Ok("last words".into()), 1000).unwrap() else {
            panic!("error")
        };
        assert!(stderr_tail.starts_with(KILLED_EVICTED_PREFIX) && stderr_tail.ends_with("last words"), "{stderr_tail}");
    }

    // ----- a fake apiserver over TCP: REST routes plus the attach websocket -----

    type Seen = Arc<Mutex<Vec<(String, String)>>>;
    type Handler = Arc<dyn Fn(&str, &str) -> (u16, String) + Send + Sync>;

    async fn serve_connection(
        mut tcp: tokio::net::TcpStream,
        handler: Handler,
        seen: Seen,
    ) {
        let mut peeked = vec![0u8; 16 * 1024];
        let mut tries = 0;
        let head_len = loop {
            let n = tcp.peek(&mut peeked).await.unwrap_or(0);
            tries += 1;
            if n == 0 || tries > 5000 {
                return;
            }
            if let Some(i) = peeked[..n].windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        };
        let head = String::from_utf8_lossy(&peeked[..head_len]).to_string();
        let mut first = head.lines().next().unwrap_or_default().split(' ');
        let (method, path) = (first.next().unwrap_or_default().to_string(), first.next().unwrap_or_default().to_string());
        seen.lock().unwrap().push((method.clone(), path.clone()));
        if head.to_ascii_lowercase().contains("upgrade: websocket") {
            // the handshake callback's Err type is the library's, not ours
            #[allow(clippy::result_large_err)]
            let mut ws = tokio_tungstenite::accept_hdr_async(
                tcp,
                |_: &tokio_tungstenite::tungstenite::handshake::server::Request,
                 mut resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                    resp.headers_mut().insert("sec-websocket-protocol", "v4.channel.k8s.io".parse().unwrap());
                    Ok(resp)
                },
            )
            .await
            .expect("ws upgrade");
            while let Some(Ok(_)) = ws.next().await {}
            return;
        }
        let mut head_bytes = vec![0u8; head_len];
        tcp.read_exact(&mut head_bytes).await.unwrap();
        let len = head
            .lines()
            .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
            .unwrap_or(0);
        let mut body = vec![0u8; len];
        tcp.read_exact(&mut body).await.unwrap();
        let (status, text) = if method == "POST" {
            (201, String::from_utf8_lossy(&body).to_string())
        } else {
            handler(&method, &path)
        };
        let resp = format!(
            "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
            text.len()
        );
        use tokio::io::AsyncWriteExt as _;
        let _ = tcp.write_all(resp.as_bytes()).await;
        let _ = tcp.shutdown().await;
    }

    async fn fake_apiserver(
        handler: impl Fn(&str, &str) -> (u16, String) + Send + Sync + 'static,
    ) -> (kube::Client, Seen) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen: Seen = Arc::default();
        let handler: Handler = Arc::new(handler);
        let seen_task = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else { return };
                tokio::spawn(serve_connection(tcp, handler.clone(), seen_task.clone()));
            }
        });
        let cfg = kube::Config::new(format!("http://127.0.0.1:{port}").parse().unwrap());
        (kube::Client::try_from(cfg).unwrap(), seen)
    }

    fn pod_body(phase: &str, state: Value) -> Value {
        json!({"metadata": {"name": "p1"}, "status": {"phase": phase, "containerStatuses": [
            {"name": "tool", "ready": false, "restartCount": 0, "image": "i", "imageID": "", "state": state}]}})
    }

    /// Routes for a tool pod that runs, terminates with exit 0 and has `log` as its log (or `log_status` instead).
    fn pod_routes(log_status: u16, log: String) -> impl Fn(&str, &str) -> (u16, String) + Send + Sync + 'static {
        move |method, path| {
            let p = path.split('?').next().unwrap();
            match (method, p) {
                ("GET", p) if p.ends_with("/pods") => (
                    200,
                    json!({"apiVersion": "v1", "kind": "PodList", "metadata": {}, "items": [
                        pod_body("Running", json!({"running": {"startedAt": "2026-10-07T00:00:00Z"}}))]})
                    .to_string(),
                ),
                ("GET", p) if p.ends_with("/pods/p1") => (
                    200,
                    pod_body(
                        "Succeeded",
                        json!({"terminated": {"exitCode": 0, "reason": "Completed",
                            "startedAt": "2026-10-07T00:00:00Z", "finishedAt": "2026-10-07T00:00:01Z"}}),
                    )
                    .to_string(),
                ),
                ("GET", p) if p.ends_with("/pods/p1/log") => (log_status, log.clone()),
                ("GET", p) if p.ends_with("/events") => {
                    (200, json!({"apiVersion": "v1", "kind": "EventList", "metadata": {}, "items": []}).to_string())
                }
                ("GET", p) if p.ends_with("/networkpolicies/kubeclaw-sandbox-deny") => (
                    200,
                    json!({"apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicy",
                        "metadata": {"name": "kubeclaw-sandbox-deny"}, "spec": {"podSelector": {}}})
                    .to_string(),
                ),
                ("DELETE", _) => (200, json!({"kind": "Status", "apiVersion": "v1", "status": "Success"}).to_string()),
                _ => (404, json!({"kind": "Status", "apiVersion": "v1", "metadata": {}, "status": "Failure",
                    "message": "x", "reason": "NotFound", "code": 404})
                .to_string()),
            }
        }
    }

    fn wrapper_tool() -> ToolManifestRow {
        ToolManifestRow {
            sandbox: None,
            volumes: Vec::new(),
            requires_approval: false,
            parallel_safe: false,
            user_services: false,
            uses: Default::default(),
            name: "http_get".to_string(),
            image: "example.com/tool@sha256:5555555555555555555555555555555555555555555555555555555555555555".to_string(),
            description: "fetches a URL".to_string(),
            args_json_schema: json!({}),
            credentials: vec![],
            resources: json!({}),
            timeout_seconds: 30,
            needs_workspace: false,
            identity_claims: None,
            background_deadline_seconds: None,
            background_reporting: false,
            scratch_mib: None,
            run_as: None,
            shm_mib: None,
            exec: None,
        }
    }

    fn exec_tool() -> ToolManifestRow {
        let mut t = wrapper_tool();
        t.name = "x_tool".into();
        t.exec = Some(json!({"argv": ["/bin/true"]}));
        t
    }

    fn sandbox_tool() -> ToolManifestRow {
        let mut t = exec_tool();
        t.name = "sandbox-box".into();
        t.sandbox = Some(SandboxJob {
            name: "box".into(),
            network: SandboxNetwork::None,
            egress_name: "sandbox:box".into(),
            runtime_class: None,
            work_mib: 64,
        });
        t
    }

    fn invocation(tool: &str) -> ToolInvocation {
        ToolInvocation {
            exec_spec: Some(json!({"v": 1, "argv": ["/bin/true"], "stdin": "", "cwd": "/tmp", "timeout_ms": 25000, "output_max_bytes": 262144})),
            mounts: Vec::new(),
            job_id: None,
            tool: tool.to_string(),
            arguments: json!({}),
            turn_id: "turn-00000001".to_string(),
            workspace: "/workspace/turn-00000001".to_string(),
        }
    }

    fn runner(client: kube::Client, cap: usize) -> K8sJobRunner {
        K8sJobRunner::new(
            client,
            "kubeclaw".into(),
            KeyRing::generate("k1"),
            Catalog::default(),
            "10.96.0.53".into(),
            "kubeclaw-coordinator:test".into(),
        )
        .with_tool_output_max_bytes(cap)
    }

    async fn run(tool: &ToolManifestRow, status: u16, log: String, cap: usize) -> (JobResult, Seen) {
        let (client, seen) = fake_apiserver(pod_routes(status, log)).await;
        let res = tokio::time::timeout(
            Duration::from_secs(30),
            runner(client, cap).attempt(tool, &invocation(&tool.name), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None),
        )
        .await
        .expect("the attempt hung")
        .expect("a log read problem fails only the tool call, never the turn");
        (res, seen)
    }

    fn log_request(seen: &Seen) -> String {
        let s = seen.lock().unwrap();
        let (_, path) = s.iter().find(|(m, p)| m == "GET" && p.split('?').next().unwrap().ends_with("/log")).expect("a log read");
        path.clone()
    }

    #[tokio::test]
    async fn foreground_cap_wrapper_job() {
        let (res, seen) = run(&wrapper_tool(), 200, "x".repeat(1025), 1024).await;
        assert_eq!(res, too_large(0));
        assert_eq!(crate::turn::failure::from_job_result(&res), Some(crate::turn::failure::FailureCode::ToolUnavailable));
        let q = log_request(&seen);
        assert!(q.contains(&format!("container={}", super::super::TOOL_CONTAINER_NAME)), "{q}");
        assert!(q.contains("limitBytes=1025"), "{q}");
        // positive control: exactly the cap is the tool's own result
        let (res, _) = run(&wrapper_tool(), 200, format!(r#"{{"p":"{}"}}"#, "a".repeat(1024 - 8)), 1024).await;
        assert!(matches!(res, JobResult::Ok(_)), "{res:?}");
        // a transient read failure fails only this call, with the opaque text of the wait-for-exit failure
        let (res, _) = run(&wrapper_tool(), 503, "{}".into(), 1024).await;
        assert_eq!(res, JobResult::Error { exit_code: 1, stderr_tail: "the tool could not be run".into() });
        // a log gone with its pod
        let (res, _) = run(&wrapper_tool(), 404, "{}".into(), 1024).await;
        assert_eq!(res, JobResult::Error { exit_code: 1, stderr_tail: TOOL_COULD_NOT_BE_RUN.into() });
    }

    #[tokio::test]
    async fn foreground_cap_exec_and_sandbox_share_run_and_collect() {
        for t in [exec_tool(), sandbox_tool()] {
            let (res, seen) = run(&t, 200, "x".repeat(1025), 1024).await;
            assert_eq!(res, too_large(0), "{}", t.name);
            assert!(log_request(&seen).contains("limitBytes=1025"), "{}", t.name);
        }
    }
}
