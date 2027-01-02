//! Pod exit handling: waiting for and interpreting a tool pod's exit, eviction/install failures, and `tool_job_failed`.

use super::*;

/// Whether this Pod's tool container has genuinely started running (or ran
/// and finished), as opposed to never having started at all.
///
/// Split out of `wait_for_pod` purely so it can be unit-tested against the
/// exact Pod JSON a live cluster produces -- the distinguishing case is a
/// sub-second transient that is impractical to reproduce in a test any
/// other way. See `wait_for_pod` for why the distinction matters.
pub(super) fn container_has_really_run(pod: &k8s_openapi::api::core::v1::Pod) -> bool {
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
pub(super) fn terminated_exit(pod: &k8s_openapi::api::core::v1::Pod) -> Option<(i32, Option<String>)> {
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
pub(super) fn with_eviction_event(exit: PodExit, event: Option<String>) -> PodExit {
    match (exit, event) {
        (PodExit::Exited { exit_code, .. }, Some(message)) => PodExit::Evicted { exit_code, message },
        (exit, _) => exit,
    }
}

/// A `Finished` observation whose pod the kubelet's Event says was evicted is a lost pod.
pub(super) fn finished_but_evicted(obs: BgObservation, event: Option<&str>) -> BgObservation {
    match (obs, event) {
        (BgObservation::Finished { .. }, Some(_)) => BgObservation::PodLost,
        (obs, _) => obs,
    }
}

/// How long the foreground wait keeps re-reading a pod whose container has terminated but whose phase is not final yet:
/// the kubelet can write the container's terminated state before the pod's `Evicted` reason.
pub(super) const EVICTION_SETTLE: Duration = Duration::from_secs(3);
/// The exit code reported for an eviction that left no terminated container state (SIGKILL).
const EVICTED_DEFAULT_EXIT: i32 = 137;

#[derive(Debug, PartialEq)]
pub(super) enum PodExit {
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
pub(super) async fn wait_for_pod_exit<F, Fut>(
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
pub(super) fn interpret_pod_exit(exit: PodExit, output: &str) -> JobResult {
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
pub(super) fn install_failure(pod: &k8s_openapi::api::core::v1::Pod) -> Option<String> {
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
pub(super) fn install_failed(job_name: &str, tool: &ToolManifestRow, inv: &ToolInvocation, reason: &str) -> JobResult {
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

/// True once `name` has reached `Running` -- the point at which
/// `attach_and_feed_stdin` can succeed (a blocking stdin read in the
/// container's own process simply blocks until a client attaches,
/// per the coherence review's verified kube-rs/kubelet semantics).
pub(super) fn init_container_running(pod: &k8s_openapi::api::core::v1::Pod, name: &str) -> bool {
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
pub(super) fn init_container_terminated(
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
pub(super) enum InitWait {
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
pub(super) enum PodWait {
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
pub(super) fn classify_pod_wait(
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

pub(super) enum MainState {
    NotStarted,
    Running,
    Terminated {
        exit_code: i32,
        reason: Option<String>,
    },
}

/// The main `tool` container's state. A terminated state with no `started_at` is the SYNTHETIC "killed before it ever
/// ran" record (`ContainerStatusUnknown`), not a result (same discriminator as `container_has_really_run`).
pub(super) fn main_state(pod: &Pod) -> MainState {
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
        // Row 15: an unreachable node is not a lost pod by itself; the deadline bounds it.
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
        // `limit_bytes` can cut inside a multi-byte character: the read then fails with the RAW bytes. If those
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
pub(super) fn foreground_result(exit: PodExit, read: Result<String, kube::Error>, cap: usize) -> anyhow::Result<JobResult> {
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
pub(super) fn interpret_completion(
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
pub(super) fn workspace_failed(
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
pub(super) fn sandbox_refused(job_name: &str, tool: &ToolManifestRow, inv: &ToolInvocation, cause: anyhow::Error, text: &'static str) -> JobResult {
    tracing::error!(job = %job_name, tool = %tool.name, turn_id = %inv.turn_id, error = ?cause, "the runner refused a sandbox Job");
    JobResult::Error { exit_code: 1, stderr_tail: text.to_string() }
}

/// True when `e` is (or wraps) an API 409.
pub(super) fn is_conflict(e: &anyhow::Error) -> bool {
    e.chain().any(|c| matches!(c.downcast_ref::<kube::Error>(), Some(kube::Error::Api(a)) if a.code == 409))
}

/// V7: Foreground propagation: the Job object stays until its pods are gone.
pub(super) fn foreground_delete_params() -> DeleteParams {
    DeleteParams { propagation_policy: Some(PropagationPolicy::Foreground), ..DeleteParams::default() }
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
            network: None,
        }
    }

    fn invocation() -> ToolInvocation {
        ToolInvocation {
            exec_spec: None,
            mounts: Vec::new(),
            job_id: Some(uuid::Uuid::from_u128(0x43)),
            tool: "workspace_tool".to_string(),
            arguments: serde_json::json!({}),
            turn_id: "turn-00000001".to_string(),
            workspace: "/workspace/turn-00000001".to_string(),
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
            egress_admitted: None,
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
            network: None,
        }
    }

    fn invocation() -> ToolInvocation {
        ToolInvocation {
            exec_spec: None,
            mounts: Vec::new(),
            job_id: Some(uuid::Uuid::from_u128(0x43)),
            tool: "http_get".to_string(),
            arguments: serde_json::json!({}),
            turn_id: "turn-00000001".to_string(),
            workspace: "/workspace/turn-00000001".to_string(),
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
            egress_admitted: None,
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
