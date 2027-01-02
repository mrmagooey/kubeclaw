//! A `JobRunner` fake for integration tests (`tests/turn_loop.rs`, a later
//! task) that must not depend on a live cluster. Results are canned by
//! tool name, chosen up front by the test author, so a test can force any
//! of `JobResult`'s three shapes — including `Timeout`, which is otherwise
//! only reachable by actually waiting out a real deadline.

use super::{
    ClaimInfo, ManagedPvc, VolumeMount, VolumeSpec, WarmExecError, WarmPhase, WarmPod, WarmPodSpec,
    BackgroundStart, BgObservation, DeleteOutcome, JobResult, JobRunner, ServiceGrant,
    StartOutcome, ToolInvocation, ToolManifestRow, WorkspaceAttachment,
};
use crate::fake_sync::{Gate, Rendezvous};
use crate::jobs::k8s::{assemble_out_read, OutStatus};
use async_trait::async_trait;
use kubeclaw_store::task::TaskId;
use kubeclaw_store::PrincipalId;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone)]
pub enum FakeStart {
    /// `start_background` returns `StartOutcome::Fed` (the default when nothing is scripted).
    Fed,
    /// `start_background` returns `StartOutcome::Failed(result)`: a definitive failed start.
    Failed(JobResult),
    /// `start_background` returns an `Err` (an unexpected infrastructure error).
    Error(String),
    /// Never resolves.
    Hang,
}

#[derive(Debug, Clone)]
pub enum FakeDelete {
    /// `DeleteOutcome::Deleted` (the default when nothing is scripted).
    Deleted,
    /// `DeleteOutcome::NotFound`: the Job was never created or is already gone.
    NotFound,
    /// `delete_background` returns an `Err`; the reaper retries next tick.
    Error(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct StartRecord {
    /// The task (= Job) id the request was made for.
    pub task: TaskId,
    /// The tool's manifest name.
    pub tool: String,
    /// The invocation the tool is fed on stdin.
    pub inv: ToolInvocation,
    /// The original principal (the user the Job runs for).
    pub principal: PrincipalId,
    /// How many workspace attachments were passed (their bytes are not kept).
    pub attachments: usize,
    /// The gateway delegation token, if one was minted.
    pub delegation: Option<String>,
    /// The identity token, if one was minted.
    pub identity: Option<String>,
    /// Whether the task's `egress_workload` row existed when `start_background` was entered (`None` unless probing).
    pub egress_registered: Option<bool>,
    /// The effective deadline (declared value clamped to the operator ceiling).
    pub deadline_seconds: u64,
    /// The service grant the request carried.
    pub services: ServiceGrant,
}

/// A queue whose last element repeats for ever.
struct Script<T: Clone>(VecDeque<T>);
impl<T: Clone> Script<T> {
    fn next(&mut self) -> Option<T> {
        if self.0.len() > 1 {
            self.0.pop_front()
        } else {
            self.0.front().cloned()
        }
    }
}

#[derive(Default)]
struct Bg {
    start: HashMap<TaskId, FakeStart>,
    observe: HashMap<TaskId, Script<Result<BgObservation, String>>>,
    collect: HashMap<TaskId, Script<Result<JobResult, String>>>,
    delete: HashMap<TaskId, Script<FakeDelete>>,
    /// Tasks whose observe / collect / delete never returns (a degraded Kubernetes API).
    hang_observe: std::collections::HashSet<TaskId>,
    panic_observe: std::collections::HashSet<TaskId>,
    hang_collect: std::collections::HashSet<TaskId>,
    hang_delete: std::collections::HashSet<TaskId>,
    started: Vec<StartRecord>,
    observed: HashMap<TaskId, usize>,
    collected: Vec<TaskId>,
    deleted: Vec<TaskId>,
}

/// One in-memory warm pod of the fake.
#[derive(Debug, Clone)]
pub struct FakeWarmPod {
    pub spec: WarmPodSpec,
    pub phase: WarmPhase,
    pub created: chrono::DateTime<chrono::Utc>,
    pub deleting: bool,
    /// `warm_pods` reports `warm_id: None` for this pod (a pod whose label is missing).
    pub hide_warm_id: bool,
}

/// The fake's per-task NetworkPolicies: name to (hash, labels), the ordered call log and the failure toggles.
#[derive(Default)]
struct Policies {
    objects: std::collections::BTreeMap<String, (String, std::collections::BTreeMap<String, String>)>,
    /// (op, name) in call order: `create`, `exists`, `replace`, `delete`, `list`.
    ops: Vec<(String, String)>,
    fail_ensure: bool,
    forbidden: bool,
}

/// The fake's warm state: pods by name, counters, scripts and failure toggles.
#[derive(Default)]
struct Warm {
    pods: HashMap<String, FakeWarmPod>,
    starts: usize,
    deletes: usize,
    /// (pod, the spec bytes written to stdin, in order).
    execs: Vec<(String, Vec<u8>)>,
    exec_script: VecDeque<Result<Vec<u8>, WarmExecError>>,
    fail_start: bool,
    /// `warm_start` fails with a 403-shaped API error (the `warm-sandboxes` component is not installed).
    forbid_start: bool,
    policy_failed_start: bool,
    fail_wait: bool,
    unavailable: bool,
    /// `warm_delete` marks the pod `deleting` and leaves it present ("stopping but not yet gone").
    delete_leaves_pod: bool,
    /// With `delete_leaves_pod`: a deleted pod vanishes after this many `warm_pod_exists` answers of `true` (`None`: it stays).
    vanish_after_checks: Option<u32>,
    /// Pods `warm_delete` left terminating, with their remaining `true` answers.
    vanishing: HashMap<String, u32>,
    /// `warm_exec` stays in flight (after recording the call) until this gate opens.
    exec_gate: Option<Arc<Gate>>,
    /// The `/work/out` tree of each pod, the files the next `warm_exec` calls drop, and the toggles of the out operations.
    out: OutState,
}

/// One file of a fake pod's `/work/out`. A rewrite gets a new inode and modification time, as on a real filesystem.
#[derive(Clone)]
struct OutFile {
    bytes: Vec<u8>,
    ino: u64,
    mtime_ns: i64,
}

/// A reader that never has a byte and never ends.
struct PendingForever;

impl tokio::io::AsyncRead for PendingForever {
    fn poll_read(self: std::pin::Pin<&mut Self>, _: &mut std::task::Context<'_>, _: &mut tokio::io::ReadBuf<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Pending
    }
}

/// A way the fake's next `read` departs from the file as listed.
#[derive(Clone, Copy)]
enum ReadMode {
    /// Only this many bytes, then a failed exec status.
    Short(usize),
    /// Only this many bytes, then a successful status (a pod that lies).
    ShortExitOk(usize),
    /// The file's bytes plus this many more, then a successful status.
    Long(usize),
    /// This many bytes, then nothing, ever (the stream stays open).
    Stall(usize),
    /// The identity the spec carries does not match: no byte and a failed status.
    Mismatch,
    /// The whole file, then a failed status (the executor found it changed after it was read).
    FailAfter,
}

#[derive(Default)]
struct OutState {
    trees: HashMap<String, std::collections::BTreeMap<String, OutFile>>,
    /// Files the next `warm_exec` calls leave behind, one entry per call.
    exec_files: VecDeque<Vec<(String, Vec<u8>)>>,
    /// Operations that fail once.
    fail: Vec<&'static str>,
    /// How the next `read` goes wrong (`None`: it does not).
    read_mode: Option<ReadMode>,
    /// Entries `list` reports as refused, per pod, in the order given.
    refused: HashMap<String, Vec<(String, &'static str)>>,
    /// `list` reports `more: true`.
    more: bool,
    /// The next answer of an operation is this in-band error code.
    errors: Vec<(&'static str, &'static str)>,
    read_gate: Option<Arc<Gate>>,
    /// (pod, operation) in call order: `exec`, `clear`, `list`, `read`, `remove`.
    calls: Vec<(String, &'static str)>,
    next_ino: u64,
}

impl OutState {
    fn put(&mut self, pod: &str, path: &str, bytes: Vec<u8>) {
        self.next_ino += 1;
        let f = OutFile { bytes, ino: 1000 + self.next_ino, mtime_ns: 1_700_000_000_000_000_000 + self.next_ino as i64 };
        self.trees.entry(pod.to_string()).or_default().insert(path.to_string(), f);
    }
}

/// One in-memory PVC of the fake.
#[derive(Debug, Clone)]
pub struct FakePvc {
    pub labels: std::collections::BTreeMap<String, String>,
    pub access_modes: Vec<String>,
    pub created: chrono::DateTime<chrono::Utc>,
    /// Has ownerReferences.
    pub owned: bool,
    pub deleting: bool,
    /// The storage request as Kubernetes spells it (`512Mi`).
    pub size: Option<String>,
}

/// What the fake recorded of one call that carried mounts (V12).
#[derive(Debug, Clone, PartialEq)]
pub struct RecordedMounts {
    pub tool: String,
    /// `k8s::tool_job_name(tool, turn_id, job_id)` when the call set `job_id`.
    pub job_name: Option<String>,
    pub mounts: Vec<VolumeMount>,
    /// The pod labels the real builder would put on the Job's pod template for these mounts.
    pub pod_labels: std::collections::BTreeMap<String, String>,
}

/// The fake's managed-volume state: PVCs, scripted claim infos, pod counts, toggles and recorders.
#[derive(Default)]
struct Vols {
    pvcs: std::collections::BTreeMap<String, FakePvc>,
    claims: HashMap<String, Option<ClaimInfo>>,
    /// Per volume id: the pods the fake reports, and (when set) how many more `pods_with_volume` answers keep reporting them.
    pods: HashMap<uuid::Uuid, (usize, Option<u32>)>,
    unavailable: bool,
    fail_delete: bool,
    fail_create: bool,
    fail_list: bool,
    creates: usize,
    deletes: Vec<String>,
    jobs: Vec<RecordedMounts>,
    /// Runs in flight with managed mounts (key, ids): their pods count in `pods_with_volume` until `run` returns.
    inflight: Vec<(u64, Vec<uuid::Uuid>)>,
    next_inflight: u64,
    barriers: Vec<(String, Vec<uuid::Uuid>)>,
    pod_counts: usize,
}

/// Removes a run's in-flight mounts when `run` returns or is dropped.
struct InFlightMounts<'a> {
    vols: &'a Mutex<Vols>,
    key: u64,
}

impl Drop for InFlightMounts<'_> {
    fn drop(&mut self) {
        self.vols.lock().unwrap().inflight.retain(|(k, _)| *k != self.key);
    }
}

/// Records a `run` future that was dropped before it answered: the real runner deletes the Job when its future is dropped.
struct DropRecord<'a> {
    dropped: &'a Mutex<Vec<String>>,
    tool: &'a str,
    answered: bool,
}

impl Drop for DropRecord<'_> {
    fn drop(&mut self) {
        if !self.answered {
            self.dropped.lock().unwrap().push(self.tool.to_string());
        }
    }
}

/// A valid executor result line: the argv of the v1 spec echoed as text, exit 0 (the shape `crates/exec` prints).
pub fn echo_exec_result(spec: &[u8]) -> Vec<u8> {
    let argv = serde_json::from_slice::<serde_json::Value>(spec)
        .ok()
        .and_then(|v| v.get("argv").and_then(|a| a.as_array()).cloned())
        .map(|a| a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(" "))
        .unwrap_or_default();
    let mut line = serde_json::json!({
        "content": [{"type": "text", "text": argv}],
        "isError": false,
        "_meta": {"kubeclaw/exec": {"exit_code": 0, "timed_out": false}}
    })
    .to_string()
    .into_bytes();
    line.push(b'\n');
    line
}

