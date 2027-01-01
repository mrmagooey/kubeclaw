//! `JobRunner`: mints a capability token naming exactly the credentials a
//! tool manifest declares, runs the tool as a Kubernetes `Job`, and turns
//! whatever came back into a `JobResult` the turn loop can hand to the
//! model. `k8s.rs` is the real implementation; `fake.rs` is what
//! integration tests use instead of a live cluster.

use std::collections::BTreeMap;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use kubeclaw_broker::token::SvcDescriptor;
use kubeclaw_broker::{Catalog, CredentialId, Destination};
use kubeclaw_store::task::TaskId;
use kubeclaw_store::PrincipalId;
use serde::{Deserialize, Serialize};

/// Env names the coordinator reserves on a tool Job (spec §3.9): the delegation token under
/// its two names, the embeddings and chat gateway URLs and the attachments gateway URL. A resolved `base_url_envs` naming one
/// is refused at run time and, for `uses.llm`/`uses.embeddings`/`uses.chat`/`uses.attachments` tools, at registration.
/// The two fixed `stderr_tail` texts of a sandbox Job the runner itself refused (its second lock); `turn::sandbox::result_outcome` counts
/// them as `refused`. The readiness text is the one the turn layer's first lock also uses (`the sandbox network policy is missing`).
pub const SANDBOX_REFUSED: &str = "the sandbox call was refused";
pub const SANDBOX_POLICY_MISSING: &str = "the sandbox network policy is missing";

pub const RESERVED_DELEGATION_ENVS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "KUBECLAW_DELEGATION_TOKEN",
    "KUBECLAW_EMBEDDINGS_BASE_URL",
    "KUBECLAW_CHAT_BASE_URL",
    "KUBECLAW_GATEWAY_URL",
];

pub mod disabled;
pub mod exec_template;
pub mod fake;
pub mod k8s;

pub use disabled::DisabledJobRunner;
pub use fake::FakeJobRunner;
pub use k8s::K8sJobRunner;

/// Mirrors the `tool_manifest` row (`crates/store/migrations/0003_registry.sql`)
/// and the shape it's validated against (`crates/proto/schemas/manifest-tool.schema.json`).
/// Field names and types must stay in lockstep with both — `credentials` in
/// particular is what `credential_ids` below turns into the exact token
/// scope, so a drift here silently widens or narrows what a tool can spend.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolManifestRow {
    pub name: String,
    pub image: String,
    pub description: String,
    pub args_json_schema: serde_json::Value,
    pub credentials: Vec<String>,
    pub resources: serde_json::Value,
    pub timeout_seconds: i32,
    pub needs_workspace: bool,
    #[serde(default)]
    pub uses: kubeclaw_store::registry::Uses,
    #[serde(default)]
    pub identity_claims: Option<kubeclaw_store::registry::IdentityClaimsDecl>,
    /// `tool_manifest.background_deadline_seconds` (G5c): `Some` = this tool ALWAYS runs as a detached background
    /// Job; the value is the manifest's requested lifetime (the operator ceiling is applied at start).
    #[serde(default)]
    pub background_deadline_seconds: Option<i32>,
    /// `tool_manifest.background_reporting` (docs/specs/2026-10-30-v2-task-progress-and-output.md 4.1): the Job gets a task-mode
    /// delegation and `KUBECLAW_GATEWAY_URL` even with an empty `uses`, so it can post progress notes and spill a large output. Only
    /// meaningful together with `background_deadline_seconds` (the table CHECK).
    #[serde(default)]
    pub background_reporting: bool,
    /// `tool_manifest.user_services` (spec 5.1): the tool picks one of the caller's own services (or a template it does not
    /// already name) through its `service` argument.
    #[serde(default)]
    pub user_services: bool,
    /// `tool_manifest.requires_approval` (docs/specs/2026-10-22-v2-tool-approval.md 3.1): every call is held for the
    /// user's /approve.
    #[serde(default)]
    pub requires_approval: bool,
    /// `tool_manifest.parallel_safe` (docs/specs/2026-11-08-v2-parallel-tool-calls.md 4.1): the operator vouches that concurrent calls
    /// of this tool are safe. Read only by `VisibleTool::parallel_eligible`; ignored for a background or approval-gated tool.
    #[serde(default)]
    pub parallel_safe: bool,
    /// `tool_manifest.scratch_mib` (docs/specs/2026-10-25-v2-tool-scratch.md): MiB of writable `/tmp`; `None` = 256. The
    /// operator ceiling is applied when the Job spec is built.
    #[serde(default)]
    pub scratch_mib: Option<i32>,
    /// `tool_manifest.run_as_*` (docs/specs/2026-10-27-v2-tool-pod-small.md M1): the non-root ids the Job runs as;
    /// `None` = 65532:65532.
    #[serde(default)]
    pub run_as: Option<kubeclaw_store::registry::RunAs>,
    /// `tool_manifest.shm_mib` (same spec): MiB of memory-backed `/dev/shm`; `None` = no volume. The operator ceiling is
    /// applied when the Job spec is built.
    #[serde(default)]
    pub shm_mib: Option<i32>,
    /// `tool_manifest.exec` (docs/specs/2026-11-26-v2-exec-templates.md E2): the stored command template, raw. `Some` = an exec tool,
    /// never a wrapper: `exec_template::validate` parses it where it is used, and a malformed stored value refuses the call instead
    /// of falling back to the wrapper path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exec: Option<serde_json::Value>,
    /// docs/specs/2026-11-26-v2-sandbox-exec.md: `Some` = the in-memory synthetic row of a sandbox call (never stored). A
    /// sandbox Job is an exec Job (`exec` is also set) plus the sandbox behaviour in `jobs/k8s/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<SandboxJob>,
    /// `tool_manifest.volumes` (docs/specs/2026-11-26-v2-managed-volumes.md V4): the managed volumes this tool mounts. Read by the turn
    /// layer (`turn::volume`), which resolves them to `ToolInvocation::mounts`; the runner itself never looks at it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<kubeclaw_store::volume::VolumeDecl>,
    /// `tool_manifest.network` (docs/specs/2026-10-26-v2-egress-profiles.md, amendment 2027-01-01): `Some(Profile)` = the tool needs an
    /// operator egress profile binding and is refused without one. Read only through `k8s::egress::requires_profile`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<kubeclaw_store::registry::ToolNetwork>,
}

/// The network mode of a sandbox Job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxNetwork {
    None,
    Broker,
    Profile,
}

impl SandboxNetwork {
    /// The `kubeclaw.io/sandbox` label value.
    pub fn as_str(self) -> &'static str {
        match self {
            SandboxNetwork::None => "none",
            SandboxNetwork::Broker => "broker",
            SandboxNetwork::Profile => "profile",
        }
    }
}

/// What the runner needs to know about a sandbox call beyond the exec row. The row's `name` is the label-safe
/// `sandbox-<name>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxJob {
    /// The sandbox's registered name.
    pub name: String,
    /// Which network posture the pod gets: `none` (denied by the base NetworkPolicy, no token or gateway), `broker` (through
    /// the egress broker with a token) or `profile` (an operator egress profile bound to `egress_name`).
    pub network: SandboxNetwork,
    /// `sandbox:<name>`: the name `egress_for`/`egress_gate` resolve against (never a tool name).
    pub egress_name: String,
    /// The pod's `runtimeClassName` (e.g. a gVisor class); `None` leaves the cluster default.
    pub runtime_class: Option<String>,
    /// MiB of the `/work` emptyDir. Must be at least 1 (`check_sandbox_row`); the runner clamps it to the operator scratch
    /// ceiling (`KUBECLAW_TOOL_SCRATCH_MAX_MIB`) when building the Job.
    pub work_mib: u32,
}

/// Where a warm pod's `/work` volume comes from. A per-call sandbox's `/work` volume comes from `ToolInvocation::mounts` (a mount at
/// `/work`); a warm pod's comes from `WarmPodSpec::mounts` the same way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkSource {
    /// A disk-backed emptyDir sized by the sandbox's `work_mib` (clamped to the operator scratch ceiling).
    EmptyDir,
    /// `/work` is a managed volume: the pod carries a mount at `/work` in `WarmPodSpec::mounts` (and only then).
    Pvc,
}

/// What `JobRunner::warm_start` builds one warm sandbox pod from.
#[derive(Debug, Clone)]
pub struct WarmPodSpec {
    pub pod_name: String,
    /// The `warm_sandbox` row id; carried on the pod as `kubeclaw.io/warm-id`.
    pub warm_id: uuid::Uuid,
    /// The synthetic sandbox row, built as for a per-call sandbox.
    pub tool: ToolManifestRow,
    /// The pod's `activeDeadlineSeconds`.
    pub lifetime: std::time::Duration,
    pub work: WorkSource,
    /// The PVCs the pod mounts, as for a per-call Job (`ToolInvocation::mounts`): managed volumes are labelled on the pod
    /// (`kubeclaw.io/volumes`, `kubeclaw.io/volume-id-<n>`), deployment claims are read-only. A mount at `/work` replaces the emptyDir.
    pub mounts: Vec<VolumeMount>,
    /// Whose behalf the pod starts on: a task-scoped warm pod of a scoped run carries the root's task-scope label and runs under its
    /// network policy (docs/specs/2026-12-24-v2-task-target-scope.md); every other pod is `Unscoped`.
    pub scope: kubeclaw_broker::ScopeClaim,
    /// As `ToolInvocation::egress_admitted`: the gate the call that starts this pod was admitted under; `None` = no comparison.
    pub egress_admitted: Option<crate::egress::EgressGate>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarmPhase {
    Pending,
    Running,
    Succeeded,
    Failed,
    /// Any other phase, and a pod whose status carries no phase yet.
    Unknown,
}

/// One warm pod as listed by its label selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WarmPod {
    pub name: String,
    /// `None` when the label is missing or not a UUID.
    pub warm_id: Option<uuid::Uuid>,
    pub created: DateTime<Utc>,
    pub phase: WarmPhase,
    /// A deletion timestamp is set.
    pub deleting: bool,
}

/// Why a `pods/exec` call failed. All of them are the same `the sandbox connection failed` to the model; the variants
/// are for logs and tests.
#[derive(Debug)]
pub enum WarmExecError {
    Connection(anyhow::Error),
    OutputTooLarge,
    Deadline,
    Status(String),
}

impl std::fmt::Display for WarmExecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WarmExecError::Connection(e) => write!(f, "exec connection failed: {e:#}"),
            WarmExecError::OutputTooLarge => write!(f, "exec output exceeded the cap"),
            WarmExecError::Deadline => write!(f, "exec deadline exceeded"),
            WarmExecError::Status(s) => write!(f, "exec ended with a non-success status: {s}"),
        }
    }
}

impl std::error::Error for WarmExecError {}

/// A raw byte stream from `kubeclaw-exec out` (a `read`). `body` is the file's bytes and `done` resolves when the exec finished.
/// A read is good only when `body` yielded exactly the declared size and then ended cleanly, and `done` is `Ok`: the body yields
/// an error for a stream shorter than the size (`UnexpectedEof`), for one longer (`InvalidData`, and then `done` fails at once),
/// for no byte within the idle limit and for the overall deadline (`TimedOut`). Read `body` to its end, then await `done`.
/// Dropping both ends the exec.
pub struct OutRead {
    pub body: std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>,
    pub done: futures::future::BoxFuture<'static, Result<(), WarmExecError>>,
}

pub(crate) const WARM_NOT_AVAILABLE: &str = "warm sandboxes are not available";
pub(crate) const TASK_POLICIES_NOT_AVAILABLE: &str = "per-task network policies are not available";
pub(crate) const TOOL_JOBS_NOT_AVAILABLE: &str = "listing tool jobs is not available";

/// Where a tool Job stands, as the namespace shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolJobPhase {
    /// Created and not finished or being deleted.
    Active,
    /// `Complete`, `Failed` or `DeadlineExceeded`.
    Finished,
    /// Carries a deletion timestamp.
    Deleting,
}

/// One foreground or background tool Job found in the namespace, by the id its pod template carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolJobState {
    pub job_id: uuid::Uuid,
    pub state: ToolJobPhase,
}

/// The tool Jobs in the namespace. `complete` is false when the list was cut short, so a Job missing from it proves nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolJobList {
    pub complete: bool,
    pub jobs: Vec<ToolJobState>,
}

/// Which of a root's two policies an object is (`kubeclaw.io/task-scope-policy`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskPolicyKind {
    Egress,
    Dns,
    Unknown,
}

/// One per-task NetworkPolicy as the namespace holds it. `root` is `None` when the task-scope label is not a uuid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskPolicy {
    pub name: String,
    pub root: Option<uuid::Uuid>,
    pub kind: TaskPolicyKind,
    pub hash: Option<String>,
}
/// The pod label selector of warm sandbox pods.
pub const WARM_POD_SELECTOR: &str = "kubeclaw.io/source=sandbox,kubeclaw.io/warm=true";

/// The JSON piped to the tool's stdin — same shape as
/// `crates/proto/schemas/tool-invocation.schema.json`, which
/// `reference/tool-http-get` and `conformance/tool` already speak against.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolInvocation {
    pub tool: String,
    pub arguments: serde_json::Value,
    pub turn_id: String,
    pub workspace: String,
    /// A command-template tool's executor spec (docs/specs/2026-11-26-v2-exec-templates.md E9). When `Some`, THIS document is fed
    /// to the tool container's stdin instead of the invocation. Never serialized, so a wrapper tool's document is byte-identical.
    #[serde(skip)]
    pub exec_spec: Option<serde_json::Value>,
    /// V12: the PVCs this call's Job mounts, appended after every other volume (`vol-<n>`). Per-call input threaded through the
    /// invocation so `run`/`run_with_services` keep their signatures. Never serialized, so the tool's stdin is unchanged.
    #[serde(skip)]
    pub mounts: Vec<VolumeMount>,
    /// V7: the id the Job is created with (its name is `k8s::tool_job_name(tool, turn_id, job_id)`). A caller that mounts managed
    /// volumes MUST set it, to a fresh `Uuid::new_v4()` per call, never reused (a reused id would collide with, and the runner
    /// would refuse to touch, an earlier call's Job), so it can name the Job to `JobRunner::volume_release_barrier` without
    /// waiting for the call to return. A managed mount without it is refused before anything is created; `None` for every other
    /// call lets the runner draw a random one. Never serialized.
    #[serde(skip)]
    pub job_id: Option<uuid::Uuid>,
    /// docs/specs/2026-12-24-v2-task-target-scope.md/6.3: the task's target scope for this call, read once per call by the turn
    /// layer. Selects the scoped token types at the mints of the Job. Never serialized, so the tool's stdin is unchanged; a decoded
    /// invocation is `Unscoped` (the one place a deserialiser names it, `unscoped_claim`).
    #[serde(skip, default = "unscoped_claim")]
    pub scope: kubeclaw_broker::ScopeClaim,
    /// The egress gate the turn layer admitted this call under (approval decided on it). The runner resolves the profile again at
    /// spawn and refuses the call, before anything is created, when the two differ (a reload in between). `None` (a test, an
    /// invocation not built by the turn layer) = no comparison. Never serialized.
    #[serde(skip)]
    pub egress_admitted: Option<crate::egress::EgressGate>,
}