/// A scriptable in-memory `JobRunner`: `run` answers from `canned` results; the four background methods answer from
/// per-task scripts (the LAST scripted value repeats) and record every call, so integration tests assert against what the
/// turn loop handed the runner with no cluster. Unscripted: start `Fed`, observe `Running{fed:true}`, delete `Deleted`,
/// collect an error. `hang_*` makes one call never return (a degraded API).
pub struct FakeJobRunner {
    /// Background-job scripts and recorders (G5c).
    bg: Mutex<Bg>,
    canned: HashMap<String, JobResult>,
    /// (tool name, attachments) recorded on EVERY call, whether or not
    /// a canned result exists for it -- integration tests (Task 3)
    /// assert against this to prove the turn loop passed the right
    /// bytes through, with no live cluster.
    received: Mutex<Vec<(String, Vec<WorkspaceAttachment>)>>,
    /// Signalled (to all waiters) every time `received` grows, so a test waits for "the tool was called" as an event, not a sleep.
    received_changed: tokio::sync::Notify,
    /// (tool name, the document the tool container is fed on stdin) recorded on every call: the executor spec for a command-template
    /// tool, the serialized invocation otherwise (what `K8sJobRunner` writes).
    fed: Mutex<Vec<(String, serde_json::Value)>>,
    /// (tool name, delegation) recorded on every call.
    delegations: Mutex<Vec<(String, Option<String>)>>,
    /// (tool name, the call's target scope claim) recorded on every call.
    scopes: Mutex<Vec<(String, kubeclaw_broker::ScopeClaim)>>,
    /// (tool name, identity) recorded on every call.
    identities: Mutex<Vec<(String, Option<String>)>>,
    /// (tool name, grant) of every `run_with_services` call.
    grants: Mutex<Vec<(String, ServiceGrant)>>,
    /// The operator egress profiles this fake resolves tool calls against (default: none).
    egress: crate::egress::EgressProfilesHandle,
    /// What `sandbox_network_ready` answers (default true; S18).
    sandbox_network_ready: std::sync::atomic::AtomicBool,
    /// `sandbox_network_state` answers `Unknown` (a failed check).
    network_unknown: std::sync::atomic::AtomicBool,
    /// Per tool name: `run` enters each rendezvous in registration order (a `target` of 1 is a pure tracker); the last waits for its target.
    rendezvous: HashMap<String, Vec<Arc<Rendezvous>>>,
    /// Per tool name: `run` answers only after the gate opened.
    waits: HashMap<String, Arc<Gate>>,
    /// Per tool name: the gate opens right after `run` answered.
    opens: HashMap<String, Arc<Gate>>,
    /// Per tool name: `run` records the call, then fails with this error text (a runner whose mint or create failed).
    run_errors: HashMap<String, Arc<dyn Fn() -> anyhow::Error + Send + Sync>>,
    /// Per tool name: `run` stays in flight this long (after its rendezvous and gate) before it answers.
    holds: HashMap<String, std::time::Duration>,
    /// Warm sandbox pods.
    warm: Mutex<Warm>,
    /// Per-task NetworkPolicies.
    policies: Mutex<Policies>,
    /// The namespace's tool Jobs as `tool_jobs` answers them: `None` = an error, else (complete, jobs).
    tool_jobs: Mutex<Option<crate::jobs::ToolJobList>>,
    /// How many times `tool_jobs` was called.
    tool_jobs_calls: std::sync::atomic::AtomicUsize,
    /// Managed volumes (V12).
    vols: Mutex<Vols>,
    /// Test hook: awaited by every `sandbox_network_ready` call with its 1-based call number (to change the world between the turn's
    /// listing, an admission and a dispatch).
    ready_hook: Mutex<Option<ReadyHook>>,
    ready_calls: std::sync::atomic::AtomicUsize,
    /// Test hook: awaited at the start of every `task_policies` call, before the list is read (to change the world between the
    /// policy sweep's list and its store read).
    policy_list_hook: Mutex<Option<PolicyListHook>>,
    /// (tool name, the Job id the call carried, whether its `egress_workload` row existed when `run` was entered). The second is checked only
    /// when `probe_egress_workloads` gave this fake a pool.
    job_ids: Mutex<Vec<RecordedJobId>>,
    /// (tool name, the Job name the real runner would create: `k8s::tool_job_name(tool, turn_id, job_id)`, `None` without a job id) of
    /// every `run`.
    job_names: Mutex<Vec<(String, Option<String>)>>,
    /// (tool name, `timeout_seconds` of the manifest row the call ran with) of every `run`.
    timeouts: Mutex<Vec<(String, i32)>>,
    /// The tool name of every `run` future dropped before it answered (a cancelled call: the real runner deletes the Job then).
    dropped: Mutex<Vec<String>>,
    workload_probe: Mutex<Option<sqlx::PgPool>>,
}

/// (tool name, Job id, whether its egress workload row existed when `run` was entered) of one call.
type RecordedJobId = (String, Option<uuid::Uuid>, Option<bool>);

/// The type of the `sandbox_network_ready` test hook.
pub type ReadyHook = Arc<dyn Fn(usize) -> futures::future::BoxFuture<'static, ()> + Send + Sync>;

/// The type of the `task_policies` test hook.
pub type PolicyListHook = Arc<dyn Fn() -> futures::future::BoxFuture<'static, ()> + Send + Sync>;

/// A 403-shaped API error, as the API server answers a verb the coordinator's Role does not grant.
fn forbidden_error(message: &str) -> anyhow::Error {
    anyhow::Error::new(kube::Error::Api(kube::core::ErrorResponse {
        status: "Failure".into(),
        message: message.into(),
        reason: "Forbidden".into(),
        code: 403,
    }))
}

impl FakeJobRunner {
    /// From now on every `run` checks whether the call's `egress_workload` row exists (see `job_ids_for`).
    pub fn probe_egress_workloads(&self, pool: sqlx::PgPool) {
        *self.workload_probe.lock().unwrap() = Some(pool);
    }
    /// (job id, whether its egress workload row existed at dispatch; `None` unless probing) of every call to `tool_name`, in call order.
    pub fn job_ids_for(&self, tool_name: &str) -> Vec<(Option<uuid::Uuid>, Option<bool>)> {
        self.job_ids.lock().unwrap().iter().filter(|(n, ..)| n == tool_name).map(|(_, j, r)| (*j, *r)).collect()
    }
    /// The Job name the real runner would have created for every call to `tool_name`, in call order (`None` for a call with no job id).
    pub fn job_names_for(&self, tool_name: &str) -> Vec<Option<String>> {
        self.job_names.lock().unwrap().iter().filter(|(n, _)| n == tool_name).map(|(_, j)| j.clone()).collect()
    }
    /// The `timeout_seconds` of the manifest row of every call to `tool_name`, in call order (the Job's deadline derives from it).
    pub fn timeouts_for(&self, tool_name: &str) -> Vec<i32> {
        self.timeouts.lock().unwrap().iter().filter(|(n, _)| n == tool_name).map(|(_, t)| *t).collect()
    }
    /// How many calls to `tool_name` were dropped before they answered (a cancelled call).
    pub fn dropped_for(&self, tool_name: &str) -> usize {
        self.dropped.lock().unwrap().iter().filter(|n| *n == tool_name).count()
    }
    /// Installs (or removes) the `sandbox_network_ready` hook; the call counter restarts at zero.
    pub fn set_sandbox_ready_hook(&self, hook: Option<ReadyHook>) {
        self.ready_calls.store(0, std::sync::atomic::Ordering::SeqCst);
        *self.ready_hook.lock().unwrap() = hook;
    }
    /// Installs (or removes) the hook awaited at the start of every `task_policies` call.
    pub fn set_policy_list_hook(&self, hook: Option<PolicyListHook>) {
        *self.policy_list_hook.lock().unwrap() = hook;
    }
    /// Scripts the next `warm_exec` result (consumed in order; once the queue is empty the default echoes the spec's argv).
    pub fn script_warm_exec(&self, r: Result<Vec<u8>, WarmExecError>) {
        self.warm.lock().unwrap().exec_script.push_back(r);
    }
    /// Test hook: what `tool_jobs` lists from now on (`None` makes it fail).
    pub fn set_tool_jobs(&self, list: Option<crate::jobs::ToolJobList>) {
        *self.tool_jobs.lock().unwrap() = list;
    }
    /// How many times the Job list was read.
    pub fn tool_jobs_calls(&self) -> usize {
        self.tool_jobs_calls.load(std::sync::atomic::Ordering::SeqCst)
    }
    /// Every per-task policy call so far as (op, name), in order.
    pub fn policy_ops(&self) -> Vec<(String, String)> {
        self.policies.lock().unwrap().ops.clone()
    }
    /// The hash annotation of the policy `name`, if it exists.
    pub fn policy_hash(&self, name: &str) -> Option<String> {
        self.policies.lock().unwrap().objects.get(name).map(|(h, _)| h.clone())
    }
    /// The labels of the policy `name`, if it exists.
    pub fn policy_labels(&self, name: &str) -> Option<std::collections::BTreeMap<String, String>> {
        self.policies.lock().unwrap().objects.get(name).map(|(_, l)| l.clone())
    }
    /// `task_policy_ensure` fails from now on (nothing is created).
    pub fn set_policy_ensure_fails(&self, fail: bool) {
        self.policies.lock().unwrap().fail_ensure = fail;
    }
    /// `task_policy_ensure`, `task_policies` and `task_policy_delete` fail with a 403 API error (`k8s::policy_forbidden` is true for it).
    pub fn set_policy_forbidden(&self, forbidden: bool) {
        self.policies.lock().unwrap().forbidden = forbidden;
    }
    /// Test hook: puts a policy in the namespace as if another actor created it.
    pub fn seed_policy(&self, name: &str, hash: &str, labels: &[(&str, &str)]) {
        let l = labels.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        self.policies.lock().unwrap().objects.insert(name.to_string(), (hash.to_string(), l));
    }
    /// `warm_start` fails from now on (until reset).
    pub fn set_warm_start_fails(&self, fail: bool) {
        self.warm.lock().unwrap().fail_start = fail;
    }
    /// `warm_start` fails with a 403 API error from now on (`k8s::warm_forbidden` is true for it).
    pub fn set_warm_start_forbidden(&self, forbidden: bool) {
        self.warm.lock().unwrap().forbid_start = forbidden;
    }
    /// `warm_start` fails as a scoped refusal of the task's network policy from now on (until reset): no pod is created.
    pub fn set_warm_start_policy_failed(&self, fail: bool) {
        self.warm.lock().unwrap().policy_failed_start = fail;
    }
    /// `warm_wait_running` fails from now on (until reset).
    pub fn set_warm_wait_fails(&self, fail: bool) {
        self.warm.lock().unwrap().fail_wait = fail;
    }
    /// From now on `warm_delete` leaves the pod present with `deleting = true` instead of removing it.
    pub fn set_warm_delete_leaves_pod(&self, leave: bool) {
        self.warm.lock().unwrap().delete_leaves_pod = leave;
    }
    /// With `set_warm_delete_leaves_pod(true)`: a deleted pod disappears after `checks` existence checks (it models a pod that finishes
    /// terminating a moment after the delete); `None` keeps it until it is deleted again with this off.
    pub fn set_warm_delete_vanishes_after(&self, checks: Option<u32>) {
        self.warm.lock().unwrap().vanish_after_checks = checks;
    }
    /// What `sandbox_network_state` answers `Unknown` (a failed check) instead of mapping from `sandbox_network_ready`.
    pub fn set_sandbox_network_unknown(&self, unknown: bool) {
        self.network_unknown.store(unknown, std::sync::atomic::Ordering::SeqCst);
    }
    /// `warm_pods` reports `warm_id: None` for `pod` (or the id again with `false`).
    pub fn set_warm_id_hidden(&self, pod: &str, hidden: bool) {
        if let Some(p) = self.warm.lock().unwrap().pods.get_mut(pod) {
            p.hide_warm_id = hidden;
        }
    }
    /// From now on every `warm_exec` waits (after being recorded) until `gate` opens; `None` removes the gate.
    pub fn set_warm_exec_gate(&self, gate: Option<Arc<Gate>>) {
        self.warm.lock().unwrap().exec_gate = gate;
    }
    /// What `warm_available` answers (default true).
    pub fn set_warm_available(&self, available: bool) {
        self.warm.lock().unwrap().unavailable = !available;
    }
    /// Test hook: sets a pod's phase (e.g. `Failed`, to exercise the sweep).
    pub fn set_warm_phase(&self, pod: &str, phase: WarmPhase) {
        if let Some(p) = self.warm.lock().unwrap().pods.get_mut(pod) {
            p.phase = phase;
        }
    }
    /// Test hook: backdates a pod's creation time.
    pub fn set_warm_created(&self, pod: &str, created: chrono::DateTime<chrono::Utc>) {
        if let Some(p) = self.warm.lock().unwrap().pods.get_mut(pod) {
            p.created = created;
        }
    }
    /// Warm pods (any phase, `deleting` ones included) whose mounts hold the managed volume `id`.
    fn warm_pods_mounting(&self, id: uuid::Uuid) -> usize {
        let w = self.warm.lock().unwrap();
        w.pods.values().filter(|p| p.spec.mounts.iter().any(|m| m.volume_id == Some(id))).count()
    }
    /// Test hook: adds a pod as if it had been created out of band (no start counted).
    pub fn insert_warm_pod(&self, spec: WarmPodSpec, phase: WarmPhase, created: chrono::DateTime<chrono::Utc>) {
        self.warm.lock().unwrap().pods.insert(spec.pod_name.clone(), FakeWarmPod { spec, phase, created, deleting: false, hide_warm_id: false });
    }
    /// Names of the pods that exist now, sorted.
    pub fn warm_pod_names(&self) -> Vec<String> {
        let mut v: Vec<String> = self.warm.lock().unwrap().pods.keys().cloned().collect();
        v.sort();
        v
    }
    /// The spec a pod was started from.
    pub fn warm_pod_spec(&self, pod: &str) -> Option<WarmPodSpec> {
        self.warm.lock().unwrap().pods.get(pod).map(|p| p.spec.clone())
    }
    /// Successful `warm_start` calls.
    pub fn warm_starts(&self) -> usize {
        self.warm.lock().unwrap().starts
    }
    /// `warm_delete` calls (including ones for pods that did not exist).
    pub fn warm_deletes(&self) -> usize {
        self.warm.lock().unwrap().deletes
    }
    /// `warm_exec` calls.
    pub fn warm_execs(&self) -> usize {
        self.warm.lock().unwrap().execs.len()
    }
    /// The files the next `warm_exec` leaves in the pod's `/work/out` (one script per call, consumed in order).
    pub fn script_exec_out(&self, files: Vec<(String, Vec<u8>)>) {
        self.warm.lock().unwrap().out.exec_files.push_back(files);
    }
    /// Put one file into the pod's `/work/out` now; replacing a name gives it a new inode.
    pub fn put_out_file(&self, pod: &str, path: &str, bytes: Vec<u8>) {
        self.warm.lock().unwrap().out.put(pod, path, bytes);
    }
    /// The pod's `/work/out` as path to bytes.
    pub fn out_files(&self, pod: &str) -> std::collections::BTreeMap<String, Vec<u8>> {
        let w = self.warm.lock().unwrap();
        w.out.trees.get(pod).map(|t| t.iter().map(|(k, v)| (k.clone(), v.bytes.clone())).collect()).unwrap_or_default()
    }
    /// The next out operation named `op` (`clear`, `list`, `read` or `remove`) fails with a connection error, once.
    pub fn fail_next_out(&self, op: &'static str) {
        self.warm.lock().unwrap().out.fail.push(op);
    }
    /// The next `read` streams only `bytes` bytes and then reports a failed exec status.
    pub fn short_next_read(&self, bytes: usize) {
        self.warm.lock().unwrap().out.read_mode = Some(ReadMode::Short(bytes));
    }
    /// The next `read` streams only `bytes` bytes and then reports success.
    pub fn short_next_read_exit_ok(&self, bytes: usize) {
        self.warm.lock().unwrap().out.read_mode = Some(ReadMode::ShortExitOk(bytes));
    }
    /// The next `read` streams `extra` bytes more than the file holds and then reports success.
    pub fn long_next_read(&self, extra: usize) {
        self.warm.lock().unwrap().out.read_mode = Some(ReadMode::Long(extra));
    }
    /// The next `read` streams `bytes` bytes and then stalls with the stream open.
    pub fn stall_next_read(&self, bytes: usize) {
        self.warm.lock().unwrap().out.read_mode = Some(ReadMode::Stall(bytes));
    }
    /// The next `read` streams the whole file and then reports a failed exec status.
    pub fn fail_next_read_after_body(&self) {
        self.warm.lock().unwrap().out.read_mode = Some(ReadMode::FailAfter);
    }
    /// The next `read` finds a different file than the one listed.
    pub fn mismatch_next_read(&self) {
        self.warm.lock().unwrap().out.read_mode = Some(ReadMode::Mismatch);
    }
    /// The next answer of `op` (`clear`, `list` or `remove`) is `{"v":1,"error":code}`, once.
    pub fn error_next_out(&self, op: &'static str, code: &'static str) {
        self.warm.lock().unwrap().out.errors.push((op, code));
    }
    /// `list` reports this entry as refused (`not_regular`, `bad_name` or `too_deep`) until the next `clear`.
    pub fn put_out_refused(&self, pod: &str, path: &str, why: &'static str) {
        self.warm.lock().unwrap().out.refused.entry(pod.to_string()).or_default().push((path.to_string(), why));
    }
    /// `list` reports `more: true` (or not).
    pub fn set_out_more(&self, more: bool) {
        self.warm.lock().unwrap().out.more = more;
    }
    /// (pod, operation) of every exec and out operation, in call order.
    pub fn warm_call_log(&self) -> Vec<(String, &'static str)> {
        self.warm.lock().unwrap().out.calls.clone()
    }
    /// From now on every `read` waits (after being recorded) until `gate` opens; `None` removes the gate.
    pub fn out_read_gate(&self, gate: Option<Arc<Gate>>) {
        self.warm.lock().unwrap().out.read_gate = gate;
    }
    /// The (pod, stdin bytes) of every `warm_exec` call.
    pub fn warm_exec_log(&self) -> Vec<(String, Vec<u8>)> {
        self.warm.lock().unwrap().execs.clone()
    }