/// The decoder default of `ToolInvocation::scope`: an invocation read from JSON never carries a scope.
fn unscoped_claim() -> kubeclaw_broker::ScopeClaim {
    kubeclaw_broker::ScopeClaim::Unscoped
}

/// V12: one PVC mounted into a tool Job. `volume_id` is `Some` for a managed (leased) volume, `None` for a deployment claim
/// (an operator's PVC, mounted read-only and never labelled or leased).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeMount {
    pub claim: String,
    pub path: String,
    pub read_only: bool,
    pub volume_id: Option<uuid::Uuid>,
}

/// V6: what `JobRunner::volume_create` builds a PVC from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeSpec {
    /// `kc-vol-<12 hex of volume_id>`.
    pub pvc_name: String,
    pub volume_id: uuid::Uuid,
    pub class: String,
    pub size_mib: u32,
    /// `None` = the cluster default storage class.
    pub storage_class: Option<String>,
}

/// V3: what deployment-class registration reads of an operator's PVC.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClaimInfo {
    pub access_modes: Vec<String>,
    pub labels: BTreeMap<String, String>,
}

/// One PVC carrying the `kubeclaw.io/volume=true` label, as listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedPvc {
    pub name: String,
    /// `None` when the `kubeclaw.io/volume-id` label is missing or not a UUID.
    pub volume_id: Option<uuid::Uuid>,
    pub created: DateTime<Utc>,
    /// The PVC has ownerReferences (it is not ownerless: never ours to sweep).
    pub owned: bool,
    /// A deletion timestamp is set.
    pub deleting: bool,
    /// The `kubeclaw.io/volume-class` label (the class the PVC was created for), when present.
    pub class: Option<String>,
    /// The storage request (`spec.resources.requests.storage`, e.g. `512Mi`), when present.
    pub size: Option<String>,
}

pub(crate) const VOLUMES_NOT_AVAILABLE: &str = "managed volumes are not available";
pub const VOLUME_LABEL: &str = "kubeclaw.io/volume";
pub const VOLUME_ID_LABEL: &str = "kubeclaw.io/volume-id";
pub const VOLUME_CLASS_LABEL: &str = "kubeclaw.io/volume-class";
/// The pod label every Job pod with a managed mount carries (`"true"`), beside `kubeclaw.io/volume-id-<n>: <uuid>` per mount.
pub const VOLUMES_POD_LABEL: &str = "kubeclaw.io/volumes";
/// The prefix of the per-mount pod labels `kubeclaw.io/volume-id-<n>`.
pub const VOLUME_ID_POD_LABEL_PREFIX: &str = "kubeclaw.io/volume-id-";

/// V12: `kc-vol-<12 lowercase hex>`; the only PVC names the coordinator creates and deletes.
pub fn volume_pvc_name(id: uuid::Uuid) -> String {
    format!("kc-vol-{}", &id.simple().to_string()[..12])
}

/// V11/V12: true for exactly `kc-vol-` followed by 12 lowercase hex digits.
pub fn is_managed_pvc_name(name: &str) -> bool {
    name.strip_prefix("kc-vol-")
        .is_some_and(|h| h.len() == 12 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

/// The pod labels a Job with these mounts carries (empty without a managed mount): `kubeclaw.io/volumes=true` and, per
/// managed mount `n` (its index in `mounts`), `kubeclaw.io/volume-id-<n>: <uuid>`.
pub fn mount_pod_labels(mounts: &[VolumeMount]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (n, m) in mounts.iter().enumerate() {
        if let Some(id) = m.volume_id {
            out.insert(format!("{VOLUME_ID_POD_LABEL_PREFIX}{n}"), id.to_string());
        }
    }
    if !out.is_empty() {
        out.insert(VOLUMES_POD_LABEL.to_string(), "true".to_string());
    }
    out
}

/// The delete guard of V11/V12 on an already-read PVC: the name is `kc-vol-<12 hex>`, labelled `kubeclaw.io/volume=true`, and
/// its volume-id label (a UUID) starts with the name's suffix.
pub(crate) fn check_managed_pvc(name: &str, labels: &BTreeMap<String, String>) -> anyhow::Result<()> {
    anyhow::ensure!(is_managed_pvc_name(name), "refusing to delete '{name}': not a managed volume name");
    anyhow::ensure!(
        labels.get(VOLUME_LABEL).map(String::as_str) == Some("true"),
        "refusing to delete '{name}': it is not labelled {VOLUME_LABEL}=true"
    );
    let id = labels
        .get(VOLUME_ID_LABEL)
        .and_then(|v| uuid::Uuid::parse_str(v).ok())
        .ok_or_else(|| anyhow::anyhow!("refusing to delete '{name}': no valid {VOLUME_ID_LABEL} label"))?;
    anyhow::ensure!(volume_pvc_name(id) == name, "refusing to delete '{name}': its {VOLUME_ID_LABEL} label does not match its name");
    Ok(())
}

/// One owned attachment, decoded and ready to push into the tool Job's
/// workspace (spec A3/A4) -- `sha256`/`mime` are the stored blob's own
/// values (never a channel's claim), `bytes` are the raw, already
/// base64-decoded file content. Never serialized to the tool's OWN
/// stdin (`ToolInvocation` stays byte-for-byte unchanged, A4) -- this
/// only ever reaches `workspace_frame::encode_frames` inside
/// `K8sJobRunner`.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkspaceAttachment {
    pub sha256: String,
    pub mime: String,
    pub bytes: Vec<u8>,
}

/// The main tool container's own name -- previously an inline literal
/// in `build_job_spec`'s JSON and nowhere else; named now because
/// Task 3's explicit `attach_and_feed_stdin` call needs to pass it
/// alongside the new init-container name below, and two independent
/// literals for "tool" would be a silent-drift risk the init
/// container's name doesn't have (A11).
pub(crate) const TOOL_CONTAINER_NAME: &str = "tool";

/// A5's exact init-container name.
pub(crate) const WORKSPACE_INIT_CONTAINER_NAME: &str = "kubeclaw-workspace-init";
/// The init container that copies the command-template executor into the pod (E1); first in `initContainers`.
pub(crate) const EXEC_INSTALL_CONTAINER_NAME: &str = "kubeclaw-exec-install";

/// `Timeout` and `Error` are deliberately separate variants, not
/// `Error { exit_code: Option<i32>, .. }` with `None` meaning "never
/// started". M1 shipped that collapse once already — a Job that ran, failed,
/// and exited non-zero, and a Job that never got scheduled at all, both
/// became indistinguishable "it didn't work" states to whatever consumed
/// the result, which is precisely the ambiguity this enum exists to rule
/// out at the type level: a `match` that doesn't handle `Timeout`
/// separately from `Error` fails to compile, it doesn't just fail to fire.
#[derive(Debug, Clone, PartialEq)]
pub enum JobResult {
    Ok(serde_json::Value),
    Error { exit_code: i32, stderr_tail: String },
    Timeout,
}

/// The container `reason` that means the kubelet killed it for exceeding its memory limit (architecture spec §7.2).
pub const OOM_KILLED_REASON: &str = "OOMKilled";
/// A `JobResult::Error` tail starting with one of these two is a resource-limit kill (`tool_resource_limit`). Typed tool
/// failures classify by these named constants, never by literals; a drift test builds each text through its producer.
pub const KILLED_OOM_PREFIX: &str = "killed: OOMKilled";
pub const KILLED_EVICTED_PREFIX: &str = "killed: evicted";
/// Fixed `JobResult::Error` tails of platform failures (the tool never ran, or its output was unusable).
pub const WORKSPACE_NOT_PREPARED: &str = "the tool's workspace could not be prepared";
pub const TOOL_OUTPUT_NOT_UTF8: &str = "tool output was not valid UTF-8";
/// A `JobResult::Error` tail starting with this is the executor install init container failing (E1): the platform, not the tool.
pub const EXEC_NOT_INSTALLED_PREFIX: &str = "the command-template executor could not be installed";

/// The error every defaulted background method returns (spec §7.1, SD3): a runner that only implements `run` must
/// fail a background request loudly, never succeed vacuously.
pub const BACKGROUND_NOT_SUPPORTED: &str = "background jobs are not supported by this runner";

/// The typed form of [`BACKGROUND_NOT_SUPPORTED`]: `err.downcast_ref::<BackgroundNotSupported>()` tells a runner that
/// cannot run background Jobs from a real infrastructure failure without comparing strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackgroundNotSupported;

impl std::fmt::Display for BackgroundNotSupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(BACKGROUND_NOT_SUPPORTED)
    }
}