    /// `volume_available` answers this (default true).
    pub fn set_volume_available(&self, available: bool) {
        self.vols.lock().unwrap().unavailable = !available;
    }
    /// `volume_delete` fails (after its guards) while set.
    pub fn set_volume_delete_fails(&self, fail: bool) {
        self.vols.lock().unwrap().fail_delete = fail;
    }
    /// `volumes` (the PVC listing) fails while set.
    pub fn set_volume_list_fails(&self, fail: bool) {
        self.vols.lock().unwrap().fail_list = fail;
    }
    /// `volume_create` fails while set.
    pub fn set_volume_create_fails(&self, fail: bool) {
        self.vols.lock().unwrap().fail_create = fail;
    }
    /// Scripts `volume_claim_info(name)` (`None` = a 404); unscripted names fall back to the fake's PVCs.
    pub fn script_claim_info(&self, name: &str, info: Option<ClaimInfo>) {
        self.vols.lock().unwrap().claims.insert(name.to_string(), info);
    }
    /// `pods_with_volume(id)` reports `n` pods until changed.
    pub fn set_pods_with_volume(&self, id: uuid::Uuid, n: usize) {
        self.vols.lock().unwrap().pods.insert(id, (n, None));
    }
    /// `pods_with_volume(id)` reports `n` pods for the next `checks` answers, then 0 (a pod that terminates while the barrier polls).
    pub fn set_pods_with_volume_clearing(&self, id: uuid::Uuid, n: usize, checks: u32) {
        self.vols.lock().unwrap().pods.insert(id, (n, Some(checks)));
    }
    /// Inserts a PVC as is (e.g. an operator's claim, a mislabelled or an old orphan one) for the guard and sweep tests.
    pub fn insert_pvc(&self, name: &str, pvc: FakePvc) {
        self.vols.lock().unwrap().pvcs.insert(name.to_string(), pvc);
    }
    pub fn pvc(&self, name: &str) -> Option<FakePvc> {
        self.vols.lock().unwrap().pvcs.get(name).cloned()
    }
    pub fn pvc_names(&self) -> Vec<String> {
        self.vols.lock().unwrap().pvcs.keys().cloned().collect()
    }
    /// How many PVCs `volume_create` actually created (an adoption does not count).
    pub fn volume_creates(&self) -> usize {
        self.vols.lock().unwrap().creates
    }
    /// The names `volume_delete` removed, in order.
    pub fn volume_deletes(&self) -> Vec<String> {
        self.vols.lock().unwrap().deletes.clone()
    }
    /// Every `run` that carried mounts.
    pub fn volume_jobs(&self) -> Vec<RecordedMounts> {
        self.vols.lock().unwrap().jobs.clone()
    }
    /// How many times `pods_with_volume` was asked.
    pub fn pods_with_volume_calls(&self) -> usize {
        self.vols.lock().unwrap().pod_counts
    }
    /// The `(job name, ids)` of every `volume_release_barrier` call.
    pub fn volume_barriers(&self) -> Vec<(String, Vec<uuid::Uuid>)> {
        self.vols.lock().unwrap().barriers.clone()
    }

    pub fn new(canned: HashMap<String, JobResult>) -> Self {
        FakeJobRunner {
            bg: Mutex::new(Bg::default()),
            canned,
            received: Mutex::new(Vec::new()),
            received_changed: tokio::sync::Notify::new(),
            fed: Mutex::new(Vec::new()),
            delegations: Mutex::new(Vec::new()),
            scopes: Mutex::new(Vec::new()),
            run_errors: HashMap::new(),
            identities: Mutex::new(Vec::new()),
            grants: Mutex::new(Vec::new()),
            egress: Default::default(),
            sandbox_network_ready: std::sync::atomic::AtomicBool::new(true),
            network_unknown: std::sync::atomic::AtomicBool::new(false),
            rendezvous: HashMap::new(),
            waits: HashMap::new(),
            opens: HashMap::new(),
            holds: HashMap::new(),
            warm: Mutex::new(Warm::default()),
            policies: Mutex::new(Policies::default()),
            tool_jobs: Mutex::new(Some(crate::jobs::ToolJobList { complete: true, jobs: vec![] })),
            tool_jobs_calls: std::sync::atomic::AtomicUsize::new(0),
            vols: Mutex::new(Vols::default()),
            ready_hook: Mutex::new(None),
            policy_list_hook: Mutex::new(None),
            ready_calls: std::sync::atomic::AtomicUsize::new(0),
            job_ids: Mutex::new(Vec::new()),
            job_names: Mutex::new(Vec::new()),
            timeouts: Mutex::new(Vec::new()),
            dropped: Mutex::new(Vec::new()),
            workload_probe: Mutex::new(None),
        }
    }

    /// `run` of `tool` records the call, then fails with the error `make` builds (a runner whose mint or create failed).
    pub fn with_run_error(mut self, tool: &str, make: impl Fn() -> anyhow::Error + Send + Sync + 'static) -> Self {
        self.run_errors.insert(tool.to_string(), Arc::new(make));
        self
    }

    /// `run` of `tool` stays in flight for `hold` before it answers: calls that wrongly overlap then do so inside the window a
    /// rendezvous tracker observes. A correct schedule never depends on it.
    pub fn with_hold(mut self, tool: &str, hold: std::time::Duration) -> Self {
        self.holds.insert(tool.to_string(), hold);
        self
    }

    /// `run` of `tool` registers with `rv` and waits until its target number of Jobs are in flight at once (or its timeout elapses).
    pub fn with_rendezvous(mut self, tool: &str, rv: Arc<Rendezvous>) -> Self {
        self.rendezvous.entry(tool.to_string()).or_default().push(rv);
        self
    }

    /// `run` of `tool` answers only after `gate` opened.
    pub fn with_wait_for(mut self, tool: &str, gate: Arc<Gate>) -> Self {
        self.waits.insert(tool.to_string(), gate);
        self
    }

    /// `gate` opens right after `run` of `tool` answered.
    pub fn with_opens(mut self, tool: &str, gate: Arc<Gate>) -> Self {
        self.opens.insert(tool.to_string(), gate);
        self
    }

    /// The highest number of Jobs of `tool` that were in flight together, by its first rendezvous (0 when none was set for it).
    pub fn in_flight_peak(&self, tool: &str) -> usize {
        self.rendezvous.get(tool).and_then(|v| v.first()).map_or(0, |rv| rv.peak())
    }

    /// S18, the runner's own second lock: a `network: none` sandbox row is refused while the policy is not ready.
    async fn require_sandbox_ready(&self, tool: &ToolManifestRow) -> anyhow::Result<()> {
        let none = tool.sandbox.as_ref().is_some_and(|s| s.network == crate::jobs::SandboxNetwork::None);
        if none && !JobRunner::sandbox_network_ready(self).await {
            tracing::error!(tool = %tool.name, "sandbox network policy missing; refusing a network: none sandbox Job");
            anyhow::bail!("{}", crate::jobs::SANDBOX_POLICY_MISSING);
        }
        Ok(())
    }

    /// Test hook: what `sandbox_network_ready` answers from now on.
    pub fn set_sandbox_network_ready(&self, ready: bool) {
        self.sandbox_network_ready.store(ready, std::sync::atomic::Ordering::SeqCst);
    }

    /// Gives the fake operator egress profiles, so the turn loop's P9 gate sees them.
    pub fn set_egress_profiles(&self, p: std::sync::Arc<crate::egress::EgressProfiles>) {
        self.egress.install(p);
    }

    /// `(tool name, grant)` of every `run_with_services` call (plain `run` calls are not recorded here).
    pub fn service_grants(&self) -> Vec<(String, ServiceGrant)> {
        self.grants.lock().unwrap().clone()
    }

    pub fn script_start(&self, task: TaskId, s: FakeStart) {
        self.bg.lock().unwrap().start.insert(task, s);
    }

    /// The LAST value is sticky.
    pub fn script_observations(&self, task: TaskId, seq: Vec<Result<BgObservation, String>>) {
        self.bg
            .lock()
            .unwrap()
            .observe
            .insert(task, Script(seq.into()));
    }

    /// The last value is sticky.
    pub fn script_collect(&self, task: TaskId, seq: Vec<Result<JobResult, String>>) {
        self.bg
            .lock()
            .unwrap()
            .collect
            .insert(task, Script(seq.into()));
    }

    /// The last value is sticky.
    pub fn script_delete(&self, task: TaskId, seq: Vec<FakeDelete>) {
        self.bg
            .lock()
            .unwrap()
            .delete
            .insert(task, Script(seq.into()));
    }

    /// `observe_background(task)` never returns (it still counts as observed).
    pub fn hang_observe(&self, task: TaskId) {
        self.bg.lock().unwrap().hang_observe.insert(task);
    }

    /// `observe_background(task)` panics (a supervisor-crash test).
    pub fn panic_on_observe(&self, task: TaskId) {
        self.bg.lock().unwrap().panic_observe.insert(task);
    }

    /// `collect_background(task)` never returns (it is still recorded as collected).
    pub fn hang_collect(&self, task: TaskId) {
        self.bg.lock().unwrap().hang_collect.insert(task);
    }

    /// `delete_background(task)` never returns (it is still recorded as deleted).
    pub fn hang_delete(&self, task: TaskId) {
        self.bg.lock().unwrap().hang_delete.insert(task);
    }

    pub fn started(&self) -> Vec<StartRecord> {
        self.bg.lock().unwrap().started.clone()
    }

    pub fn observed(&self, task: TaskId) -> usize {
        self.bg
            .lock()
            .unwrap()
            .observed
            .get(&task)
            .copied()
            .unwrap_or(0)
    }

    pub fn collected(&self) -> Vec<TaskId> {
        self.bg.lock().unwrap().collected.clone()
    }

    /// One entry per delete CALL, including failing ones.
    pub fn deleted(&self) -> Vec<TaskId> {
        self.bg.lock().unwrap().deleted.clone()
    }