impl std::error::Error for BackgroundNotSupported {}

/// Everything `start_background` needs (spec §7.1). Deliberately no `Debug`: it holds tokens and attachment bytes.
pub struct BackgroundStart {
    pub task: TaskId,
    pub tool: ToolManifestRow,
    pub inv: ToolInvocation,
    pub principal: PrincipalId,
    pub attachments: Vec<WorkspaceAttachment>,
    pub delegation: Option<String>,
    pub identity: Option<String>,
    pub deadline_seconds: u64,
    pub created_at: DateTime<Utc>,
    /// What dispatch resolved for the services this tool uses (spec 5.1).
    pub services: ServiceGrant,
}

/// What one dispatch resolved for the services a tool uses (spec 5.1). `descriptors` are signed into the Job's broker token;
/// `service_ids` are the manifest `credentials` entries those descriptors replace (they are NOT catalog ids and must not be
/// resolved or minted as such); `envs` tell the tool where each service is (`<broker origin>/s/<uuid>`); `per_user_names` names the
/// per-user (user-keyed) ones for the `secret_missing` / `binding_mismatch` hint. Holds no secret value.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ServiceGrant {
    pub descriptors: Vec<SvcDescriptor>,
    pub service_ids: Vec<String>,
    pub envs: BTreeMap<String, String>,
    pub per_user_names: Vec<String>,
}

/// The checks every runner makes on a sandbox row before spawning. A sandbox is an exec Job with no workspace; a
/// `network: none` sandbox carries no credentials, delegation, identity, services or gateway access at all. The turn layer builds
/// such rows empty, so this is the runner's own enforcement, not a convention.
pub(crate) fn check_sandbox_row(tool: &ToolManifestRow, services: &ServiceGrant) -> anyhow::Result<()> {
    let Some(sb) = &tool.sandbox else { return Ok(()) };
    if tool.name != format!("sandbox-{}", sb.name) {
        anyhow::bail!("sandbox '{}' is carried by a row named '{}', not 'sandbox-{}'", sb.name, tool.name, sb.name);
    }
    if sb.egress_name != format!("sandbox:{}", sb.name) {
        anyhow::bail!("sandbox '{}' has egress name '{}', not 'sandbox:{}'", sb.name, sb.egress_name, sb.name);
    }
    if sb.work_mib < 1 {
        anyhow::bail!("sandbox '{}' has a work volume of 0 MiB; it must be at least 1", sb.name);
    }
    if tool.exec.is_none() {
        anyhow::bail!("sandbox '{}' has no executor marker (exec); a sandbox row is always an exec row", sb.name);
    }
    if tool.needs_workspace {
        anyhow::bail!("sandbox '{}' asks for a workspace; sandbox rows never have one", sb.name);
    }
    if sb.network == SandboxNetwork::None {
        let offending = [
            (!tool.credentials.is_empty(), "credentials"),
            (tool.uses != Default::default(), "uses"),
            (tool.user_services, "user_services"),
            (tool.background_reporting, "background_reporting"),
            (!services.is_empty() || !services.per_user_names.is_empty(), "services"),
            (tool.identity_claims.is_some(), "identity_claims"),
        ];
        if let Some((_, what)) = offending.iter().find(|(bad, _)| *bad) {
            anyhow::bail!("sandbox '{}' has network: none but declares {what}; a none sandbox has no token or gateway access", sb.name);
        }
    }
    Ok(())
}

impl ServiceGrant {
    pub fn is_empty(&self) -> bool {
        self.descriptors.is_empty() && self.service_ids.is_empty() && self.envs.is_empty()
    }
}

/// How `start_background` ended without an infrastructure error: the invocation was fed, or the start failed with
/// the opaque `tool_job_failed` / `workspace_failed` result.
#[derive(Debug, Clone, PartialEq)]
pub enum StartOutcome {
    Fed,
    Failed(JobResult),
}

/// One inspection of a background Job (spec §7.1, §9.2). `fed` says whether the invocation was ever delivered
/// (the Job's fed marker): a `Finished` that was never fed produced a result without input and must never be
/// collected (SD9, plan note P1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BgObservation {
    Missing,
    Terminating,
    Pending {
        fed: bool,
    },
    Running {
        fed: bool,
    },
    Finished {
        exit_code: i32,
        reason: Option<String>,
        fed: bool,
    },
    DeadlineExceeded,
    PodLost,
}

/// `delete_background`: a 404 is `NotFound`, not an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteOutcome {
    Deleted,
    NotFound,
}

/// The answer of a network-policy check: a definitive "missing" (404) is not the same as a check that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkState {
    Ready,
    /// The deny policy definitively does not exist.
    Missing,
    /// The check failed (timeout, API error): nothing is known.
    Unknown,
}

#[async_trait]
pub trait JobRunner: Send + Sync {
    /// Whether the base `kubeclaw-sandbox-deny` NetworkPolicy exists, so a `network: none` sandbox may run. Defaulted to
    /// `false` (fail closed) for any runner that does not implement it.
    async fn sandbox_network_ready(&self) -> bool {
        false
    }

    /// Like `sandbox_network_ready`, but tells "policy missing" from "check failed". Per-call dispatch still fails closed on anything
    /// but `Ready`; the warm sweep only stops pods on `Missing`.
    async fn sandbox_network_state(&self) -> NetworkState {
        if self.sandbox_network_ready().await {
            NetworkState::Ready
        } else {
            NetworkState::Missing
        }
    }

    /// Create the warm pod (no wait; bounded by a 10 s timeout). A 403 from the API server (the `warm-sandboxes`
    /// component is not installed) is an `anyhow` chain for which `k8s::warm_forbidden` is true: the turn layer maps it
    /// to "warm sandboxes are not enabled on this install".
    async fn warm_start(&self, _spec: &WarmPodSpec) -> anyhow::Result<()> {
        anyhow::bail!(WARM_NOT_AVAILABLE)
    }
    /// Wait until the pod is `Running`; an error on `Failed`/`Succeeded`, a pod being deleted or missing, 4 consecutive
    /// API errors, or when `timeout` elapses.
    async fn warm_wait_running(&self, _pod: &str, _timeout: std::time::Duration) -> anyhow::Result<()> {
        anyhow::bail!(WARM_NOT_AVAILABLE)
    }
    /// Run `/.kubeclaw/exec` in the pod with `spec` on stdin and return its stdout (at most `cap` bytes).
    async fn warm_exec(
        &self,
        _pod: &str,
        _spec: Vec<u8>,
        _deadline: std::time::Duration,
        _cap: usize,
    ) -> Result<Vec<u8>, WarmExecError> {
        Err(WarmExecError::Connection(anyhow::anyhow!(WARM_NOT_AVAILABLE)))
    }
    /// Run `/.kubeclaw/exec out` in the pod with `spec` (one of the JSON operations of `export::protocol`) on stdin and return its
    /// stdout (at most `cap` bytes).
    async fn warm_out_op(
        &self,
        _pod: &str,
        _spec: Vec<u8>,
        _deadline: std::time::Duration,
        _cap: usize,
    ) -> Result<Vec<u8>, WarmExecError> {
        Err(WarmExecError::Connection(anyhow::anyhow!(WARM_NOT_AVAILABLE)))
    }
    /// Run the `read` operation of `/.kubeclaw/exec out` in the pod and return its raw stdout as a stream (the [`OutRead`] contract).
    /// A read is good only when the body yields exactly the declared size and then ends, and `done` is `Ok`. The body fails with
    /// `InvalidData` on the first byte past the size (and `done` fails at once), `UnexpectedEof` when it ends short, and `TimedOut`
    /// after `OUT_READ_IDLE` without a byte or at `deadline`, when the whole exec ends. Nothing is buffered.
    async fn warm_out_read(
        &self,
        _pod: &str,
        _spec: Vec<u8>,
        _deadline: std::time::Duration,
    ) -> Result<OutRead, WarmExecError> {
        Err(WarmExecError::Connection(anyhow::anyhow!(WARM_NOT_AVAILABLE)))
    }
    /// Delete the pod with a 5 s grace period; a 404 is `Ok`.
    async fn warm_delete(&self, _pod: &str) -> anyhow::Result<()> {
        anyhow::bail!(WARM_NOT_AVAILABLE)
    }
    /// `false` only on a 404.
    async fn warm_pod_exists(&self, _pod: &str) -> anyhow::Result<bool> {
        anyhow::bail!(WARM_NOT_AVAILABLE)
    }
    /// The namespace's warm pods, by `WARM_POD_SELECTOR`.
    async fn warm_pods(&self) -> anyhow::Result<Vec<WarmPod>> {
        anyhow::bail!(WARM_NOT_AVAILABLE)
    }
    /// Whether warm operations can work here (K8s: the startup `create pods/exec` probe).
    fn warm_available(&self) -> bool {
        false
    }

    /// Makes the namespace hold exactly `set`'s policies for `root` (create; on a 409 compare the hash annotation and
    /// replace a different one). Returns `Ok` only when the policies exist with this hash; any failure, a 403 included
    /// (`k8s::policy_forbidden`), is an `Err` and the caller must not start the pod. A set with no policy makes no call.
    async fn task_policy_ensure(&self, _root: uuid::Uuid, _set: &k8s::scope_policy::PolicySet) -> anyhow::Result<()> {
        anyhow::bail!(TASK_POLICIES_NOT_AVAILABLE)
    }
    /// The per-task policies in the namespace (labelled `managed-by=kubeclaw` and `task-scope`).
    async fn task_policies(&self) -> anyhow::Result<Vec<TaskPolicy>> {
        anyhow::bail!(TASK_POLICIES_NOT_AVAILABLE)
    }
    /// The foreground and background tool Jobs in the namespace (the registry sweep's view of what is alive).
    async fn tool_jobs(&self) -> anyhow::Result<ToolJobList> {
        anyhow::bail!(TOOL_JOBS_NOT_AVAILABLE)
    }
    /// Deletes one per-task policy. Refuses a name that is not `kc-task-<uuid>` or `kc-task-<uuid>-dns` and leaves an object
    /// that lacks the `managed-by` or task-scope label alone; a 404 is `Ok`.
    async fn task_policy_delete(&self, _name: &str) -> anyhow::Result<()> {
        anyhow::bail!(TASK_POLICIES_NOT_AVAILABLE)
    }

    /// V12: create the managed PVC (ownerless; labels `kubeclaw.io/volume`, `-id`, `-class`; RWO). A 409 adopts the existing PVC
    /// only when its `kubeclaw.io/volume-id` label equals `spec.volume_id`, else it is an error. Does not wait for `Bound`.
    async fn volume_create(&self, _spec: &VolumeSpec) -> anyhow::Result<()> {
        anyhow::bail!(VOLUMES_NOT_AVAILABLE)
    }
    /// V11/V12: delete a managed PVC. GETs first and refuses unless the name is `kc-vol-<12 hex>`, the PVC carries
    /// `kubeclaw.io/volume=true` and its volume-id label matches the name. 404 is `Ok`.
    async fn volume_delete(&self, _name: &str) -> anyhow::Result<()> {
        anyhow::bail!(VOLUMES_NOT_AVAILABLE)
    }
    /// `false` only on a 404.
    async fn volume_exists(&self, _name: &str) -> anyhow::Result<bool> {
        anyhow::bail!(VOLUMES_NOT_AVAILABLE)
    }
    /// The namespace's PVCs labelled `kubeclaw.io/volume=true`.
    async fn volumes(&self) -> anyhow::Result<Vec<ManagedPvc>> {
        anyhow::bail!(VOLUMES_NOT_AVAILABLE)
    }
    /// V3: the access modes and labels of any PVC in the namespace; `None` on a 404.
    async fn volume_claim_info(&self, _name: &str) -> anyhow::Result<Option<ClaimInfo>> {
        anyhow::bail!(VOLUMES_NOT_AVAILABLE)
    }
    /// V7/V11: how many pods (any phase) carry a `kubeclaw.io/volume-id-<n>` label equal to `id` (pods listed by
    /// `kubeclaw.io/volumes=true`).
    async fn pods_with_volume(&self, _id: uuid::Uuid) -> anyhow::Result<usize> {
        anyhow::bail!(VOLUMES_NOT_AVAILABLE)
    }
    /// V7: the release barrier. Deletes the Job `job_name` with Foreground propagation (idempotent; the Job's own cleanup guard
    /// issues the same delete) and polls every 500 ms until the Job `get` is 404 AND `pods_with_volume` is 0 for every id.
    /// `Ok(true)` = clear on two consecutive polls one interval apart (the caller may release the lease); `Ok(false)` = `timeout`
    /// elapsed first, including when K8s calls kept failing or timing out (the caller leaves the volume `busy`). Implementations
    /// do not return `Err` for transient K8s errors.
    ///
    /// Task 3 usage: set `ToolInvocation::job_id = Some(id)` and `mounts` on the call; the Job is then named
    /// `k8s::tool_job_name(&tool.name, &inv.turn_id, id)`. As soon as `run` has returned (or been dropped/cancelled/timed out),
    /// `tokio::spawn` `volume_release_barrier(&that_name, &ids, Duration::from_secs(30))`, keep the lease heartbeat alive until
    /// it answers, and release the lease only on `Ok(true)`. `run` returning does not race it: for a Job with managed mounts the
    /// cleanup guard's delete is the same idempotent Foreground delete, and the barrier waits for the Job to be gone.
    async fn volume_release_barrier(
        &self,
        _job_name: &str,
        _volume_ids: &[uuid::Uuid],
        _timeout: std::time::Duration,
    ) -> anyhow::Result<bool> {
        anyhow::bail!(VOLUMES_NOT_AVAILABLE)
    }
    /// V13: whether the coordinator may create PVCs here (K8s: the cached `create persistentvolumeclaims` review).
    fn volume_available(&self) -> bool {
        false
    }