    /// The delegation tokens this runner was handed for `tool_name`, in
    /// call order.
    pub fn delegations_for(&self, tool_name: &str) -> Vec<Option<String>> {
        self.delegations
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name == tool_name)
            .map(|(_, d)| d.clone())
            .collect()
    }

    /// The target scope claims this runner was handed for `tool_name`, in call order.
    pub fn scopes_for(&self, tool_name: &str) -> Vec<kubeclaw_broker::ScopeClaim> {
        self.scopes.lock().unwrap().iter().filter(|(name, _)| name == tool_name).map(|(_, s)| s.clone()).collect()
    }

    /// The identity tokens this runner was handed for `tool_name`, in call order.
    pub fn identities_for(&self, tool_name: &str) -> Vec<Option<String>> {
        self.identities
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name == tool_name)
            .map(|(_, i)| i.clone())
            .collect()
    }

    /// Every `(tool_name, attachments)` this runner has observed via
    /// `run()`, in call order.
    pub fn received(&self) -> Vec<(String, Vec<WorkspaceAttachment>)> {
        self.received.lock().unwrap().clone()
    }

    /// Completes once `run` has been entered at least `n` times for `tool_name` (an event, not a sleep; tests wrap it in a timeout).
    pub async fn wait_for_received(&self, tool_name: &str, n: usize) {
        loop {
            let notified = self.received_changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable(); // armed BEFORE the check: a call between check and await is not missed
            if self.received.lock().unwrap().iter().filter(|(name, _)| name == tool_name).count() >= n {
                return;
            }
            notified.await;
        }
    }

    /// The documents fed to `tool_name`'s container on stdin, in call order.
    pub fn fed_for(&self, tool_name: &str) -> Vec<serde_json::Value> {
        self.fed
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name == tool_name)
            .map(|(_, d)| d.clone())
            .collect()
    }

    /// Convenience filter: just the attachment lists this runner saw
    /// for calls to `tool_name`, in call order.
    pub fn received_for(&self, tool_name: &str) -> Vec<Vec<WorkspaceAttachment>> {
        self.received
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name == tool_name)
            .map(|(_, atts)| atts.clone())
            .collect()
    }
}

#[async_trait]
impl JobRunner for FakeJobRunner {
    fn egress_gate(&self, tool: &ToolManifestRow) -> crate::egress::EgressGate {
        crate::jobs::k8s::egress_gate_of(&self.egress.snapshot(), tool)
    }

    async fn task_policy_ensure(&self, root: uuid::Uuid, set: &crate::jobs::k8s::scope_policy::PolicySet) -> anyhow::Result<()> {
        use crate::jobs::k8s::scope_policy as sp;
        let mut p = self.policies.lock().unwrap();
        if p.forbidden {
            return Err(forbidden_error("networkpolicies is forbidden"));
        }
        if p.fail_ensure {
            anyhow::bail!("FakeJobRunner: task_policy_ensure is scripted to fail");
        }
        for np in set.egress.iter().chain(set.dns.iter()) {
            let name = np.metadata.name.clone().unwrap_or_default();
            let labels = np.metadata.labels.clone().unwrap_or_default();
            anyhow::ensure!(sp::parse_policy_name(&name).map(|(r, _)| r) == Some(root), "FakeJobRunner: policy '{name}' does not belong to root {root}");
            let op = match p.objects.get(&name) {
                None => "create",
                Some((h, _)) if *h == set.hash => "exists",
                Some(_) => "replace",
            };
            if op != "exists" {
                p.objects.insert(name.clone(), (set.hash.clone(), labels));
            }
            p.ops.push((op.to_string(), name));
        }
        Ok(())
    }

    async fn tool_jobs(&self) -> anyhow::Result<crate::jobs::ToolJobList> {
        self.tool_jobs_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.tool_jobs.lock().unwrap().clone().ok_or_else(|| anyhow::anyhow!("the tool job list failed"))
    }