    /// A plain `async fn`, not something that reserves a thread: the
    /// concurrency model is that the calls of a turn run one after another
    /// unless the operator opted them in (`parallel_safe`), in which case
    /// `drive_parallel_segment` in `turn/mod.rs` polls several `run()`
    /// futures at once (bounded by `KUBECLAW_TURN_TOOL_CONCURRENCY`), with
    /// nothing in this trait managing a pool.
    async fn run(
        &self,
        tool: &ToolManifestRow,
        inv: &ToolInvocation,
        principal: &PrincipalId,
        attachments: &[WorkspaceAttachment],
        // Spec §4.6: the gateway delegation token for a tool whose `uses`
        // is non-empty; `None` otherwise.
        delegation: Option<&str>,
        // Spec §3.5: the identity token for a tool that declares `identity_claims`;
        // `None` otherwise. Delivered as a file only.
        identity: Option<&str>,
    ) -> anyhow::Result<JobResult>;

    /// How the operator's egress profiles treat this registry tool, asked BEFORE the approval check and before a
    /// background task is queued. It is a trait method, not a `TurnDeps` field, because the runner already owns the
    /// loaded profiles and re-resolves them at spawn: one source of truth. Defaulted to the gate under no profiles (`Unbound`, or
    /// `Missing` for a row that requires a binding), so a runner that holds profiles, as `K8sJobRunner` does, MUST override it or its
    /// profiles are silently ignored here.
    fn egress_gate(&self, tool: &ToolManifestRow) -> crate::egress::EgressGate {
        k8s::egress_gate_of(&crate::egress::EgressProfiles::default(), tool)
    }

    /// `run` for a tool whose dispatch resolved services (spec 5.1). The default delegates an EMPTY grant to `run` and refuses a
    /// non-empty one: a runner that cannot mint descriptors must never run the tool without the credential it was granted.
    #[allow(clippy::too_many_arguments)]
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
        if services.is_empty() {
            return self
                .run(tool, inv, principal, attachments, delegation, identity)
                .await;
        }
        anyhow::bail!("this job runner cannot run a tool with service credentials")
    }

    /// G5c: create the detached Job, wait for its pod, feed the invocation, mark it fed. `Failed` carries the opaque
    /// `tool_job_failed` / `workspace_failed` result; an `Err` is an unexpected infrastructure error (the caller treats
    /// both as a failed start). Defaulted so `run` and every other implementor stay valid (SD3).
    async fn start_background(&self, _req: &BackgroundStart) -> anyhow::Result<StartOutcome> {
        return Err(BackgroundNotSupported.into());
    }
    /// ONE inspection of the cluster. A non-404 API error is the `Err`: a failed measurement is never a state (SD4).
    async fn observe_background(&self, _task: TaskId) -> anyhow::Result<BgObservation> {
        return Err(BackgroundNotSupported.into());
    }
    /// Reads the main container's log and maps it to the result (exactly one JSON value, size-capped).
    async fn collect_background(&self, _task: TaskId) -> anyhow::Result<JobResult> {
        return Err(BackgroundNotSupported.into());
    }
    /// Deletes the Job by its deterministic name (`propagationPolicy: Background`); 404 is `NotFound`, not an error.
    async fn delete_background(&self, _task: TaskId) -> anyhow::Result<DeleteOutcome> {
        return Err(BackgroundNotSupported.into());
    }

}

/// Where a tool's gateway delegation token lives inside the container
/// (spec §4.6) -- a file, same reasoning as `TOOL_TOKEN_MOUNT_PATH`.
pub(crate) const TOOL_DELEGATION_MOUNT_PATH: &str = "/var/run/kubeclaw/delegation";

/// Where a tool's identity token lives inside the container (spec §3.5) -- a file,
/// beside `TOOL_TOKEN_MOUNT_PATH` and `TOOL_DELEGATION_MOUNT_PATH`.
pub(crate) const TOOL_IDENTITY_MOUNT_PATH: &str = "/var/run/kubeclaw/identity";

/// Where the tool contract says the capability token lives inside the
/// container (architecture spec §6.2) — a file, never an env var.
pub(crate) const TOOL_TOKEN_MOUNT_PATH: &str = "/var/run/kubeclaw/token";

/// The credential set a minted token must name for this tool: exactly
/// `tool.credentials`, converted to the broker's `CredentialId` newtype,
/// no more. This is the one function standing between "the registry row
/// says what a tool may spend" and "the token actually says that" — every
/// caller of `KeyRing::mint` for a tool Job must build its `creds` argument
/// through this, not by hand, so there's a single place that could ever
/// smuggle in an extra credential.
///
/// T13(i), second gate: independent of the registration-time check
/// (`admin::validation::tunnel_or_verify_credential_ids`, Task 5). Every
/// `tool.credentials` id must resolve to a catalog entry that is NOT a
/// `Destination::Tunnel` -- a tool must never be minted a token naming one,
/// however its row reached the database (a row that predates Task 5's
/// check, or one that reached `tool_manifest` some other way). Risk 97
/// gap-closure (signed_webhook, T3): the same refusal now also covers
/// `Destination::Verify` -- a verify-only entry has no upstream either, and
/// exists solely for the coordinator's own `/verify/{entry_id}` call
/// (`claims.workload == "coordinator"`-gated there); a tool Job token must
/// never be minted naming one.
///
/// Deliberately a small, self-contained check here rather than a call out
/// to `admin::validation::tunnel_or_verify_credential_ids` (which classifies the same
/// property): that module is private to `admin`, so reusing it would mean
/// widening admin's own internals into a public surface for a dispatch
/// concern that has nothing to do with the HTTP admin layer. More
/// importantly, this is explicitly a *second, independent* gate against a
/// row that already slipped past the first one -- sharing one
/// implementation between "checked at registration" and "re-checked at
/// dispatch" would mean a bug in that single function defeats both gates
/// at once, which is exactly the common-mode failure defense-in-depth
/// exists to avoid. The duplicated logic is three lines; that's cheaper
/// than the coupling.
#[cfg(test)]
pub(crate) fn credential_ids(
    tool: &ToolManifestRow,
    catalog: &Catalog,
) -> anyhow::Result<Vec<CredentialId>> {
    credential_ids_skipping(tool, catalog, &[])
}

/// T11: true when at least one of the Job token's `creds` is a `Public` or `Tcp` catalog entry (a CONNECT target). An id with no
/// catalog entry is not.
pub(crate) fn has_connect_cred(creds: &[CredentialId], catalog: &Catalog) -> bool {
    creds.iter().any(|c| {
        catalog.entries.iter().any(|e| {
            e.id == c.0 && matches!(e.destination, Destination::Public { .. } | Destination::Tcp { .. })
        })
    })
}

/// `credential_ids` for a dispatch that resolved some of the manifest's `credentials` to service descriptors: those NAMES are left
/// out of the token's `creds` (a service is a descriptor, never a catalog credential), and every other id still goes through the
/// second tunnel / verify gate above.
pub(crate) fn credential_ids_skipping(
    tool: &ToolManifestRow,
    catalog: &Catalog,
    skip: &[String],
) -> anyhow::Result<Vec<CredentialId>> {
    let wanted: Vec<&String> = tool
        .credentials
        .iter()
        .filter(|id| !skip.contains(id))
        .collect();
    for id in &wanted {
        if let Some(entry) = catalog.entries.iter().find(|e| &e.id == *id) {
            if matches!(
                entry.destination,
                Destination::Tunnel { .. } | Destination::Verify { .. }
            ) {
                anyhow::bail!(
                    "tool '{}' declares credential '{id}', which names a tunnel or verify-only \
                     catalog entry -- a tool may never be minted a token naming one",
                    tool.name
                );
            }
        }
        // An id with no catalog entry at all is `resolve_base_url_envs`'s
        // concern (catalog drift, an existing operator-error path) --
        // deliberately not duplicated here.
    }
    Ok(wanted.into_iter().cloned().map(CredentialId).collect())
}

/// Keep only the last `max_lines` lines. A misbehaving tool can log
/// forever; the model only ever sees a bounded stderr tail (architecture
/// spec §7.2). Mirrors `conformance/tool`'s `tail` — not shared as a
/// dependency because that crate is a test harness, not a library this
/// production code should depend on.
pub(crate) fn tail(s: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

#[cfg(test)]
mod tail_tests {
    use super::tail;

    #[test]
    fn tail_keeps_only_the_last_n_lines_in_order() {
        assert_eq!(tail("a\nb\nc\nd", 2), "c\nd");
    }

    #[test]
    fn tail_returns_everything_when_shorter_than_the_limit() {
        assert_eq!(tail("a\nb", 10), "a\nb");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubeclaw_broker::KeyRing;
    use std::time::Duration;

    fn manifest(name: &str, credentials: Vec<&str>) -> ToolManifestRow {
        ToolManifestRow {
            sandbox: None,
            volumes: Vec::new(),
        requires_approval: false,
        parallel_safe: false,
        user_services: false,
            uses: Default::default(),
            name: name.to_string(),
            image: "example.com/tool@sha256:0000000000000000000000000000000000000000000000000000000000000000".to_string(),
            description: "test tool".to_string(),
            args_json_schema: serde_json::json!({}),
            credentials: credentials.into_iter().map(str::to_string).collect(),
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

    #[test]
    fn a_minted_token_names_exactly_the_manifest_declared_credentials() {
        let ring = KeyRing::generate("k1");
        let tool = manifest("web_search", vec!["brave_search"]);
        let creds = credential_ids(&tool, &Catalog::default()).unwrap();
        let token = ring
            .mint("job-abc", "user:alice", &creds, Duration::from_secs(60), &kubeclaw_broker::ScopeClaim::Unscoped)
            .expect("mint should succeed");
        let claims = ring.verify(&token).expect("freshly minted token verifies");
        assert_eq!(claims.creds, vec!["brave_search".to_string()]);
    }

    #[test]
    fn a_tool_declaring_two_credentials_gets_a_token_naming_both_and_nothing_else() {
        let ring = KeyRing::generate("k1");
        let tool = manifest("multi", vec!["brave_search", "internal_rag"]);
        let creds = credential_ids(&tool, &Catalog::default()).unwrap();
        let token = ring
            .mint("job-abc", "user:alice", &creds, Duration::from_secs(60), &kubeclaw_broker::ScopeClaim::Unscoped)
            .unwrap();
        let claims = ring.verify(&token).unwrap();
        let mut got = claims.creds.clone();
        got.sort();
        assert_eq!(
            got,
            vec!["brave_search".to_string(), "internal_rag".to_string()]
        );
    }

    #[test]
    fn a_tool_declaring_no_credentials_still_gets_a_valid_empty_scoped_token() {
        // The token file is always present at the fixed mount path (spec
        // §6.2) — a credential-less tool is not a special case that skips
        // minting; it's a token whose `creds` list happens to be empty.
        let ring = KeyRing::generate("k1");
        let tool = manifest("no_creds_tool", vec![]);
        let creds = credential_ids(&tool, &Catalog::default()).unwrap();
        let token = ring
            .mint("job-abc", "user:alice", &creds, Duration::from_secs(60), &kubeclaw_broker::ScopeClaim::Unscoped)
            .unwrap();
        let claims = ring.verify(&token).unwrap();
        assert!(claims.creds.is_empty());
    }

    fn tunnel_catalog() -> kubeclaw_broker::Catalog {
        kubeclaw_broker::Catalog {
            entries: vec![kubeclaw_broker::CatalogEntry {
                requests: None,
                websocket: false,
                id: "tunnel-echo".to_string(),
                destination: kubeclaw_broker::Destination::Tunnel {
                    tunnel_host: "tcp-echo".into(),
                    tunnel_port: 9000,
                },
                scheme: Default::default(),
                position: kubeclaw_broker::CredentialPosition::Header,
                base_url_envs: Default::default(),
                credential_ref: None,
            }],
        }
    }

    #[test]
    fn credential_ids_refuses_a_tool_naming_a_tunnel_entry() {
        // T13(i), second gate: a row that predates the registration check
        // (Task 5) or reached the database some other way must still be
        // refused HERE, at the last point before a token would be minted.
        let tool = manifest("web_search", vec!["tunnel-echo"]);
        let err = credential_ids(&tool, &tunnel_catalog())
            .expect_err("must refuse a tunnel-destination credential");
        assert!(err.to_string().contains("tunnel-echo"));
        // Follow-up fix (fu-batch item 5): the offending tool's own name
        // must be nameable from the error too, not just the credential id
        // -- an operator debugging a refusal across many tools needs both.
        assert!(err.to_string().contains("web_search"));
    }

    fn verify_catalog() -> kubeclaw_broker::Catalog {
        kubeclaw_broker::Catalog {
            entries: vec![kubeclaw_broker::CatalogEntry {
                requests: None,
                websocket: false,
                id: "slack-verify".to_string(),
                destination: kubeclaw_broker::Destination::Verify {
                    algorithm: "hmac_sha256".into(),
                },
                scheme: Default::default(),
                position: kubeclaw_broker::CredentialPosition::Header,
                base_url_envs: Default::default(),
                credential_ref: Some(kubeclaw_broker::SecretRef {
                    kind: "Secret".into(),
                    name: "broker-credentials".into(),
                    key: "slack-signing-secret".into(),
                }),
            }],
        }
    }

    #[test]
    fn credential_ids_refuses_a_tool_naming_a_verify_entry() {
        // Risk 97 gap-closure (signed_webhook, T3): same shape as the
        // tunnel refusal above -- a verify-only catalog entry has no
        // upstream either, and a tool Job token must never name one.
        let tool = manifest("web_search", vec!["slack-verify"]);
        let err = credential_ids(&tool, &verify_catalog())
            .expect_err("must refuse a verify-only catalog entry");
        assert!(err.to_string().contains("slack-verify"));
        assert!(err.to_string().contains("web_search"));
    }

    fn public_catalog() -> kubeclaw_broker::Catalog {
        kubeclaw_broker::Catalog {
            entries: vec![kubeclaw_broker::CatalogEntry {
                requests: None,
                websocket: false,
                id: "web-public".to_string(),
                destination: kubeclaw_broker::Destination::Public {
                    public: kubeclaw_broker::PublicPolicy {
                        hosts: vec!["example.org".into()],
                        any_public: false,
                        ports: vec![443],
                        allow_private_cidrs: vec![],
                    },
                },
                scheme: Default::default(),
                position: kubeclaw_broker::CredentialPosition::Header,
                base_url_envs: Default::default(),
                credential_ref: None,
            }],
        }
    }

    #[test]
    fn a_tool_manifest_naming_a_public_entry_gets_the_id_in_its_token_creds() {
        // Pins the "refuse only Tunnel/Verify" rule: a later "allow only Host/Range" edit must fail here, loudly.
        let ring = KeyRing::generate("k1");
        let tool = manifest("web_fetch", vec!["web-public"]);
        let creds = credential_ids(&tool, &public_catalog())
            .expect("a public entry is a usable credential");
        assert_eq!(creds, vec![CredentialId("web-public".to_string())]);
        let token = ring
            .mint("job-abc", "user:alice", &creds, Duration::from_secs(60), &kubeclaw_broker::ScopeClaim::Unscoped)
            .unwrap();
        assert_eq!(
            ring.verify(&token).unwrap().creds,
            vec!["web-public".to_string()]
        );
        // Control: in a catalog that also holds a tunnel entry, the tunnel is still refused and the public id still passes.
        let mut mixed = public_catalog();
        mixed.entries.extend(tunnel_catalog().entries);
        assert!(credential_ids(&manifest("web_fetch", vec!["tunnel-echo"]), &mixed).is_err());
        assert!(credential_ids(&manifest("web_fetch", vec!["web-public"]), &mixed).is_ok());
    }

    #[test]
    fn credential_ids_still_succeeds_for_an_ordinary_credential() {
        // Positive control.
        let ring = KeyRing::generate("k1");
        let tool = manifest("web_search", vec!["brave_search"]);
        let creds = credential_ids(&tool, &Catalog::default())
            .expect("an ordinary credential must still resolve");
        let token = ring
            .mint("job-abc", "user:alice", &creds, Duration::from_secs(60), &kubeclaw_broker::ScopeClaim::Unscoped)
            .unwrap();
        assert_eq!(
            ring.verify(&token).unwrap().creds,
            vec!["brave_search".to_string()]
        );
    }
    #[test]
    fn the_manifest_row_round_trips_the_background_column_and_defaults_when_absent() {
        let mut row = manifest("scan_site", vec![]);
        row.background_deadline_seconds = Some(14_400);
        let back: ToolManifestRow =
            serde_json::from_value(serde_json::to_value(&row).unwrap()).unwrap();
        assert_eq!(back.background_deadline_seconds, Some(14_400));
        assert!(!back.background_reporting, "default false");
        row.background_reporting = true;
        let back: ToolManifestRow = serde_json::from_value(serde_json::to_value(&row).unwrap()).unwrap();
        assert!(back.background_reporting);
        let mut v = serde_json::to_value(manifest("scan_site", vec![])).unwrap();
        v.as_object_mut()
            .unwrap()
            .remove("background_deadline_seconds");
        v.as_object_mut().unwrap().remove("background_reporting");
        let old: ToolManifestRow = serde_json::from_value(v).unwrap();
        assert_eq!(
            old.background_deadline_seconds, None,
            "a row serialized before this field existed still parses"
        );
        assert!(!old.background_reporting, "a row serialized before this field existed parses with reporting false");
    }

    #[test]
    fn the_manifest_row_round_trips_scratch_mib_and_defaults_to_none_when_absent() {
        let mut row = manifest("pandoc", vec![]);
        row.scratch_mib = Some(512);
        let back: ToolManifestRow =
            serde_json::from_value(serde_json::to_value(&row).unwrap()).unwrap();
        assert_eq!(back.scratch_mib, Some(512));
        let mut v = serde_json::to_value(manifest("pandoc", vec![])).unwrap();
        v.as_object_mut().unwrap().remove("scratch_mib");
        let old: ToolManifestRow = serde_json::from_value(v).unwrap();
        assert_eq!(
            old.scratch_mib, None,
            "a row serialized before this field existed (a persisted background start) still parses"
        );
    }

    #[test]
    fn the_manifest_row_round_trips_run_as_and_shm_mib_and_defaults_to_none_when_absent() {
        let mut row = manifest("chromium", vec![]);
        row.run_as = Some(kubeclaw_store::registry::RunAs { uid: 1000, gid: 2000 });
        row.shm_mib = Some(512);
        let back: ToolManifestRow =
            serde_json::from_value(serde_json::to_value(&row).unwrap()).unwrap();
        assert_eq!((back.run_as, back.shm_mib), (row.run_as, Some(512)));
        let mut v = serde_json::to_value(manifest("chromium", vec![])).unwrap();
        let o = v.as_object_mut().unwrap();
        o.remove("run_as");
        o.remove("shm_mib");
        let old: ToolManifestRow = serde_json::from_value(v).unwrap();
        assert_eq!(
            (old.run_as, old.shm_mib),
            (None, None),
            "a row serialized before these fields existed (a persisted background start) still parses"
        );
    }

    #[test]
    fn has_connect_cred_is_true_only_for_a_public_or_tcp_catalog_entry_in_the_creds() {
        let cat = Catalog::from_json(&serde_json::json!({ "entries": [
            { "id": "web", "public": { "hosts": ["api.example.org"] } },
            { "id": "db", "tcp": { "hosts": ["db.corp.example"], "ports": [5432] } },
            { "id": "echo", "host": "echo", "port": 8080, "scheme": "http", "position": "header", "base_url_envs": {} }
        ]})).unwrap();
        let ids = |v: &[&str]| v.iter().map(|s| CredentialId(s.to_string())).collect::<Vec<_>>();
        assert!(has_connect_cred(&ids(&["echo", "web"]), &cat));
        assert!(has_connect_cred(&ids(&["echo", "db"]), &cat), "a tcp entry alone triggers the injection");
        assert!(!has_connect_cred(&ids(&["echo"]), &cat));
        assert!(!has_connect_cred(&ids(&["unknown"]), &cat), "an id with no catalog entry is not a connect credential");
        assert!(!has_connect_cred(&ids(&[]), &cat));
    }

    #[test]
    fn credential_ids_skipping_leaves_service_names_out_of_the_token_but_keeps_the_gate_for_the_rest(
    ) {
        let tool = manifest("crm_lookup", vec!["crm", "brave_search"]);
        let ids =
            credential_ids_skipping(&tool, &Catalog::default(), &["crm".to_string()]).unwrap();
        assert_eq!(ids, vec![CredentialId("brave_search".to_string())]);
        // The tunnel / verify refusal still applies to every id that is NOT skipped.
        let tunnel_tool = manifest("t", vec!["tunnel-echo", "crm"]);
        assert!(
            credential_ids_skipping(&tunnel_tool, &tunnel_catalog(), &["crm".to_string()]).is_err()
        );
        assert!(credential_ids_skipping(&tunnel_tool, &tunnel_catalog(), &[]).is_err());
        assert_eq!(credential_ids(&tool, &Catalog::default()).unwrap().len(), 2);
    }

    #[test]
    fn an_empty_grant_is_empty_and_any_content_makes_it_not() {
        assert!(ServiceGrant::default().is_empty());
        let mut g = ServiceGrant::default();
        g.envs
            .insert("KUBECLAW_SERVICE_URL".into(), "http://b/s/x".into());
        assert!(!g.is_empty());
    }

    #[test]
    fn managed_pvc_names_are_exactly_kc_vol_and_twelve_lowercase_hex() {
        let id = uuid::Uuid::from_u128(0xabcdef012345u128 << 80);
        assert_eq!(volume_pvc_name(id), "kc-vol-abcdef012345");
        assert!(is_managed_pvc_name("kc-vol-abcdef012345"));
        for bad in ["kc-vol-ABCDEF012345", "kc-vol-abcdef01234", "kc-vol-abcdef0123456", "kc-vol-abcdefghijkl", "x-kc-vol-abcdef012345", "postgres"] {
            assert!(!is_managed_pvc_name(bad), "{bad}");
        }
    }

    #[test]
    fn mount_pod_labels_are_empty_without_a_managed_mount() {
        let dep = VolumeMount { claim: "c".into(), path: "/p".into(), read_only: true, volume_id: None };
        assert!(mount_pod_labels(&[]).is_empty());
        assert!(mount_pod_labels(&[dep]).is_empty());
    }
}