    async fn task_policies(&self) -> anyhow::Result<Vec<crate::jobs::TaskPolicy>> {
        let hook = self.policy_list_hook.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook().await;
        }
        use crate::jobs::k8s::scope_policy as sp;
        use crate::jobs::{TaskPolicy, TaskPolicyKind};
        let mut p = self.policies.lock().unwrap();
        if p.forbidden {
            return Err(forbidden_error("networkpolicies is forbidden"));
        }
        p.ops.push(("list".to_string(), String::new()));
        Ok(p.objects
            .iter()
            .filter(|(_, (_, l))| l.get(sp::LABEL_MANAGED_BY).map(String::as_str) == Some("kubeclaw") && l.contains_key(sp::LABEL_SCOPE))
            .map(|(name, (hash, l))| TaskPolicy {
                name: name.clone(),
                root: l.get(sp::LABEL_SCOPE).and_then(|v| uuid::Uuid::parse_str(v).ok()),
                kind: match l.get(sp::LABEL_SCOPE_POLICY).map(String::as_str) {
                    Some("egress") => TaskPolicyKind::Egress,
                    Some("dns") => TaskPolicyKind::Dns,
                    _ => TaskPolicyKind::Unknown,
                },
                hash: Some(hash.clone()),
            })
            .collect())
    }

    async fn task_policy_delete(&self, name: &str) -> anyhow::Result<()> {
        use crate::jobs::k8s::scope_policy as sp;
        let Some((root, _)) = sp::parse_policy_name(name) else {
            anyhow::bail!("refusing to delete '{name}': not a per-task network policy name");
        };
        let mut p = self.policies.lock().unwrap();
        if p.forbidden {
            return Err(forbidden_error("networkpolicies is forbidden"));
        }
        let ours = p.objects.get(name).is_some_and(|(_, l)| {
            l.get(sp::LABEL_MANAGED_BY).map(String::as_str) == Some("kubeclaw") && l.get(sp::LABEL_SCOPE) == Some(&root.to_string())
        });
        if ours {
            p.objects.remove(name);
            p.ops.push(("delete".to_string(), name.to_string()));
        }
        Ok(())
    }

    async fn warm_start(&self, spec: &WarmPodSpec) -> anyhow::Result<()> {
        crate::jobs::check_sandbox_row(&spec.tool, &ServiceGrant::default())?;
        self.require_sandbox_ready(&spec.tool).await?;
        crate::jobs::k8s::check_admitted(&self.egress.snapshot(), &spec.tool, spec.egress_admitted.as_ref()).map_err(|r| r.into_error())?;
        let mut w = self.warm.lock().unwrap();
        if w.forbid_start {
            return Err(anyhow::Error::new(kube::Error::Api(kube::core::ErrorResponse {
                status: "Failure".into(),
                message: "pods is forbidden".into(),
                reason: "Forbidden".into(),
                code: 403,
            })));
        }
        if w.policy_failed_start {
            return Err(crate::jobs::k8s::warm_policy_failed());
        }
        if w.fail_start {
            anyhow::bail!("FakeJobRunner: warm_start is scripted to fail");
        }
        let work_mounted = spec.mounts.iter().any(|m| m.path == "/work");
        anyhow::ensure!(work_mounted == (spec.work == crate::jobs::WorkSource::Pvc), "FakeJobRunner: /work source and mounts disagree");
        let mut paths = std::collections::HashSet::new();
        anyhow::ensure!(spec.mounts.iter().all(|m| paths.insert(m.path.as_str())), "FakeJobRunner: two volume mounts share a path");
        if w.pods.contains_key(&spec.pod_name) {
            anyhow::bail!("FakeJobRunner: pod '{}' already exists", spec.pod_name);
        }
        w.starts += 1;
        w.pods.insert(
            spec.pod_name.clone(),
            FakeWarmPod { spec: spec.clone(), phase: WarmPhase::Running, created: chrono::Utc::now(), deleting: false, hide_warm_id: false },
        );
        Ok(())
    }

    async fn warm_wait_running(&self, pod: &str, _timeout: std::time::Duration) -> anyhow::Result<()> {
        let w = self.warm.lock().unwrap();
        if w.fail_wait {
            anyhow::bail!("FakeJobRunner: warm_wait_running is scripted to fail");
        }
        match w.pods.get(pod).map(|p| p.phase) {
            Some(WarmPhase::Running) => Ok(()),
            Some(ph) => anyhow::bail!("FakeJobRunner: pod '{pod}' is {ph:?}"),
            None => anyhow::bail!("FakeJobRunner: no pod '{pod}'"),
        }
    }

    async fn warm_exec(
        &self,
        pod: &str,
        spec: Vec<u8>,
        _deadline: std::time::Duration,
        cap: usize,
    ) -> Result<Vec<u8>, WarmExecError> {
        let gate = {
            let mut w = self.warm.lock().unwrap();
            w.execs.push((pod.to_string(), spec.clone()));
            w.out.calls.push((pod.to_string(), "exec"));
            w.exec_gate.clone()
        };
        if let Some(gate) = gate {
            gate.wait().await;
        }
        let mut w = self.warm.lock().unwrap();
        match w.pods.get(pod).map(|p| p.phase) {
            None => return Err(WarmExecError::Connection(anyhow::anyhow!("FakeJobRunner: no pod '{pod}'"))),
            Some(WarmPhase::Running) => {}
            Some(ph) => return Err(WarmExecError::Connection(anyhow::anyhow!("FakeJobRunner: pod '{pod}' is {ph:?}, not Running"))),
        }
        // The same single-line invariant as the real runner (`kubeclaw-exec line`).
        crate::jobs::k8s::warm_exec_line(&spec).map_err(WarmExecError::Connection)?;
        if let Some(files) = w.out.exec_files.pop_front() {
            for (path, bytes) in files {
                w.out.put(pod, &path, bytes);
            }
        }
        let out = match w.exec_script.pop_front() {
            Some(r) => r?,
            None => echo_exec_result(&spec),
        };
        if out.len() > cap {
            return Err(WarmExecError::OutputTooLarge);
        }
        Ok(out)
    }

    async fn warm_out_op(
        &self,
        pod: &str,
        spec: Vec<u8>,
        _deadline: std::time::Duration,
        cap: usize,
    ) -> Result<Vec<u8>, WarmExecError> {
        use serde_json::json;
        let line = crate::jobs::k8s::warm_exec_line(&spec).map_err(WarmExecError::Connection)?;
        let v: serde_json::Value = serde_json::from_slice(&line).map_err(|e| WarmExecError::Connection(e.into()))?;
        let op: &'static str = match v["op"].as_str() {
            Some("clear") => "clear",
            Some("list") => "list",
            Some("remove") => "remove",
            _ => return Ok(br#"{"v":1,"error":"bad_spec"}"#.to_vec()),
        };
        let mut w = self.warm.lock().unwrap();
        w.out.calls.push((pod.to_string(), op));
        if let Some(i) = w.out.fail.iter().position(|f| *f == op) {
            w.out.fail.remove(i);
            return Err(WarmExecError::Connection(anyhow::anyhow!("FakeJobRunner: out {op} is scripted to fail")));
        }
        match w.pods.get(pod).map(|p| p.phase) {
            Some(WarmPhase::Running) => {}
            _ => return Err(WarmExecError::Connection(anyhow::anyhow!("FakeJobRunner: no running pod '{pod}'"))),
        }
        if let Some(i) = w.out.errors.iter().position(|(o, _)| *o == op) {
            let (_, code) = w.out.errors.remove(i);
            return Ok(format!("{}\n", json!({"v":1,"error":code})).into_bytes());
        }
        let refused = w.out.refused.get(pod).cloned().unwrap_or_default();
        let more = w.out.more;
        if op == "clear" {
            w.out.refused.remove(pod);
        }
        let tree = w.out.trees.entry(pod.to_string()).or_default();
        let answer = match op {
            "clear" => {
                let n = tree.len() + refused.len();
                tree.clear();
                json!({"v":1,"cleared":n})
            }
            "list" => {
                let files: Vec<_> = tree
                    .iter()
                    .map(|(p, f)| json!({"path":p,"size":f.bytes.len(),"dev":1,"ino":f.ino,"mtime_ns":f.mtime_ns}))
                    .collect();
                let refused: Vec<_> = refused.iter().map(|(p, why)| json!({"path":p,"why":why})).collect();
                json!({"v":1,"files":files,"refused":refused,"more":more})
            }
            _ => {
                let path = v["path"].as_str().unwrap_or_default();
                let same = tree.get(path).is_some_and(|f| {
                    v["ino"] == f.ino && v["size"] == f.bytes.len() && v["dev"] == 1 && v["mtime_ns"] == f.mtime_ns
                });
                if same {
                    tree.remove(path);
                }
                json!({"v":1,"removed":same})
            }
        };
        let out = format!("{answer}\n").into_bytes();
        if out.len() > cap {
            return Err(WarmExecError::OutputTooLarge);
        }
        Ok(out)
    }

    async fn warm_out_read(
        &self,
        pod: &str,
        spec: Vec<u8>,
        deadline: std::time::Duration,
    ) -> Result<crate::jobs::OutRead, WarmExecError> {
        let line = crate::jobs::k8s::warm_exec_line(&spec).map_err(WarmExecError::Connection)?;
        let v: serde_json::Value = serde_json::from_slice(&line).map_err(|e| WarmExecError::Connection(e.into()))?;
        let gate = {
            let mut w = self.warm.lock().unwrap();
            w.out.calls.push((pod.to_string(), "read"));
            w.out.read_gate.clone()
        };
        if let Some(gate) = gate {
            gate.wait().await;
        }
        let mut w = self.warm.lock().unwrap();
        if let Some(i) = w.out.fail.iter().position(|f| *f == "read") {
            w.out.fail.remove(i);
            return Err(WarmExecError::Connection(anyhow::anyhow!("FakeJobRunner: out read is scripted to fail")));
        }
        if w.pods.get(pod).map(|p| p.phase) != Some(WarmPhase::Running) {
            return Err(WarmExecError::Connection(anyhow::anyhow!("FakeJobRunner: no running pod '{pod}'")));
        }
        let path = v["path"].as_str().unwrap_or_default();
        let mode = w.out.read_mode.take();
        let found = w.out.trees.get(pod).and_then(|t| t.get(path)).filter(|f| {
            v["ino"] == f.ino && v["size"] == f.bytes.len() && v["dev"] == 1
        });
        let end = tokio::time::Instant::now() + deadline;
        let failed = || Some(Err("command terminated with non-zero exit code: exit status 1".to_string()));
        // The executor exits non-zero before the first byte when the file is not the one listed.
        let (Some(file), false) = (found, matches!(mode, Some(ReadMode::Mismatch))) else {
            return Ok(assemble_out_read(Box::new(std::io::Cursor::new(Vec::new())), Box::pin(async move { failed() }), Box::new(()), Box::new(|| {}), v["size"].as_u64().unwrap_or(0), end));
        };
        let size = file.bytes.len() as u64;
        let mut bytes = file.bytes.clone();
        let mut ok = true;
        let mut stall = false;
        match mode {
            Some(ReadMode::Short(n)) => {
                bytes.truncate(n);
                ok = false;
            }
            Some(ReadMode::ShortExitOk(n)) => bytes.truncate(n),
            Some(ReadMode::FailAfter) => ok = false,
            Some(ReadMode::Long(extra)) => bytes.extend(std::iter::repeat_n(0xee, extra)),
            Some(ReadMode::Stall(n)) => {
                bytes.truncate(n);
                stall = true;
            }
            _ => {}
        }
        let body: Box<dyn tokio::io::AsyncRead + Send + Unpin> = if stall {
            Box::new(tokio::io::AsyncReadExt::chain(std::io::Cursor::new(bytes), PendingForever))
        } else {
            Box::new(std::io::Cursor::new(bytes))
        };
        let status: OutStatus = if stall { Box::pin(futures::future::pending()) } else { Box::pin(async move { if ok { Some(Ok(())) } else { failed() } }) };
        Ok(assemble_out_read(body, status, Box::new(()), Box::new(|| {}), size, end))
    }

    async fn warm_delete(&self, pod: &str) -> anyhow::Result<()> {
        let mut w = self.warm.lock().unwrap();
        w.deletes += 1;
        if w.delete_leaves_pod {
            if let Some(p) = w.pods.get_mut(pod) {
                p.deleting = true;
                if let Some(n) = w.vanish_after_checks {
                    w.vanishing.insert(pod.to_string(), n);
                }
            }
        } else {
            w.pods.remove(pod);
        }
        Ok(())
    }

    async fn warm_pod_exists(&self, pod: &str) -> anyhow::Result<bool> {
        let mut w = self.warm.lock().unwrap();
        if let Some(left) = w.vanishing.get_mut(pod) {
            if *left == 0 {
                w.vanishing.remove(pod);
                w.pods.remove(pod);
                return Ok(false);
            }
            *left -= 1;
        }
        Ok(w.pods.contains_key(pod))
    }

    async fn warm_pods(&self) -> anyhow::Result<Vec<WarmPod>> {
        let w = self.warm.lock().unwrap();
        let mut v: Vec<WarmPod> = w
            .pods
            .values()
            .map(|p| WarmPod {
                name: p.spec.pod_name.clone(),
                warm_id: (!p.hide_warm_id).then_some(p.spec.warm_id),
                created: p.created,
                phase: p.phase,
                deleting: p.deleting,
            })
            .collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(v)
    }

    fn warm_available(&self) -> bool {
        !self.warm.lock().unwrap().unavailable
    }

    async fn volume_create(&self, spec: &VolumeSpec) -> anyhow::Result<()> {
        use crate::jobs::{VOLUME_CLASS_LABEL, VOLUME_ID_LABEL, VOLUME_LABEL};
        anyhow::ensure!(
            spec.pvc_name == crate::jobs::volume_pvc_name(spec.volume_id),
            "the PVC name '{}' does not match volume id {}",
            spec.pvc_name,
            spec.volume_id
        );
        let mut v = self.vols.lock().unwrap();
        anyhow::ensure!(!v.fail_create, "FakeJobRunner: volume_create is scripted to fail");
        if let Some(existing) = v.pvcs.get(&spec.pvc_name) {
            let id = spec.volume_id.to_string();
            anyhow::ensure!(
                existing.labels.get(VOLUME_ID_LABEL) == Some(&id),
                "a PVC named '{}' exists and belongs to another volume",
                spec.pvc_name
            );
            return Ok(());
        }
        let labels = [
            (VOLUME_LABEL, "true".to_string()),
            (VOLUME_ID_LABEL, spec.volume_id.to_string()),
            (VOLUME_CLASS_LABEL, spec.class.clone()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        v.creates += 1;
        v.pvcs.insert(
            spec.pvc_name.clone(),
            FakePvc { labels, access_modes: vec!["ReadWriteOnce".into()], created: chrono::Utc::now(), owned: false, deleting: false, size: Some(format!("{}Mi", spec.size_mib)) },
        );
        Ok(())
    }

    async fn volume_delete(&self, name: &str) -> anyhow::Result<()> {
        anyhow::ensure!(crate::jobs::is_managed_pvc_name(name), "refusing to delete '{name}': not a managed volume name");
        let mut v = self.vols.lock().unwrap();
        let Some(pvc) = v.pvcs.get(name) else { return Ok(()) };
        crate::jobs::check_managed_pvc(name, &pvc.labels)?;
        anyhow::ensure!(!v.fail_delete, "FakeJobRunner: volume_delete is scripted to fail");
        v.pvcs.remove(name);
        v.deletes.push(name.to_string());
        Ok(())
    }

    async fn volume_exists(&self, name: &str) -> anyhow::Result<bool> {
        Ok(self.vols.lock().unwrap().pvcs.contains_key(name))
    }

    async fn volumes(&self) -> anyhow::Result<Vec<ManagedPvc>> {
        let v = self.vols.lock().unwrap();
        anyhow::ensure!(!v.fail_list, "FakeJobRunner: volumes is scripted to fail");
        Ok(v.pvcs
            .iter()
            .filter(|(_, p)| p.labels.get(crate::jobs::VOLUME_LABEL).map(String::as_str) == Some("true"))
            .map(|(n, p)| ManagedPvc {
                name: n.clone(),
                volume_id: p.labels.get(crate::jobs::VOLUME_ID_LABEL).and_then(|x| uuid::Uuid::parse_str(x).ok()),
                created: p.created,
                owned: p.owned,
                deleting: p.deleting,
                class: p.labels.get(crate::jobs::VOLUME_CLASS_LABEL).cloned(),
                size: p.size.clone(),
            })
            .collect())
    }

    async fn volume_claim_info(&self, name: &str) -> anyhow::Result<Option<ClaimInfo>> {
        let v = self.vols.lock().unwrap();
        if let Some(scripted) = v.claims.get(name) {
            return Ok(scripted.clone());
        }
        Ok(v.pvcs.get(name).map(|p| ClaimInfo { access_modes: p.access_modes.clone(), labels: p.labels.clone() }))
    }

    async fn pods_with_volume(&self, id: uuid::Uuid) -> anyhow::Result<usize> {
        let mut v = self.vols.lock().unwrap();
        v.pod_counts += 1;
        let running = v.inflight.iter().filter(|(_, ids)| ids.contains(&id)).count() + self.warm_pods_mounting(id);
        let Some((n, left)) = v.pods.get_mut(&id) else { return Ok(running) };
        let answer = *n;
        match left {
            Some(0) => {
                *n = 0;
                Ok(running)
            }
            Some(l) => {
                *l -= 1;
                Ok(answer + running)
            }
            None => Ok(answer + running),
        }
    }

    /// Records the call, then answers `true` as soon as `pods_with_volume` is 0 for every id (polling every 10 ms), `false` when
    /// `timeout` elapses first. The Job itself is not modelled (it is "gone"); a scripted delete failure is an `Err`.
    async fn volume_release_barrier(&self, job_name: &str, ids: &[uuid::Uuid], wait: std::time::Duration) -> anyhow::Result<bool> {
        let fail = {
            let mut v = self.vols.lock().unwrap();
            v.barriers.push((job_name.to_string(), ids.to_vec()));
            v.fail_delete
        };
        // Like the real runner: a failing delete (and any K8s trouble) is "not clear", never an error.
        if fail {
            tokio::time::sleep(wait).await;
            return Ok(false);
        }
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let mut clear = true;
            for id in ids {
                if self.pods_with_volume(*id).await? > 0 {
                    clear = false;
                }
            }
            if clear {
                return Ok(true);
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return Ok(false);
            }
            tokio::time::sleep(left.min(std::time::Duration::from_millis(10))).await;
        }
    }

    fn volume_available(&self) -> bool {
        !self.vols.lock().unwrap().unavailable
    }

    async fn sandbox_network_ready(&self) -> bool {
        let n = self.ready_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        let hook = self.ready_hook.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(n).await;
        }
        self.sandbox_network_ready.load(std::sync::atomic::Ordering::SeqCst)
    }

    async fn sandbox_network_state(&self) -> crate::jobs::NetworkState {
        if self.network_unknown.load(std::sync::atomic::Ordering::SeqCst) {
            return crate::jobs::NetworkState::Unknown;
        }
        if JobRunner::sandbox_network_ready(self).await {
            crate::jobs::NetworkState::Ready
        } else {
            crate::jobs::NetworkState::Missing
        }
    }

    async fn run(
        &self,
        tool: &ToolManifestRow,
        inv: &ToolInvocation,
        _principal: &PrincipalId,
        attachments: &[WorkspaceAttachment],
        delegation: Option<&str>,
        identity: Option<&str>,
    ) -> anyhow::Result<JobResult> {
        crate::jobs::check_sandbox_row(tool, &ServiceGrant::default())?;
        self.require_sandbox_ready(tool).await?;
        // The admission/spawn consistency check of the Kubernetes runner, against this fake's profiles now: nothing is recorded.
        if let Some(refused) = crate::jobs::k8s::admitted_refusal(&self.egress.snapshot(), tool, inv.egress_admitted.as_ref()) {
            return Ok(refused);
        }
        let probe = self.workload_probe.lock().unwrap().clone();
        let registered = match (probe, inv.job_id) {
            (Some(pool), Some(id)) => kubeclaw_store::egress::workload_exists(&pool, id).await.ok(),
            _ => None,
        };
        self.job_ids.lock().unwrap().push((tool.name.clone(), inv.job_id, registered));
        let job_name = inv.job_id.map(|id| crate::jobs::k8s::tool_job_name(&tool.name, &inv.turn_id, id));
        self.job_names.lock().unwrap().push((tool.name.clone(), job_name));
        self.timeouts.lock().unwrap().push((tool.name.clone(), tool.timeout_seconds));
        let mut answered = DropRecord { dropped: &self.dropped, tool: &tool.name, answered: false };
        let document = match (&tool.exec, &inv.exec_spec) {
            (Some(_), Some(spec)) => spec.clone(),
            (Some(_), None) => anyhow::bail!("a command-template tool was dispatched without its executor spec"),
            (None, _) => serde_json::to_value(inv)?,
        };
        // The runner's own refusals, before anything is recorded or "created".
        let mut paths = std::collections::BTreeSet::new();
        anyhow::ensure!(inv.mounts.iter().all(|m| paths.insert(m.path.as_str())), "two volume mounts share a path");
        let managed_ids: Vec<uuid::Uuid> = inv.mounts.iter().filter_map(|m| m.volume_id).collect();
        if !managed_ids.is_empty() && inv.job_id.is_none() {
            return Ok(crate::jobs::k8s::tool_job_failed(
                "fake",
                tool,
                inv,
                anyhow::anyhow!("a call with managed volume mounts must carry a job_id"),
            ));
        }
        let _inflight = (!managed_ids.is_empty()).then(|| {
            let mut v = self.vols.lock().unwrap();
            let key = v.next_inflight;
            v.next_inflight += 1;
            v.inflight.push((key, managed_ids.clone()));
            InFlightMounts { vols: &self.vols, key }
        });
        if !inv.mounts.is_empty() {
            self.vols.lock().unwrap().jobs.push(RecordedMounts {
                tool: tool.name.clone(),
                job_name: inv.job_id.map(|id| crate::jobs::k8s::tool_job_name(&tool.name, &inv.turn_id, id)),
                mounts: inv.mounts.clone(),
                pod_labels: crate::jobs::mount_pod_labels(&inv.mounts),
            });
        }
        self.fed.lock().unwrap().push((tool.name.clone(), document));
        self.identities
            .lock()
            .unwrap()
            .push((tool.name.clone(), identity.map(str::to_string)));
        self.delegations
            .lock()
            .unwrap()
            .push((tool.name.clone(), delegation.map(str::to_string)));
        self.scopes.lock().unwrap().push((tool.name.clone(), inv.scope.clone()));
        if let Some(make) = self.run_errors.get(&tool.name) {
            return Err(make());
        }
        self.received
            .lock()
            .unwrap()
            .push((tool.name.clone(), attachments.to_vec()));
        self.received_changed.notify_waiters();
        let mut in_flight = Vec::new();
        for rv in self.rendezvous.get(&tool.name).into_iter().flatten() {
            in_flight.push(rv.enter().await);
        }
        if let Some(gate) = self.waits.get(&tool.name) {
            gate.wait().await;
        }
        if let Some(hold) = self.holds.get(&tool.name) {
            tokio::time::sleep(*hold).await;
        }
        let answer = self.canned.get(&tool.name).cloned().ok_or_else(|| {
            anyhow::anyhow!("FakeJobRunner: no canned result for tool '{}'", tool.name)
        });
        if let Some(gate) = self.opens.get(&tool.name) {
            gate.open();
        }
        for entry in in_flight {
            entry.finish();
        }
        answered.answered = true;
        answer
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
        crate::jobs::check_sandbox_row(tool, services)?;
        self.require_sandbox_ready(tool).await?;
        self.grants
            .lock()
            .unwrap()
            .push((tool.name.clone(), services.clone()));
        self.run(tool, inv, principal, attachments, delegation, identity)
            .await
    }

    async fn start_background(&self, req: &BackgroundStart) -> anyhow::Result<StartOutcome> {
        // As the Kubernetes runner: a call whose profile changed since admission starts nothing and is not recorded.
        if let Some(refused) = crate::jobs::k8s::admitted_refusal(&self.egress.snapshot(), &req.tool, req.inv.egress_admitted.as_ref()) {
            return Ok(StartOutcome::Failed(refused));
        }
        let probe = self.workload_probe.lock().unwrap().clone();
        let egress_registered = match probe {
            Some(pool) => kubeclaw_store::egress::workload_exists(&pool, req.task.0).await.ok(),
            None => None,
        };
        let script = {
            let mut g = self.bg.lock().unwrap();
            g.started.push(StartRecord {
                task: req.task,
                tool: req.tool.name.clone(),
                inv: req.inv.clone(),
                principal: req.principal,
                attachments: req.attachments.len(),
                delegation: req.delegation.clone(),
                identity: req.identity.clone(),
                egress_registered,
                deadline_seconds: req.deadline_seconds,
                services: req.services.clone(),
            });
            g.start.get(&req.task).cloned().unwrap_or(FakeStart::Fed)
        };
        match script {
            FakeStart::Fed => Ok(StartOutcome::Fed),
            FakeStart::Failed(r) => Ok(StartOutcome::Failed(r)),
            FakeStart::Error(m) => Err(anyhow::anyhow!(m)),
            FakeStart::Hang => std::future::pending::<anyhow::Result<StartOutcome>>().await,
        }
    }

    async fn observe_background(&self, task: TaskId) -> anyhow::Result<BgObservation> {
        let (hang, panics) = {
            let mut g = self.bg.lock().unwrap();
            *g.observed.entry(task).or_default() += 1;
            (
                g.hang_observe.contains(&task),
                g.panic_observe.contains(&task),
            )
        };
        if panics {
            panic!("FakeJobRunner: scripted observe panic");
        }
        if hang {
            return std::future::pending().await;
        }
        let mut g = self.bg.lock().unwrap();
        match g.observe.get_mut(&task).and_then(Script::next) {
            Some(Ok(o)) => Ok(o),
            Some(Err(m)) => Err(anyhow::anyhow!(m)),
            None => Ok(BgObservation::Running { fed: true }),
        }
    }

    async fn collect_background(&self, task: TaskId) -> anyhow::Result<JobResult> {
        let hang = {
            let mut g = self.bg.lock().unwrap();
            g.collected.push(task);
            g.hang_collect.contains(&task)
        };
        if hang {
            return std::future::pending().await;
        }
        let mut g = self.bg.lock().unwrap();
        match g.collect.get_mut(&task).and_then(Script::next) {
            Some(Ok(r)) => Ok(r),
            Some(Err(m)) => Err(anyhow::anyhow!(m)),
            None => Err(anyhow::anyhow!("FakeJobRunner: no scripted collect")),
        }
    }

    async fn delete_background(&self, task: TaskId) -> anyhow::Result<DeleteOutcome> {
        let hang = {
            let mut g = self.bg.lock().unwrap();
            g.deleted.push(task);
            g.hang_delete.contains(&task)
        };
        if hang {
            return std::future::pending().await;
        }
        let mut g = self.bg.lock().unwrap();
        match g.delete.get_mut(&task).and_then(Script::next) {
            Some(FakeDelete::Deleted) | None => Ok(DeleteOutcome::Deleted),
            Some(FakeDelete::NotFound) => Ok(DeleteOutcome::NotFound),
            Some(FakeDelete::Error(m)) => Err(anyhow::anyhow!(m)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::{JobResult, ToolInvocation, ToolManifestRow};
    use kubeclaw_store::PrincipalId;
    use std::collections::HashMap;

    #[tokio::test]
    async fn fake_records_ensure_in_order_and_replaces_on_a_different_hash() {
        use crate::jobs::k8s::scope_policy::{build, policy_names};
        let root = uuid::Uuid::from_u128(9);
        let scope = |c: &str| kubeclaw_broker::TargetScope::parse(&serde_json::json!({"targets": [{"cidr": c}]})).unwrap();
        let (main, dns) = policy_names(root);
        let f = FakeJobRunner::new(HashMap::new());
        let a = build(root, &scope("10.0.0.0/24"), &[], &["0.0.0.0/0".parse().unwrap()], true).unwrap();
        f.task_policy_ensure(root, &a).await.unwrap();
        f.task_policy_ensure(root, &a).await.unwrap();
        let b = build(root, &scope("10.0.1.0/24"), &[], &["0.0.0.0/0".parse().unwrap()], false).unwrap();
        f.task_policy_ensure(root, &b).await.unwrap();
        let short = |n: &str| if n == main { "main" } else if n == dns { "dns" } else { "other" }.to_string();
        let ops: Vec<(String, String)> = f.policy_ops().iter().map(|(o, n)| (o.clone(), short(n))).collect();
        let want = [("create", "main"), ("create", "dns"), ("exists", "main"), ("exists", "dns"), ("replace", "main")];
        assert_eq!(ops, want.map(|(o, n)| (o.to_string(), n.to_string())));
        assert_eq!(f.policy_hash(&main), Some(b.hash.clone()));
        assert_eq!(f.policy_hash(&dns), Some(a.hash.clone()), "the dns policy of the older set is left as it was");
        assert_eq!(f.policy_labels(&main).unwrap()["kubeclaw.io/task-scope"], root.to_string());
        let listed = f.task_policies().await.unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().all(|p| p.root == Some(root)));
        f.task_policy_delete(&main).await.unwrap();
        assert!(f.policy_hash(&main).is_none());
        assert!(f.task_policy_delete("other").await.is_err());
        f.set_policy_forbidden(true);
        let e = f.task_policy_ensure(root, &a).await.unwrap_err();
        assert!(crate::jobs::k8s::policy_forbidden(&e));
        f.set_policy_forbidden(false);
        f.set_policy_ensure_fails(true);
        assert!(f.task_policy_ensure(root, &a).await.is_err());
    }

    fn tool(name: &str) -> ToolManifestRow {
        ToolManifestRow {
            sandbox: None,
            volumes: Vec::new(),
        requires_approval: false,
        parallel_safe: false,
        user_services: false,
            uses: Default::default(),
            name: name.to_string(),
            image: "example.com/x@sha256:2222222222222222222222222222222222222222222222222222222222222222".to_string(),
            description: "test".to_string(),
            args_json_schema: serde_json::json!({}),
            credentials: vec![],
            resources: serde_json::json!({}),
            timeout_seconds: 10,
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

    fn invocation(name: &str) -> ToolInvocation {
        ToolInvocation {
            exec_spec: None,
            mounts: Vec::new(),
            job_id: None,
            tool: name.to_string(),
            arguments: serde_json::json!({}),
            turn_id: "turn-1".to_string(),
            workspace: "/workspace".to_string(),
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
            egress_admitted: None,
        }
    }

    #[tokio::test]
    async fn returns_the_canned_result_for_a_known_tool_name() {
        let mut canned = HashMap::new();
        canned.insert(
            "web_search".to_string(),
            JobResult::Ok(serde_json::json!({"content": [], "isError": false})),
        );
        let runner = FakeJobRunner::new(canned);
        let principal = PrincipalId(uuid::Uuid::new_v4());
        let result = runner
            .run(
                &tool("web_search"),
                &invocation("web_search"),
                &principal,
                &[],
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            result,
            JobResult::Ok(serde_json::json!({"content": [], "isError": false}))
        );
    }

    #[tokio::test]
    async fn an_uncanned_tool_name_is_a_loud_error_not_a_default_success() {
        let runner = FakeJobRunner::new(HashMap::new());
        let principal = PrincipalId(uuid::Uuid::new_v4());
        let err = runner
            .run(
                &tool("unmapped"),
                &invocation("unmapped"),
                &principal,
                &[],
                None,
                None,
            )
            .await
            .expect_err("no canned result should be a hard error, not a silent Ok");
        assert!(err.to_string().contains("unmapped"));
    }

    #[tokio::test]
    async fn timeout_and_error_are_distinct_even_when_error_carries_exit_code_zero() {
        // The regression this pins: M1 once collapsed "never started" and
        // "ran and failed" into the same observable state. A canned
        // `Timeout` and a canned `Error { exit_code: 0, .. }` must not
        // compare equal, and callers matching on the result must be able to
        // tell them apart.
        let mut canned = HashMap::new();
        canned.insert("slow".to_string(), JobResult::Timeout);
        canned.insert(
            "broken".to_string(),
            JobResult::Error {
                exit_code: 0,
                stderr_tail: String::new(),
            },
        );
        let runner = FakeJobRunner::new(canned);
        let principal = PrincipalId(uuid::Uuid::new_v4());
        let slow = runner
            .run(
                &tool("slow"),
                &invocation("slow"),
                &principal,
                &[],
                None,
                None,
            )
            .await
            .unwrap();
        let broken = runner
            .run(
                &tool("broken"),
                &invocation("broken"),
                &principal,
                &[],
                None,
                None,
            )
            .await
            .unwrap();
        assert_ne!(slow, broken);
        assert!(matches!(slow, JobResult::Timeout));
        assert!(matches!(broken, JobResult::Error { exit_code: 0, .. }));
    }

    #[test]
    fn job_runner_trait_object_is_send_and_sync() {
        // The concurrency model (opted-in `parallel_safe` calls of one model
        // reply run concurrently) depends on `run()`'s future never pinning a thread and
        // being safely awaited from wherever the turn loop fans out
        // parallel tool calls — both require the trait object itself to be
        // `Send + Sync`. A compile failure here is the check; there's
        // nothing to run at runtime.
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<std::sync::Arc<dyn JobRunner>>();
    }

    #[tokio::test]
    async fn records_the_attachments_it_was_given_even_when_empty() {
        let runner = FakeJobRunner::new(HashMap::from([(
            "web_search".to_string(),
            JobResult::Ok(serde_json::json!({"content": [], "isError": false})),
        )]));
        let principal = PrincipalId(uuid::Uuid::new_v4());
        runner
            .run(
                &tool("web_search"),
                &invocation("web_search"),
                &principal,
                &[],
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(runner.received_for("web_search"), vec![Vec::new()]);
    }

    #[tokio::test]
    async fn records_non_empty_attachments_exactly() {
        let runner = FakeJobRunner::new(HashMap::from([(
            "workspace_tool".to_string(),
            JobResult::Ok(serde_json::json!({"content": [], "isError": false})),
        )]));
        let principal = PrincipalId(uuid::Uuid::new_v4());
        let atts = vec![WorkspaceAttachment {
            sha256: "abc".to_string(),
            mime: "image/png".to_string(),
            bytes: vec![1, 2, 3],
        }];
        runner
            .run(
                &tool("workspace_tool"),
                &invocation("workspace_tool"),
                &principal,
                &atts,
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(runner.received_for("workspace_tool"), vec![atts]);
    }

    #[tokio::test]
    async fn records_the_delegation_per_call() {
        let mut canned = HashMap::new();
        canned.insert(
            "t".to_string(),
            JobResult::Ok(serde_json::json!({"content": [], "isError": false})),
        );
        let runner = FakeJobRunner::new(canned);
        let p = PrincipalId(uuid::Uuid::new_v4());
        runner
            .run(&tool("t"), &invocation("t"), &p, &[], Some("dtok"), None)
            .await
            .unwrap();
        runner
            .run(&tool("t"), &invocation("t"), &p, &[], None, None)
            .await
            .unwrap();
        assert_eq!(
            runner.delegations_for("t"),
            vec![Some("dtok".to_string()), None]
        );
    }

    #[tokio::test]
    async fn records_the_identity_per_call() {
        let mut canned = HashMap::new();
        canned.insert(
            "t".to_string(),
            JobResult::Ok(serde_json::json!({"content": [], "isError": false})),
        );
        let runner = FakeJobRunner::new(canned);
        let p = PrincipalId(uuid::Uuid::new_v4());
        runner
            .run(&tool("t"), &invocation("t"), &p, &[], None, Some("itok"))
            .await
            .unwrap();
        runner
            .run(&tool("t"), &invocation("t"), &p, &[], None, None)
            .await
            .unwrap();
        assert_eq!(
            runner.identities_for("t"),
            vec![Some("itok".to_string()), None]
        );
    }

    use crate::jobs::{BackgroundStart, BgObservation, DeleteOutcome, StartOutcome};
    use kubeclaw_store::task::TaskId;

    fn tid() -> TaskId {
        TaskId(uuid::Uuid::new_v4())
    }

    fn start_req(task: TaskId, name: &str) -> BackgroundStart {
        BackgroundStart {
            services: Default::default(),
            task,
            tool: tool(name),
            inv: invocation(name),
            principal: PrincipalId(uuid::Uuid::new_v4()),
            attachments: vec![],
            delegation: Some("d".into()),
            identity: None,
            deadline_seconds: 60,
            created_at: chrono::Utc::now(),
        }
    }

    /// A runner that implements ONLY `run`: the four background methods must be the trait defaults.
    struct Bare;
    #[async_trait::async_trait]
    impl JobRunner for Bare {
        async fn run(
            &self,
            _: &ToolManifestRow,
            _: &ToolInvocation,
            _: &PrincipalId,
            _: &[WorkspaceAttachment],
            _: Option<&str>,
            _: Option<&str>,
        ) -> anyhow::Result<JobResult> {
            Ok(JobResult::Timeout)
        }
    }

    #[tokio::test]
    async fn the_four_background_methods_default_to_a_loud_not_supported_error() {
        let b = Bare;
        let t = tid();
        for err in [
            b.start_background(&start_req(t, "x"))
                .await
                .map(|_| ())
                .unwrap_err(),
            b.observe_background(t).await.map(|_| ()).unwrap_err(),
            b.collect_background(t).await.map(|_| ()).unwrap_err(),
            b.delete_background(t).await.map(|_| ()).unwrap_err(),
        ] {
            assert_eq!(err.to_string(), crate::jobs::BACKGROUND_NOT_SUPPORTED);
            assert!(err
                .downcast_ref::<crate::jobs::BackgroundNotSupported>()
                .is_some());
        }
        // Positive control: `run` still works on the same runner (every existing implementor compiles unchanged).
        assert_eq!(
            b.run(
                &tool("x"),
                &invocation("x"),
                &PrincipalId(uuid::Uuid::nil()),
                &[],
                None,
                None
            )
            .await
            .unwrap(),
            JobResult::Timeout
        );
    }

    #[tokio::test]
    async fn the_fake_scripts_start_observe_collect_and_delete_and_records_every_call() {
        let f = FakeJobRunner::new(HashMap::new());
        let (a, b) = (tid(), tid());
        // Defaults.
        assert_eq!(
            f.start_background(&start_req(a, "slow")).await.unwrap(),
            StartOutcome::Fed
        );
        assert_eq!(
            f.observe_background(a).await.unwrap(),
            BgObservation::Running { fed: true }
        );
        assert!(f
            .collect_background(a)
            .await
            .unwrap_err()
            .to_string()
            .contains("no scripted collect"));
        assert_eq!(
            f.delete_background(a).await.unwrap(),
            DeleteOutcome::Deleted
        );
        // Scripts: the last element is sticky; an Err element is an Err.
        f.script_start(b, FakeStart::Failed(JobResult::Timeout));
        assert_eq!(
            f.start_background(&start_req(b, "slow")).await.unwrap(),
            StartOutcome::Failed(JobResult::Timeout)
        );
        f.script_start(b, FakeStart::Error("boom".into()));
        assert_eq!(
            f.start_background(&start_req(b, "slow"))
                .await
                .unwrap_err()
                .to_string(),
            "boom"
        );
        f.script_observations(
            b,
            vec![
                Ok(BgObservation::Missing),
                Err("api".into()),
                Ok(BgObservation::PodLost),
            ],
        );
        assert_eq!(
            f.observe_background(b).await.unwrap(),
            BgObservation::Missing
        );
        assert_eq!(
            f.observe_background(b).await.unwrap_err().to_string(),
            "api"
        );
        assert_eq!(
            f.observe_background(b).await.unwrap(),
            BgObservation::PodLost
        );
        assert_eq!(
            f.observe_background(b).await.unwrap(),
            BgObservation::PodLost,
            "sticky"
        );
        f.script_collect(b, vec![Ok(JobResult::Ok(serde_json::json!(1)))]);
        assert_eq!(
            f.collect_background(b).await.unwrap(),
            JobResult::Ok(serde_json::json!(1))
        );
        f.script_delete(
            b,
            vec![FakeDelete::Error("500".into()), FakeDelete::NotFound],
        );
        assert!(f.delete_background(b).await.is_err());
        assert_eq!(
            f.delete_background(b).await.unwrap(),
            DeleteOutcome::NotFound
        );
        // Recorders.
        let started = f.started();
        assert_eq!(started.len(), 3);
        assert_eq!(
            (
                started[0].task,
                started[0].tool.as_str(),
                started[0].delegation.as_deref(),
                started[0].deadline_seconds
            ),
            (a, "slow", Some("d"), 60)
        );
        assert_eq!(f.observed(b), 4);
        assert_eq!(f.collected(), vec![a, b]);
        assert_eq!(
            f.deleted(),
            vec![a, b, b],
            "one entry per call, failing ones included"
        );
    }

    #[tokio::test]
    async fn a_hanging_start_never_resolves() {
        let f = FakeJobRunner::new(HashMap::new());
        let t = tid();
        f.script_start(t, FakeStart::Hang);
        let r = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            f.start_background(&start_req(t, "slow")),
        )
        .await;
        assert!(
            r.is_err(),
            "Hang must stay pending (the start-bound tests rely on it)"
        );
        assert_eq!(f.started().len(), 1, "the call was still recorded");
    }

    #[tokio::test]
    async fn the_default_run_with_services_delegates_an_empty_grant_and_refuses_a_non_empty_one() {
        let b = Bare;
        let p = PrincipalId(uuid::Uuid::nil());
        assert_eq!(
            b.run_with_services(
                &tool("x"),
                &invocation("x"),
                &p,
                &[],
                None,
                None,
                &ServiceGrant::default()
            )
            .await
            .unwrap(),
            JobResult::Timeout,
            "an empty grant is exactly `run`"
        );
        let mut grant = ServiceGrant::default();
        grant.service_ids.push("crm".into());
        grant
            .envs
            .insert("KUBECLAW_SERVICE_CRM_URL".into(), "http://b/s/x".into());
        let err = b
            .run_with_services(&tool("x"), &invocation("x"), &p, &[], None, None, &grant)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("service"),
            "fail closed, never run without the credential: {err}"
        );
    }

    #[tokio::test]
    async fn the_fake_records_the_grant_per_call() {
        let mut canned = HashMap::new();
        canned.insert(
            "t".to_string(),
            JobResult::Ok(serde_json::json!({"content": [], "isError": false})),
        );
        let runner = FakeJobRunner::new(canned);
        let p = PrincipalId(uuid::Uuid::new_v4());
        let mut grant = ServiceGrant::default();
        grant.service_ids.push("crm".into());
        runner
            .run_with_services(&tool("t"), &invocation("t"), &p, &[], None, None, &grant)
            .await
            .unwrap();
        runner
            .run(&tool("t"), &invocation("t"), &p, &[], None, None)
            .await
            .unwrap();
        let grants = runner.service_grants();
        assert_eq!(grants.len(), 1, "only run_with_services records a grant");
        assert_eq!(grants[0].0, "t");
        assert_eq!(grants[0].1, grant);
    }

    fn vid(n: u128) -> uuid::Uuid {
        uuid::Uuid::from_u128(n << 80)
    }

    fn vspec(n: u128) -> VolumeSpec {
        VolumeSpec { pvc_name: crate::jobs::volume_pvc_name(vid(n)), volume_id: vid(n), class: "c".into(), size_mib: 64, storage_class: None }
    }

    #[tokio::test]
    async fn the_fake_pvcs_create_adopt_list_and_delete_with_the_same_guards_as_the_real_runner() {
        let f = FakeJobRunner::new(HashMap::new());
        assert!(f.volume_available());
        f.volume_create(&vspec(0xabc)).await.unwrap();
        f.volume_create(&vspec(0xabc)).await.unwrap();
        assert_eq!(f.volume_creates(), 1, "the second create adopted");
        let name = crate::jobs::volume_pvc_name(vid(0xabc));
        // A PVC of that name belonging to another volume is not adopted.
        let mut other = f.pvc(&name).unwrap();
        other.labels.insert(crate::jobs::VOLUME_ID_LABEL.into(), vid(0xdef).to_string());
        f.insert_pvc(&name, other);
        assert!(f.volume_create(&vspec(0xabc)).await.is_err());
        let mut mine = f.pvc(&name).unwrap();
        mine.labels.insert(crate::jobs::VOLUME_ID_LABEL.into(), vid(0xabc).to_string());
        f.insert_pvc(&name, mine.clone());
        let listed = f.volumes().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].volume_id, Some(vid(0xabc)));
        // Guards: foreign names, missing label, mismatched id.
        let plain = FakePvc { labels: Default::default(), ..mine.clone() };
        f.insert_pvc("postgres-data", plain.clone());
        f.insert_pvc("kc-vol-000000000001", plain.clone());
        let mut mism = mine.clone();
        mism.labels.insert(crate::jobs::VOLUME_ID_LABEL.into(), vid(0x2).to_string());
        f.insert_pvc("kc-vol-000000000003", mism);
        for bad in ["postgres-data", "kc-vol-000000000001", "kc-vol-000000000003"] {
            assert!(f.volume_delete(bad).await.is_err(), "{bad}");
            assert!(f.volume_exists(bad).await.unwrap());
        }
        f.set_volume_delete_fails(true);
        assert!(f.volume_delete(&name).await.is_err());
        f.set_volume_delete_fails(false);
        f.volume_delete(&name).await.unwrap();
        f.volume_delete(&name).await.unwrap();
        assert_eq!(f.volume_deletes(), [name.clone()]);
        assert!(!f.volume_exists(&name).await.unwrap());
        assert!(f.volume_claim_info("nope").await.unwrap().is_none());
        f.script_claim_info("shared", Some(ClaimInfo { access_modes: vec!["ReadOnlyMany".into()], labels: Default::default() }));
        assert_eq!(f.volume_claim_info("shared").await.unwrap().unwrap().access_modes, ["ReadOnlyMany"]);
    }

    #[tokio::test]
    async fn the_fake_barrier_waits_for_pods_and_times_out_while_they_remain() {
        let f = FakeJobRunner::new(HashMap::new());
        let id = vid(1);
        f.set_pods_with_volume_clearing(id, 1, 3);
        assert!(f.volume_release_barrier("j", &[id], std::time::Duration::from_secs(5)).await.unwrap());
        f.set_pods_with_volume(id, 2);
        assert!(!f.volume_release_barrier("j", &[id], std::time::Duration::from_millis(50)).await.unwrap());
        assert_eq!(f.volume_barriers().len(), 2);
        f.set_volume_available(false);
        assert!(!f.volume_available());
        f.set_volume_available(true);
        f.set_volume_delete_fails(true);
        assert!(!f.volume_release_barrier("j", &[vid(2)], std::time::Duration::from_millis(20)).await.unwrap(), "no Err");
    }

    #[tokio::test]
    async fn the_fake_barrier_waits_while_the_call_is_still_running() {
        let mut canned = HashMap::new();
        canned.insert("t".to_string(), JobResult::Ok(serde_json::json!({})));
        let f = Arc::new(FakeJobRunner::new(canned).with_hold("t", std::time::Duration::from_millis(300)));
        let mut inv = invocation("t");
        let id = vid(4);
        inv.mounts = vec![VolumeMount { claim: crate::jobs::volume_pvc_name(id), path: "/d".into(), read_only: false, volume_id: Some(id) }];
        inv.job_id = Some(vid(8));
        let f2 = f.clone();
        let run = tokio::spawn(async move { f2.run(&tool("t"), &inv, &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!f.volume_release_barrier("j", &[id], std::time::Duration::from_millis(50)).await.unwrap(), "the pod is still there");
        run.await.unwrap().unwrap();
        assert!(f.volume_release_barrier("j", &[id], std::time::Duration::from_secs(2)).await.unwrap());
    }

    #[tokio::test]
    async fn the_fake_refuses_duplicate_paths_and_a_managed_mount_without_a_job_id() {
        let mut canned = HashMap::new();
        canned.insert("t".to_string(), JobResult::Ok(serde_json::json!({})));
        let f = FakeJobRunner::new(canned);
        let m = |p: &str, n: u128| VolumeMount { claim: "c".into(), path: p.into(), read_only: false, volume_id: Some(vid(n)) };
        let mut inv = invocation("t");
        inv.mounts = vec![m("/a", 1), m("/a", 2)];
        inv.job_id = Some(vid(9));
        assert!(f.run(&tool("t"), &inv, &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await.is_err());
        inv.mounts = vec![m("/a", 1)];
        inv.job_id = None;
        let r = f.run(&tool("t"), &inv, &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await.unwrap();
        assert!(matches!(r, JobResult::Error { .. }));
        assert!(f.volume_jobs().is_empty());
    }

    #[tokio::test]
    async fn the_fake_records_mounts_and_the_pod_labels_of_a_call() {
        let mut canned = HashMap::new();
        canned.insert("t".to_string(), JobResult::Ok(serde_json::json!({})));
        let f = FakeJobRunner::new(canned);
        let mut inv = invocation("t");
        let m = VolumeMount { claim: "kc-vol-000000000001".into(), path: "/d".into(), read_only: false, volume_id: Some(vid(1)) };
        inv.mounts = vec![m.clone()];
        inv.job_id = Some(vid(9));
        f.run(&tool("t"), &inv, &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await.unwrap();
        let rec = f.volume_jobs();
        assert_eq!(rec.len(), 1);
        assert_eq!(rec[0].mounts, [m]);
        assert_eq!(rec[0].pod_labels["kubeclaw.io/volumes"], "true");
        assert_eq!(rec[0].job_name.as_deref(), Some(crate::jobs::k8s::tool_job_name("t", "turn-1", vid(9)).as_str()));
    }

    #[tokio::test]
    async fn the_fake_counts_warm_pods_that_mount_a_volume_until_they_are_gone() {
        let f = FakeJobRunner::new(HashMap::new());
        let id = vid(5);
        let s = crate::jobs::WarmPodSpec {
            pod_name: "kc-warm-a".into(),
            warm_id: vid(1),
            tool: tool("t"),
            lifetime: std::time::Duration::from_secs(60),
            work: crate::jobs::WorkSource::Pvc,
            mounts: vec![VolumeMount { claim: crate::jobs::volume_pvc_name(id), path: "/work".into(), read_only: false, volume_id: Some(id) }],
            // unscoped: warm pod spec fixture
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
            egress_admitted: None,
        };
        f.insert_warm_pod(s, WarmPhase::Running, chrono::Utc::now());
        assert_eq!(f.pods_with_volume(id).await.unwrap(), 1);
        assert_eq!(f.pods_with_volume(vid(6)).await.unwrap(), 0);
        f.set_warm_delete_leaves_pod(true);
        f.warm_delete("kc-warm-a").await.unwrap();
        assert_eq!(f.pods_with_volume(id).await.unwrap(), 1, "a deleting pod still counts");
        f.set_warm_delete_leaves_pod(false);
        f.warm_delete("kc-warm-a").await.unwrap();
        assert_eq!(f.pods_with_volume(id).await.unwrap(), 0);
    }

    /// The fake makes the Kubernetes runner's admission/spawn comparison on all three start paths.
    #[tokio::test]
    async fn the_fake_refuses_a_call_admitted_under_another_gate_on_every_start_path() {
        let f = FakeJobRunner::new(HashMap::new());
        let t = tool("t");
        f.set_egress_profiles(std::sync::Arc::new(
            crate::egress::EgressProfiles::parse(
                &serde_json::json!({"profiles": [{"name": "scan", "tools": [{"name": "t", "image": t.image}]}]}).to_string(),
            )
            .unwrap(),
        ));
        let stale = Some(crate::egress::EgressGate::Unbound);
        let mut inv = invocation("t");
        inv.egress_admitted = stale.clone();
        let r = f.run(&t, &inv, &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await.unwrap();
        assert!(matches!(&r, JobResult::Error { stderr_tail, .. } if stderr_tail.contains("changed while this call was being started")), "{r:?}");
        assert!(f.received().is_empty());
        let spec = crate::jobs::WarmPodSpec {
            pod_name: "kc-warm-x".into(),
            warm_id: vid(9),
            tool: t.clone(),
            lifetime: std::time::Duration::from_secs(60),
            work: crate::jobs::WorkSource::EmptyDir,
            mounts: vec![],
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
            egress_admitted: stale,
        };
        let e = f.warm_start(&spec).await.unwrap_err().to_string();
        assert!(e.contains("changed while this call was being started"), "{e}");
        assert_eq!(f.warm_starts(), 0);
        // The current gate passes.
        inv.egress_admitted = Some(crate::jobs::JobRunner::egress_gate(&f, &t));
        let r = f.run(&t, &inv, &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await;
        assert!(!format!("{r:?}").contains("changed while"), "{r:?}");
    }

    fn running_pod(f: &FakeJobRunner, name: &str) {
        let s = crate::jobs::WarmPodSpec {
            pod_name: name.into(),
            warm_id: vid(1),
            tool: tool("t"),
            lifetime: std::time::Duration::from_secs(60),
            work: crate::jobs::WorkSource::Pvc,
            mounts: vec![],
            // unscoped: warm pod spec fixture
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
            egress_admitted: None,
        };
        f.insert_warm_pod(s, WarmPhase::Running, chrono::Utc::now());
    }

    async fn out_op(f: &FakeJobRunner, spec: Vec<u8>) -> Vec<u8> {
        f.warm_out_op("p", spec, std::time::Duration::from_secs(5), crate::export::protocol::OUT_JSON_CAP).await.unwrap()
    }

    async fn out_read(f: &FakeJobRunner, l: &crate::export::protocol::Listed) -> (Vec<u8>, Result<(), WarmExecError>) {
        let (got, body, done) = out_read_all(f, l).await;
        body.expect("the body ended cleanly");
        (got, done)
    }

    /// The bytes, the body's own result and `done`.
    async fn out_read_all(f: &FakeJobRunner, l: &crate::export::protocol::Listed) -> (Vec<u8>, std::io::Result<usize>, Result<(), WarmExecError>) {
        use tokio::io::AsyncReadExt;
        let mut r = f.warm_out_read("p", crate::export::protocol::read_spec(l), std::time::Duration::from_secs(5)).await.unwrap();
        let mut got = Vec::new();
        let body = r.body.read_to_end(&mut got).await;
        (got, body, r.done.await)
    }

    #[tokio::test]
    async fn fake_out_ops_follow_the_scripted_tree() {
        use crate::export::protocol::*;
        let f = FakeJobRunner::new(HashMap::new());
        running_pod(&f, "p");
        f.put_out_file("p", "stale.txt", b"old".to_vec());
        f.script_exec_out(vec![("b/two.bin".into(), vec![2; 5]), ("a.txt".into(), b"one".to_vec())]);
        assert_eq!(parse_cleared(&out_op(&f, clear_spec()).await), Ok(1));
        assert!(f.out_files("p").is_empty());
        f.warm_exec("p", br#"{"v":1}"#.to_vec(), std::time::Duration::from_secs(5), 1 << 20).await.unwrap();
        let l = parse_listing(&out_op(&f, list_spec()).await).unwrap();
        assert_eq!(l.files.iter().map(|x| (x.path.as_str(), x.size)).collect::<Vec<_>>(), [("a.txt", 3), ("b/two.bin", 5)]);
        assert!(!l.more && l.refused.is_empty());
        let (got, done) = out_read(&f, &l.files[1]).await;
        assert_eq!(got, vec![2; 5]);
        done.unwrap();
        // A rewritten file is a different inode: the read is refused and a remove keeps it.
        let old = l.files[0].clone();
        f.put_out_file("p", "a.txt", b"rewritten".to_vec());
        let (got, body, done) = out_read_all(&f, &old).await;
        assert!(got.is_empty() && body.is_err() && matches!(done, Err(WarmExecError::Status(_))));
        assert_eq!(parse_removed(&out_op(&f, remove_spec(&old)).await), Ok(false));
        assert_eq!(parse_removed(&out_op(&f, remove_spec(&l.files[1])).await), Ok(true));
        assert_eq!(f.out_files("p").keys().collect::<Vec<_>>(), ["a.txt"]);
        let log: Vec<&str> = f.warm_call_log().iter().map(|(_, op)| *op).collect();
        assert_eq!(log, ["clear", "exec", "list", "read", "read", "remove", "remove"]);
        // A missing pod is a connection error.
        assert!(f.warm_out_op("nope", list_spec(), std::time::Duration::from_secs(5), 1024).await.is_err());
    }

    #[tokio::test]
    async fn fake_out_ops_honor_the_cap_and_scripted_failures() {
        use crate::export::protocol::*;
        let f = FakeJobRunner::new(HashMap::new());
        running_pod(&f, "p");
        f.put_out_file("p", "a.txt", b"x".to_vec());
        assert!(matches!(f.warm_out_op("p", list_spec(), std::time::Duration::from_secs(5), 10).await, Err(WarmExecError::OutputTooLarge)));
        for op in ["clear", "list", "remove"] {
            f.fail_next_out(op);
            let spec = match op {
                "clear" => clear_spec(),
                "list" => list_spec(),
                _ => remove_spec(&Listed { path: "a.txt".into(), size: 1, dev: 1, ino: 1, mtime_ns: 1 }),
            };
            assert!(f.warm_out_op("p", spec.clone(), std::time::Duration::from_secs(5), 1 << 20).await.is_err(), "{op}");
            assert!(f.warm_out_op("p", spec, std::time::Duration::from_secs(5), 1 << 20).await.is_ok(), "{op} fails once");
        }
        f.put_out_file("p", "a.txt", b"x".to_vec());
        f.fail_next_out("read");
        let l = parse_listing(&out_op(&f, list_spec()).await).unwrap();
        assert!(f.warm_out_read("p", read_spec(&l.files[0]), std::time::Duration::from_secs(5)).await.is_err());
        assert!(f.warm_out_read("p", read_spec(&l.files[0]), std::time::Duration::from_secs(5)).await.is_ok(), "fails once");
    }

    #[tokio::test]
    async fn fake_short_read_reports_a_status_error() {
        use crate::export::protocol::*;
        let f = FakeJobRunner::new(HashMap::new());
        running_pod(&f, "p");
        f.put_out_file("p", "a.bin", vec![9; 100]);
        let l = parse_listing(&out_op(&f, list_spec()).await).unwrap();
        f.short_next_read(40);
        let (got, body, done) = out_read_all(&f, &l.files[0]).await;
        assert_eq!(got.len(), 40);
        assert_eq!(body.unwrap_err().kind(), std::io::ErrorKind::UnexpectedEof);
        assert!(matches!(done, Err(WarmExecError::Status(_))));
        let (got, done) = out_read(&f, &l.files[0]).await;
        assert_eq!(got.len(), 100);
        done.unwrap();
    }

    #[tokio::test]
    async fn the_fake_read_waits_for_its_gate() {
        use crate::export::protocol::*;
        let f = std::sync::Arc::new(FakeJobRunner::new(HashMap::new()));
        running_pod(&f, "p");
        f.put_out_file("p", "a.bin", vec![1; 4]);
        let l = parse_listing(&out_op(&f, list_spec()).await).unwrap();
        let gate = Arc::new(Gate::new());
        f.out_read_gate(Some(gate.clone()));
        let f2 = f.clone();
        let spec = read_spec(&l.files[0]);
        let t = tokio::spawn(async move { f2.warm_out_read("p", spec, std::time::Duration::from_secs(5)).await.is_ok() });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!t.is_finished());
        gate.open();
        assert!(t.await.unwrap());
    }

    async fn one_file_fake() -> (FakeJobRunner, crate::export::protocol::Listed) {
        use crate::export::protocol::*;
        let f = FakeJobRunner::new(HashMap::new());
        running_pod(&f, "p");
        f.put_out_file("p", "a.bin", vec![9; 100]);
        let l = parse_listing(&out_op(&f, list_spec()).await).unwrap();
        (f, l.files[0].clone())
    }

    #[tokio::test]
    async fn the_fake_answers_in_band_errors_once() {
        use crate::export::protocol::*;
        let (f, l) = one_file_fake().await;
        f.error_next_out("clear", "clear_failed");
        assert_eq!(parse_cleared(&out_op(&f, clear_spec()).await), Err(OutError::ClearFailed));
        assert_eq!(f.out_files("p").len(), 1, "a refused clear removes nothing");
        f.error_next_out("list", "unsupported");
        assert_eq!(parse_listing(&out_op(&f, list_spec()).await), Err(OutError::Unsupported));
        f.error_next_out("list", "out_not_directory");
        assert_eq!(parse_listing(&out_op(&f, list_spec()).await), Err(OutError::NotDirectory));
        f.error_next_out("remove", "out_cross_mount");
        assert_eq!(parse_removed(&out_op(&f, remove_spec(&l)).await), Err(OutError::CrossMount));
        assert!(parse_listing(&out_op(&f, list_spec()).await).is_ok());
        assert_eq!(parse_cleared(&out_op(&f, clear_spec()).await), Ok(1));
    }

    #[tokio::test]
    async fn the_fake_lists_refused_entries_and_more() {
        use crate::export::protocol::*;
        let (f, _) = one_file_fake().await;
        f.put_out_refused("p", "link", "not_regular");
        f.put_out_refused("p", "a/b/c/d/e/f/g/h/i", "too_deep");
        f.set_out_more(true);
        let l = parse_listing(&out_op(&f, list_spec()).await).unwrap();
        assert_eq!(l.files.len(), 1);
        assert_eq!(l.refused, vec![("link".to_string(), Why::NotRegular), ("a/b/c/d/e/f/g/h/i".to_string(), Why::TooDeep)]);
        assert!(l.more);
        assert_eq!(parse_cleared(&out_op(&f, clear_spec()).await), Ok(3));
        f.set_out_more(false);
        let l = parse_listing(&out_op(&f, list_spec()).await).unwrap();
        assert!(l.files.is_empty() && l.refused.is_empty() && !l.more);
    }

    #[tokio::test]
    async fn the_fake_read_modes_all_fail_the_body_or_done() {
        let (f, l) = one_file_fake().await;
        // Too long: the body fails after exactly the size, done fails at once.
        f.long_next_read(5);
        let (got, body, done) = out_read_all(&f, &l).await;
        assert_eq!((got.len(), body.unwrap_err().kind()), (100, std::io::ErrorKind::InvalidData));
        assert!(matches!(done, Err(WarmExecError::Status(m)) if m.contains("longer")));
        // Too short with a successful status: only the body tells.
        f.short_next_read_exit_ok(10);
        let (got, body, done) = out_read_all(&f, &l).await;
        assert_eq!((got.len(), body.unwrap_err().kind()), (10, std::io::ErrorKind::UnexpectedEof));
        assert!(done.is_ok());
        // Identity mismatch: no byte, failed status.
        f.mismatch_next_read();
        let (got, body, done) = out_read_all(&f, &l).await;
        assert!(got.is_empty() && body.is_err() && matches!(done, Err(WarmExecError::Status(_))));
        // Every mode is for one read only.
        let (got, body, done) = out_read_all(&f, &l).await;
        assert!(got.len() == 100 && body.is_ok() && done.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_fake_read_times_out_mid_body() {
        use tokio::io::AsyncReadExt;
        use crate::export::protocol::*;
        let (f, l) = one_file_fake().await;
        f.stall_next_read(30);
        let mut r = f.warm_out_read("p", read_spec(&l), std::time::Duration::from_secs(600)).await.unwrap();
        let start = tokio::time::Instant::now();
        let mut got = Vec::new();
        let e = r.body.read_to_end(&mut got).await.unwrap_err();
        assert_eq!((got.len(), e.kind()), (30, std::io::ErrorKind::TimedOut));
        assert_eq!(start.elapsed(), OUT_READ_IDLE);
        // The exec never reported: done ends at the read's own deadline.
        assert!(matches!(r.done.await, Err(WarmExecError::Deadline)));
        assert_eq!(start.elapsed(), std::time::Duration::from_secs(600));
    }
}
