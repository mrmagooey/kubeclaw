//! Per-conversation turn ordering, cancellation and deadline state
//! (docs/specs/2026-10-05-v2-turn-control.md). One running turn per
//! `(channel_instance, conversation_ref)` key; later messages queue FIFO (at most
//! `MAX_QUEUED_PER_KEY`); every admitted turn owns a `CancellationToken` that
//! `run_turn` races its body against. In memory and single-replica by design (spec
//! D14, risk 169): a restart empties it, and a second coordinator replica would have
//! its own, so it could not order turns across replicas.
//!
//! Locking rule: the one `Mutex` is never held across an `.await`, and a `SlotGuard`
//! is never dropped or sent while it is held (`SlotGuard::drop` takes the lock).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use chrono::{DateTime, Utc};
use kubeclaw_store::PrincipalId;
use tokio::sync::{oneshot, Notify};
use tokio_util::sync::CancellationToken;

/// Queued messages per conversation key beyond the running turn (spec D2). A constant,
/// not configurable (spec §10).
pub const MAX_QUEUED_PER_KEY: usize = 8;

/// Queue slots one owner may hold within a key's `MAX_QUEUED_PER_KEY` (spec D2 fairness): one
/// member (or one anonymous native identity) cannot lock the others out.
pub const MAX_QUEUED_PER_OWNER: usize = 4;

/// `KUBECLAW_TURN_MAX_SECONDS`' default (spec D13).
pub const DEFAULT_TURN_MAX: Duration = Duration::from_secs(3600);

/// The bound on one `Inbound`'s PREPARE phase (verification, scheme and identity lookups; spec
/// §14 C6). Generous: it must exceed the slowest legitimate verification (a broker verify call has
/// its own 10 s client timeout) plus the database round trips around it, yet finite, so a stuck
/// verifier or database call cannot hold a session's ordering gate (head-of-line) forever.
pub const DEFAULT_PREPARE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a session that the adapter half-closed waits for its in-flight inbounds to be admitted (#171).
pub const DEFAULT_INBOUND_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

/// The ordering key: one running turn per conversation of one channel instance.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SlotKey {
    pub channel_instance: String,
    pub conversation_ref: String,
}

impl SlotKey {
    pub fn new(channel_instance: &str, conversation_ref: &str) -> Self {
        SlotKey {
            channel_instance: channel_instance.to_string(),
            conversation_ref: conversation_ref.to_string(),
        }
    }
}

/// Who may cancel a turn (spec D9, R3). For every non-anonymous principal the owner is
/// the principal alone. Every unlinked identity resolves to the ONE shared
/// `ANONYMOUS_PRINCIPAL`, so for it the owner also carries the channel `native_identity`:
/// one unlinked user must not be able to cancel another's turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Owner {
    principal: PrincipalId,
    anon_subject: Option<String>,
}

impl Owner {
    pub fn new(principal: PrincipalId, native_identity: &str) -> Self {
        let anon_subject = (principal.0 == kubeclaw_store::ANONYMOUS_PRINCIPAL)
            .then(|| native_identity.to_string());
        Owner {
            principal,
            anon_subject,
        }
    }

    pub fn principal(&self) -> PrincipalId {
        self.principal
    }

    /// The owner's two fields, for the durable turn payload (`turn::durable`).
    pub(crate) fn parts(&self) -> (PrincipalId, Option<&str>) {
        (self.principal, self.anon_subject.as_deref())
    }

    /// The inverse of [`Self::parts`].
    pub(crate) fn from_parts(principal: PrincipalId, anon_subject: Option<String>) -> Self {
        Owner {
            principal,
            anon_subject,
        }
    }
}

/// Who cancelled a turn: recorded with the cancel, used for the audit row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Canceller {
    Principal(PrincipalId),
    Admin(PrincipalId),
    /// A channel adapter erased the conversation (`DeleteConversation`, #50). Carries the instance id only.
    Channel(String),
}

impl Canceller {
    /// `None` for a canceller that is not a user (`Channel`).
    pub fn principal(&self) -> Option<PrincipalId> {
        match self {
            Canceller::Principal(p) | Canceller::Admin(p) => Some(*p),
            Canceller::Channel(_) => None,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Canceller::Principal(_) => "principal",
            Canceller::Admin(_) => "admin",
            Canceller::Channel(_) => "channel",
        }
    }
}

/// What a caller asks `enter`/`try_start` to admit.
#[derive(Debug)]
pub struct Admission {
    pub turn_id: String,
    pub owner: Owner,
    /// The verified dedupe key (`channel::dedupe_key`); `None` for schedules and for
    /// adapters that send no key.
    pub idempotency_key: Option<String>,
}

/// Why a queued message did not get the slot.
#[derive(Debug)]
pub enum Denied {
    Cancelled(Canceller),
    /// `TurnControl::shutdown` ran (process shutdown) while the message waited.
    Shutdown,
    /// Another replica took the row over (or it ended elsewhere) while this one waited: nothing is written and nothing is sent.
    Fenced,
}

/// What a queued message eventually receives: the slot, or why it will not run.
pub type Grant = Result<SlotGuard, Denied>;

/// Why `enter`/`try_start` refused with `Entered::Busy` (one wire text, distinct causes for logs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusyReason {
    /// The key's queue already holds `MAX_QUEUED_PER_KEY`.
    QueueFull,
    /// The owner already holds `MAX_QUEUED_PER_OWNER` queue slots on this key.
    OwnerCap,
    /// The key is busy and the caller may not queue (`try_start`).
    Busy,
}

#[derive(Debug)]
pub enum Entered {
    /// The key was idle: this turn runs now, holding the guard.
    Running(SlotGuard),
    /// The key is busy: wait on the `Waiter` for the slot (FIFO).
    Queued(Waiter),
    /// The idempotency key equals the running or a queued one: drop silently.
    Duplicate,
    /// The key is busy and the message was not queued; the reason says why.
    Busy(BusyReason),
    /// `TurnControl::shutdown` ran: nothing new is admitted.
    Shutdown,
}

/// How [`TurnControl::admit`] treats a caller.
#[derive(Clone, Copy)]
enum Mode {
    Fresh { may_queue: bool, owner_cap: bool },
    Granted,
}

struct Running {
    seq: u64,
    turn_id: String,
    owner: Owner,
    idem: Option<String>,
    enqueued_at: DateTime<Utc>,
    started_at: DateTime<Utc>,
    cancel: CancellationToken,
    cancelled_by: Option<Canceller>,
    ending: bool,
}

impl Running {
    /// Records the canceller and fires the token. `false` when the turn is already
    /// ending or already cancelled (nothing to cancel).
    fn begin_cancel(&mut self, by: &Canceller) -> bool {
        if self.ending || self.cancel.is_cancelled() {
            return false;
        }
        self.cancelled_by = Some(by.clone());
        self.cancel.cancel();
        true
    }
}

struct Queued {
    seq: u64,
    turn_id: String,
    owner: Owner,
    idem: Option<String>,
    enqueued_at: DateTime<Utc>,
    grant: oneshot::Sender<Grant>,
}

#[derive(Default)]
struct Slot {
    running: Option<Running>,
    queue: VecDeque<Queued>,
}

impl Slot {
    fn has_key(&self, key: &str) -> bool {
        self.running
            .as_ref()
            .is_some_and(|r| r.idem.as_deref() == Some(key))
            || self.queue.iter().any(|q| q.idem.as_deref() == Some(key))
    }
}

#[derive(Default)]
struct Inner {
    /// Monotonic admission counter: the admin view's order (a wall clock can tie or step back).
    next_seq: u64,
    /// Set by `shutdown`: nothing new is admitted afterwards.
    shut_down: bool,
    slots: HashMap<SlotKey, Slot>,
    /// turn id -> its key, for running AND queued turns (admin cancel, `running_token`).
    by_turn: HashMap<String, SlotKey>,
    /// Schedules currently in a deferral episode, for the one-line log.
    deferred: HashSet<uuid::Uuid>,
}

/// The slot held by a running turn. Dropping it (every exit path, including panic)
/// releases the key and hands it to the next queued message.
pub struct SlotGuard {
    control: Arc<TurnControl>,
    key: SlotKey,
    turn_id: String,
}

impl SlotGuard {
    pub fn turn_id(&self) -> &str {
        &self.turn_id
    }

    pub fn key(&self) -> &SlotKey {
        &self.key
    }
}

impl std::fmt::Debug for SlotGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SlotGuard")
            .field("turn_id", &self.turn_id)
            .finish()
    }
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        self.control.release(&self.key, &self.turn_id);
    }
}

/// A queued message's claim on the slot. Dropping it before it is granted removes the
/// queue entry (a task that panicked or was aborted while waiting must not leave a
/// phantom entry that would later swallow the slot).
pub struct Waiter {
    rx: oneshot::Receiver<Grant>,
    _entry: WaiterEntry,
}

struct WaiterEntry {
    control: Arc<TurnControl>,
    turn_id: String,
}

impl Drop for WaiterEntry {
    fn drop(&mut self) {
        self.control.remove_queued(&self.turn_id);
    }
}

impl std::fmt::Debug for Waiter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Waiter")
            .field("turn_id", &self._entry.turn_id)
            .finish()
    }
}

impl Waiter {
    pub async fn wait(self) -> Grant {
        // `_entry` stays bound (not `_`) so it lives until this fn returns: dropping the
        // future while waiting removes the queue entry.
        let Waiter { rx, _entry } = self;
        match rx.await {
            Ok(grant) => grant,
            // The sender is dropped only by `shutdown` (which sends first) or by this waiter's
            // own drop, so this arm cannot run while we wait; it fails closed as a shutdown.
            Err(_) => Err(Denied::Shutdown),
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct CancelReport {
    pub running: bool,
    pub queued: usize,
}

impl CancelReport {
    pub fn any(&self) -> bool {
        self.running || self.queued > 0
    }
}

/// Outcome of an admin cancel by turn id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnCancel {
    Running,
    /// The turn's cancel was already recorded and its cleanup is in progress.
    AlreadyCancelling,
    Queued,
    /// Unknown, or already ending (past the point a cancel can win).
    NotFound,
}

/// What `run_turn` learns when its race resolves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndDecision {
    Natural,
    Cancelled(Canceller),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TurnState {
    Running,
    Queued,
}

/// One row of the admin view.
#[derive(Debug, Clone)]
pub struct TurnInfo {
    pub turn_id: String,
    pub key: SlotKey,
    pub principal: PrincipalId,
    pub state: TurnState,
    pub enqueued_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub cancelling: bool,
}

/// What [`TurnControl::counts`] reports: turns waiting for their key's slot, and turns holding one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TurnCounts {
    pub queued: usize,
    pub running: usize,
}

/// The restart bounds the shutdown paths consult (docs/specs/2026-12-02-v2-runtime-safety.md sections 2 and 3): the queued inbound
/// turn left for the next process, and the drain-window End left for its resume. All zero (the `Default`) keeps today's behaviour; the
/// coordinator binary sets them from `KUBECLAW_TURN_RECOVERY_MAX_AGE_SECS`, `KUBECLAW_TURN_MAX_RESUMES` and
/// `KUBECLAW_TURN_RESUME_MAX_AGE_SECS` (the same values its `Recovery` gets).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RestartPolicy {
    /// `turn_recovery_max_age_secs`: the age beyond which recovery expires a queued inbound row.
    pub recovery_max_age: Duration,
    /// `turn_max_resumes`.
    pub max_resumes: u32,
    /// `turn_resume_max_age_secs`.
    pub resume_max_age: Duration,
}

/// The margin the successor process gets to start (image pull, lock wait) before a left row would be too old to recover.
pub const RESTART_MARGIN: Duration = Duration::from_secs(120);

/// Whether a queued inbound turn of `age` is left `queued` for the next process on shutdown: the recovery max age exceeds the margin and
/// the row is young enough that a successor starting within the margin still finds it recoverable. Pure.
pub fn queued_survives_restart(recovery_max_age: Duration, age: chrono::Duration) -> bool {
    if recovery_max_age <= RESTART_MARGIN {
        return false;
    }
    let budget = recovery_max_age - RESTART_MARGIN;
    chrono::Duration::from_std(budget).is_ok_and(|b| age <= b)
}

/// The drain-window End gate (spec 3): a completed turn's End that was only buffered in memory leaves its row `running` for the next
/// process's resume when ALL hold. Pure; every condition is an argument.
#[allow(clippy::too_many_arguments)]
pub fn drain_end_left_for_resend(
    shut_down: bool,
    acks: bool,
    buffered_only: bool,
    max_resumes: u32,
    resume_count: i32,
    resume_max_age: Duration,
    age: chrono::Duration,
) -> bool {
    if !shut_down || acks || !buffered_only || max_resumes == 0 {
        return false;
    }
    if i64::from(resume_count) >= i64::from(max_resumes) {
        return false;
    }
    if resume_max_age <= RESTART_MARGIN {
        return false;
    }
    let budget = resume_max_age - RESTART_MARGIN;
    chrono::Duration::from_std(budget).is_ok_and(|b| age <= b)
}

pub struct TurnControl {
    inner: Mutex<Inner>,
    /// See [`RestartPolicy`]; zero until the binary (or a test) sets it.
    restart: Mutex<RestartPolicy>,
    /// Notified whenever a key goes idle (`wait_idle`).
    idle: Notify,
    max_turn: Duration,
    prepare_timeout: Duration,
    inbound_drain_timeout: Duration,
    approvals: super::approval::ApprovalRegistry,
    /// The activity hub (docs/specs/2026-11-27-v2-activity.md); the same `Arc` the approval registry feeds.
    activity: Arc<crate::activity::ActivityHub>,
    approval_timeout: Duration,
    /// `KUBECLAW_AGENT_RUN_APPROVAL_SECONDS`: how long a parked background run's approval request stays pending.
    agent_run_approval: Duration,
    /// `KUBECLAW_APPROVAL_MAX_ARGS_BYTES`: the largest canonical arguments (bytes) an approval prompt may show.
    approval_max_args_bytes: usize,
    /// The parked-approval notice settings (`KUBECLAW_PARKED_APPROVAL_NOTICES`, `KUBECLAW_APPROVAL_NOTICE_ARGUMENTS`, `KUBECLAW_APPROVAL_UI_URL`).
    parked_notices: super::approval::ParkedNoticeSettings,
    /// How a channel code is generated; only tests replace it (to force collisions).
    code_generator: fn() -> String,
    /// `KUBECLAW_TURN_TOOL_CONCURRENCY`: how many opted-in tool calls of one turn run at once (`1..=MAX_TURN_TOOL_CONCURRENCY`).
    tool_concurrency: usize,
    /// `KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS`: the operator ceiling of a capability's per-tool call timeout.
    capability_tool_timeout_max: Duration,
    /// `KUBECLAW_TOOL_RATIONALE`: whether tool definitions sent to the model carry `kubeclaw_rationale`.
    tool_rationale: bool,
    /// `KUBECLAW_SANDBOX_EXEC`: whether `kubeclaw/sandbox_exec` is offered (docs/specs/2026-11-26-v2-sandbox-exec.md).
    sandbox_exec: bool,
    /// `KUBECLAW_SANDBOX_WARM*` (docs/specs/2026-11-26-v2-warm-sandboxes.md).
    sandbox_warm: SandboxWarm,
    /// `KUBECLAW_VOLUMES` and the volume caps (docs/specs/2026-11-26-v2-managed-volumes.md V8, V13).
    volumes: ManagedVolumes,
    /// `KUBECLAW_TASK_NETWORK_POLICIES` and the deny ranges (docs/specs/2026-12-24-v2-task-target-scope.md).
    task_network_policies: TaskNetworkPolicies,
    volume_barrier: Duration,
    /// How long a warm pod start waits for the pod to run (default 120 s).
    warm_start_wait: Duration,
    /// The subagent limits (`KUBECLAW_AGENT_*`, docs/specs/2026-11-21-v2-subagents.md Q12).
    agent_run_limits: AgentRunLimits,
    /// `KUBECLAW_TASK_MAX_RUNNING_PER_PRINCIPAL`: the running background tasks one user may have (default 20).
    max_running_tasks_per_principal: u32,
    /// The tool output rules (docs/specs/2026-11-29-v2-tool-output-rules.md); empty until the binary installs the loaded handle.
    output_rules: Arc<crate::output_rules::OutputRules>,
    /// The speech-to-text fallback handle (docs/specs/2026-12-03-v2-voice.md E3); `None` unless `KUBECLAW_STT_UPSTREAM` is set.
    stt: Option<Arc<super::stt::Stt>>,
    /// The run file export service (docs/specs/2026-12-30-v2-run-file-export.md); `None` unless `KUBECLAW_EXPORTS` is true.
    exports: Option<Arc<crate::export::Exports>>,
    /// The database slot waiter; `Some` in active mode only (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D9).
    db_slots: Option<Arc<super::db_slots::DbSlots>>,
    /// The owner's approval waiters (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D12): installed by the wiring in both modes, else
    /// built poll-only on first use (a control made without the wiring, as tests do).
    approval_waits: std::sync::OnceLock<Arc<super::approval_wait::ApprovalWaits>>,
    /// This replica's instance id, set together with the slot waiter by `with_db_slots` (active mode): the owner of the maintenance rows
    /// it writes.
    instance_id: Option<uuid::Uuid>,
    /// Set by `begin_drain` (HA-D22): nothing new is admitted to this replica's own queue and no row is claimed. Never cleared.
    draining: std::sync::atomic::AtomicBool,
    /// Admissions between taking their guard and committing their row (`admissions_in_flight`).
    admissions: Arc<AdmissionCount>,
    /// A test pause point inside an admission, before its transaction commits.
    admission_pause: Mutex<Option<AdmissionPause>>,
}

/// How many admissions hold an [`AdmissionGuard`], with the wake-up `admissions_settled` waits on.
#[derive(Default)]
pub struct AdmissionCount {
    in_flight: std::sync::atomic::AtomicUsize,
    settled: Notify,
    /// Test signal: `admissions_settled` is parked on a non-zero count (a stored permit, `notify_one`).
    parked: Notify,
}

/// Held by `enter_active` from before its transaction to after the commit.
pub struct AdmissionGuard(Arc<AdmissionCount>);

impl Drop for AdmissionGuard {
    fn drop(&mut self) {
        if self.0.in_flight.fetch_sub(1, std::sync::atomic::Ordering::SeqCst) == 1 {
            self.0.settled.notify_waiters();
        }
    }
}

/// The two halves of [`TurnControl::pause_admission_before_commit`].
struct AdmissionPause {
    reached: Arc<Notify>,
    release: Arc<Notify>,
}

/// The `KUBECLAW_SANDBOX_WARM*` knobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SandboxWarm {
    pub enabled: bool,
    /// The ceiling of a warm pod's lifetime.
    pub max_seconds: u64,
    pub per_principal: u32,
    pub total: u32,
    /// The ceiling of a task-scoped warm pod's lifetime (`KUBECLAW_SANDBOX_WARM_TASK_MAX_SECONDS`).
    pub task_max_seconds: u64,
    /// Task-scoped warm rows per principal (`KUBECLAW_SANDBOX_WARM_TASK_PER_PRINCIPAL`).
    pub task_per_principal: u32,
}

impl Default for SandboxWarm {
    fn default() -> Self {
        SandboxWarm { enabled: false, max_seconds: 3600, per_principal: 2, total: 50, task_max_seconds: 86_400, task_per_principal: 4 }
    }
}

/// The `KUBECLAW_VOLUMES` switch and the `KUBECLAW_VOLUME_*` caps (V8, V13).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ManagedVolumes {
    pub enabled: bool,
    pub caps: kubeclaw_store::volume::Caps,
}

impl Default for ManagedVolumes {
    fn default() -> Self {
        ManagedVolumes { enabled: false, caps: kubeclaw_store::volume::Caps { per_principal: 10, principal_mib: 20_480, total: 500 } }
    }
}

/// The `KUBECLAW_TASK_NETWORK_POLICIES` gate and the ranges a per-task policy never allows (TS32, TS33; built-ins included).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TaskNetworkPolicies {
    pub enabled: bool,
    pub deny: Vec<ipnet::IpNet>,
    /// The ranges a scope's `cidr` target must equal or lie inside (`KUBECLAW_TASK_NETWORK_POLICY_ALLOW_CIDRS`).
    pub allow: Vec<ipnet::IpNet>,
}

/// Defaults of the `KUBECLAW_AGENT_*` knobs.
pub const DEFAULT_AGENT_MAX_PER_TURN: u32 = 8;
pub const DEFAULT_AGENT_MAX_DEADLINE_SECONDS: u64 = 3600;
/// Default of `KUBECLAW_AGENT_RUN_APPROVAL_SECONDS`.
pub const DEFAULT_AGENT_RUN_APPROVAL_SECONDS: u64 = 3600;
pub const DEFAULT_AGENT_MAX_BACKGROUND: u32 = 50;
/// Default for `KUBECLAW_TASK_MAX_RUNNING_PER_PRINCIPAL`: the store's per-user running-task limit.
pub const DEFAULT_TASK_MAX_RUNNING_PER_PRINCIPAL: u32 = 20;
/// Default of `KUBECLAW_AGENT_MAX_PER_TASK`: running capability-started background runs one task may have.
pub const DEFAULT_AGENT_MAX_PER_TASK: u32 = 4;
/// `KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS` default: the operator ceiling of a per-tool call timeout (the old fixed call timeout).
pub const DEFAULT_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS: u64 = 120;
/// `KUBECLAW_AGENT_MAX_ITERATIONS` default: the ceiling of a run's iteration limit.
pub const DEFAULT_AGENT_MAX_ITERATIONS: u32 = 25;
/// The hard maximum of `KUBECLAW_AGENT_MAX_ITERATIONS`, and of a start's `max_iterations`.
pub const MAX_AGENT_MAX_ITERATIONS: u32 = 100;
pub const DEFAULT_AGENT_MAX_CHAIN_DEPTH: u32 = 3;
/// The ceiling of `KUBECLAW_AGENT_MAX_CHAIN_DEPTH`.
pub const MAX_AGENT_CHAIN_DEPTH: u32 = 10;
/// Default of `KUBECLAW_AGENT_MAX_RUN_DEPTH` (nested runs, N2): a run may start runs; those may not.
pub const DEFAULT_AGENT_MAX_RUN_DEPTH: u32 = 1;
/// The ceiling of `KUBECLAW_AGENT_MAX_RUN_DEPTH`.
pub const MAX_AGENT_RUN_DEPTH: u32 = 1;
/// `KUBECLAW_AGENT_RUN_API_MAX_PER_PRINCIPAL` default and ceiling (docs/specs/2026-12-02-v2-agent-run-api.md section 5).
pub const DEFAULT_AGENT_RUN_API_MAX_PER_PRINCIPAL: u32 = 5;
/// Default of `KUBECLAW_CAPABILITY_PARKED_PER_TASK`: pending parked approvals of capability-started runs under one parent task.
pub const DEFAULT_CAPABILITY_PARKED_PER_TASK: u32 = 1;
/// Default of `KUBECLAW_CAPABILITY_PARKED_PER_USER`: pending parked approvals of capability-started runs of one user.
pub const DEFAULT_CAPABILITY_PARKED_PER_USER: u32 = 3;
/// Default of `KUBECLAW_CAPABILITY_PARKS_PER_HOUR`: parked approvals of capability-started runs one user may raise per hour.
pub const DEFAULT_CAPABILITY_PARKS_PER_HOUR: u32 = 10;
pub const MAX_AGENT_RUN_API_MAX_PER_PRINCIPAL: u32 = 20;

/// What bounds subagent runs: `max_per_turn` counts `run_agent` and `start_agent` starts of one turn, `max_deadline_seconds` clamps a
/// background run's `deadline_seconds`, `max_background` is the global cap of pending plus running background runs, and
/// `allowed_models` is `KUBECLAW_GATEWAY_ALLOWED_MODELS` plus every model routed in `KUBECLAW_MODEL_ROUTES` (a profile's `model` must be
/// the coordinator model or listed here).
/// `max_chain_depth` is `KUBECLAW_AGENT_MAX_CHAIN_DEPTH` (a `start_agent` from a turn deeper than it is refused) and `model_windows` is
/// `KUBECLAW_MODEL_CONTEXT_WINDOWS` (docs/specs/2026-11-23-v2-subagent-hardening.md D1, D5).
/// Not the admin's `AgentLimits`, which validates profile PUTs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRunLimits {
    pub max_per_turn: u32,
    pub max_deadline_seconds: u64,
    pub max_background: u32,
    /// `KUBECLAW_AGENT_MAX_PER_TASK`: running capability-started background runs one parent task may have.
    pub max_per_task: u32,
    /// `KUBECLAW_AGENT_MAX_ITERATIONS` (`1..=100`): the ceiling of a run's iteration limit.
    pub max_iterations: u32,
    pub allowed_models: Vec<String>,
    pub max_chain_depth: u32,
    /// `KUBECLAW_AGENT_MAX_RUN_DEPTH` (N2): a run is offered `run_agent` only while its `run_depth` is below this; `0` disables nesting.
    pub max_run_depth: u32,
    /// `KUBECLAW_AGENT_RUN_API_MAX_PER_PRINCIPAL`: non-terminal API runs per user.
    pub api_max_per_principal: u32,
    /// `KUBECLAW_CAPABILITY_PARKED_PER_TASK` (`1..=4`).
    pub capability_parked_per_task: u32,
    /// `KUBECLAW_CAPABILITY_PARKED_PER_USER` (`1..=20`).
    pub capability_parked_per_user: u32,
    /// `KUBECLAW_CAPABILITY_PARKS_PER_HOUR` (`1..=100`).
    pub capability_parks_per_hour: u32,
    pub model_windows: std::collections::HashMap<String, u32>,
}

impl AgentRunLimits {
    /// D5: the context window a run on `model` sizes things by: its `KUBECLAW_MODEL_CONTEXT_WINDOWS` entry, else `default`
    /// (`KUBECLAW_CONTEXT_WINDOW_TOKENS`).
    pub fn window_for(&self, model: &str, default: u32) -> u32 {
        self.model_windows.get(model).copied().unwrap_or(default)
    }

    /// The limits a capability-started run's park is checked against.
    pub fn capability_park_limits(&self) -> kubeclaw_store::approval_request::CapabilityParkLimits {
        kubeclaw_store::approval_request::CapabilityParkLimits {
            per_task: i64::from(self.capability_parked_per_task),
            per_user: i64::from(self.capability_parked_per_user),
            per_hour: i64::from(self.capability_parks_per_hour),
        }
    }
}

impl Default for AgentRunLimits {
    fn default() -> Self {
        AgentRunLimits {
            max_per_turn: DEFAULT_AGENT_MAX_PER_TURN,
            max_deadline_seconds: DEFAULT_AGENT_MAX_DEADLINE_SECONDS,
            max_background: DEFAULT_AGENT_MAX_BACKGROUND,
            max_per_task: DEFAULT_AGENT_MAX_PER_TASK,
            max_iterations: DEFAULT_AGENT_MAX_ITERATIONS,
            allowed_models: Vec::new(),
            max_chain_depth: DEFAULT_AGENT_MAX_CHAIN_DEPTH,
            max_run_depth: DEFAULT_AGENT_MAX_RUN_DEPTH,
            api_max_per_principal: DEFAULT_AGENT_RUN_API_MAX_PER_PRINCIPAL,
            capability_parked_per_task: DEFAULT_CAPABILITY_PARKED_PER_TASK,
            capability_parked_per_user: DEFAULT_CAPABILITY_PARKED_PER_USER,
            capability_parks_per_hour: DEFAULT_CAPABILITY_PARKS_PER_HOUR,
            model_windows: std::collections::HashMap::new(),
        }
    }
}

/// The ceiling of `KUBECLAW_TURN_TOOL_CONCURRENCY`; also what `with_tool_concurrency` clamps to. Eight in-flight calls of one turn
/// against a database pool of ten is the bound docs/specs/2026-11-08-v2-parallel-tool-calls.md section 7.2 accepts.
pub const MAX_TURN_TOOL_CONCURRENCY: usize = 8;

impl Default for TurnControl {
    fn default() -> Self {
        Self::new(DEFAULT_TURN_MAX)
    }
}

impl TurnControl {
    pub fn new(max_turn: Duration) -> Self {
        let activity = crate::activity::ActivityHub::new(crate::activity::ActivityConfig::default());
        TurnControl {
            inner: Mutex::new(Inner::default()),
            restart: Mutex::new(RestartPolicy::default()),
            idle: Notify::new(),
            max_turn,
            prepare_timeout: DEFAULT_PREPARE_TIMEOUT,
            inbound_drain_timeout: DEFAULT_INBOUND_DRAIN_TIMEOUT,
            approvals: super::approval::ApprovalRegistry::new().with_activity(activity.clone()),
            activity,
            approval_timeout: Duration::from_secs(super::approval::DEFAULT_APPROVAL_TIMEOUT_SECS),
            agent_run_approval: Duration::from_secs(DEFAULT_AGENT_RUN_APPROVAL_SECONDS),
            approval_max_args_bytes: super::approval::DEFAULT_APPROVAL_MAX_ARGS_BYTES,
            parked_notices: super::approval::ParkedNoticeSettings::default(),
            code_generator: super::approval::generate_code,
            tool_concurrency: crate::config::DEFAULT_TURN_TOOL_CONCURRENCY,
            capability_tool_timeout_max: Duration::from_secs(DEFAULT_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS),
            tool_rationale: true,
            sandbox_exec: false,
            sandbox_warm: SandboxWarm::default(),
            volumes: ManagedVolumes::default(),
            task_network_policies: TaskNetworkPolicies::default(),
            volume_barrier: crate::turn::volume::BARRIER_TIMEOUT,
            warm_start_wait: Duration::from_secs(120),
            agent_run_limits: AgentRunLimits::default(),
            max_running_tasks_per_principal: DEFAULT_TASK_MAX_RUNNING_PER_PRINCIPAL,
            output_rules: crate::output_rules::OutputRules::empty(),
            stt: None,
            exports: None,
            db_slots: None,
            approval_waits: std::sync::OnceLock::new(),
            instance_id: None,
            draining: std::sync::atomic::AtomicBool::new(false),
            admissions: Arc::new(AdmissionCount::default()),
            admission_pause: Mutex::new(None),
        }
    }

    /// The registry the coordinator binary builds from its parsed configuration. One function, so a test can pin that every
    /// configured bound reaches the registry (`tests/turn_tool_concurrency_wiring.rs`).
    pub fn from_config(config: &crate::config::CoordinatorConfig) -> Self {
        let control = Self::new(config.turn_max);
        control.set_restart_policy(RestartPolicy {
            recovery_max_age: Duration::from_secs(config.turn_recovery_max_age_secs),
            max_resumes: config.turn_max_resumes,
            resume_max_age: Duration::from_secs(config.turn_resume_max_age_secs),
        });
        control
            .with_approval_timeout(config.approval_timeout)
            .with_agent_run_approval(config.agent_run_approval)
            .with_approval_max_args_bytes(config.approval_max_args_bytes)
            .with_parked_notices(super::approval::ParkedNoticeSettings {
                enabled: config.parked_approval_notices,
                arguments: config.approval_notice_arguments,
                ui_url: config.approval_ui_url.clone(),
            })
            .with_tool_concurrency(config.turn_tool_concurrency)
            .with_capability_tool_timeout_max(Duration::from_secs(config.capability_tool_timeout_max_seconds))
            .with_tool_rationale(config.tool_rationale)
            .with_activity(crate::activity::ActivityHub::new(crate::activity::ActivityConfig {
                enabled: config.activity,
                retention: config.activity_retention,
            }))
            .with_sandbox_exec(config.sandbox_exec)
            .with_sandbox_warm(SandboxWarm {
                enabled: config.sandbox_warm,
                max_seconds: config.sandbox_warm_max_seconds,
                per_principal: config.sandbox_warm_per_principal,
                total: config.sandbox_warm_total,
                task_max_seconds: config.sandbox_warm_task_max_seconds,
                task_per_principal: config.sandbox_warm_task_per_principal,
            })
            .with_volumes(ManagedVolumes {
                enabled: config.volumes,
                caps: kubeclaw_store::volume::Caps {
                    per_principal: config.volume_per_principal,
                    principal_mib: config.volume_principal_max_mib,
                    total: config.volume_total,
                },
            })
            .with_task_network_policies(TaskNetworkPolicies {
                enabled: config.task_network_policies,
                deny: config.task_network_policy_deny_cidrs.clone(),
                allow: config.task_network_policy_allow_cidrs.clone(),
            })
            .with_max_running_tasks_per_principal(config.task_max_running_per_principal)
            .with_agent_run_limits(AgentRunLimits {
                max_per_turn: config.agent_max_per_turn,
                max_deadline_seconds: config.agent_max_deadline_seconds,
                max_background: config.agent_max_background,
                max_per_task: config.agent_max_per_task,
                max_iterations: config.agent_max_iterations,
                allowed_models: config.profile_allowed_models(),
                max_chain_depth: config.agent_max_chain_depth,
                max_run_depth: config.agent_max_run_depth,
                api_max_per_principal: config.agent_run_api_max_per_principal,
                capability_parked_per_task: config.capability_parked_per_task,
                capability_parked_per_user: config.capability_parked_per_user,
                capability_parks_per_hour: config.capability_parks_per_hour,
                model_windows: config.model_windows.clone(),
            })
    }

    /// Sets the subagent limits (`KUBECLAW_AGENT_MAX_PER_TURN`, `KUBECLAW_AGENT_MAX_DEADLINE_SECONDS`, `KUBECLAW_AGENT_MAX_BACKGROUND`
    /// and the gateway's allowed models). The parsers refuse out-of-range values at startup.
    pub fn with_agent_run_limits(mut self, limits: AgentRunLimits) -> Self {
        self.agent_run_limits = limits;
        self
    }

    /// Sets the per-user running-task limit (`KUBECLAW_TASK_MAX_RUNNING_PER_PRINCIPAL`).
    pub fn with_max_running_tasks_per_principal(mut self, limit: u32) -> Self {
        self.max_running_tasks_per_principal = limit;
        self
    }

    /// The per-user running-task limit, in the store's parameter type.
    pub fn max_running_tasks_per_principal(&self) -> i64 {
        i64::from(self.max_running_tasks_per_principal)
    }

    pub fn agent_run_limits(&self) -> &AgentRunLimits {
        &self.agent_run_limits
    }

    /// Replaces the activity hub (`KUBECLAW_ACTIVITY`, `KUBECLAW_ACTIVITY_RETENTION_SECS`); the approval registry feeds the new one.
    pub fn with_activity(mut self, hub: Arc<crate::activity::ActivityHub>) -> Self {
        self.approvals = std::mem::take(&mut self.approvals).with_activity(hub.clone());
        self.activity = hub;
        self
    }

    pub fn activity(&self) -> &Arc<crate::activity::ActivityHub> {
        &self.activity
    }

    /// Installs the tool output rule handle (the binary loads it before any listener opens; the admin routes reload the same one).
    pub fn with_output_rules(mut self, rules: Arc<crate::output_rules::OutputRules>) -> Self {
        self.output_rules = rules;
        self
    }

    pub fn output_rules(&self) -> &Arc<crate::output_rules::OutputRules> {
        &self.output_rules
    }

    /// Installs the speech-to-text fallback (`None` keeps the audio-needs-a-capability turn error).
    pub fn with_stt(mut self, stt: Option<Arc<super::stt::Stt>>) -> Self {
        self.stt = stt;
        self
    }

    pub fn stt(&self) -> Option<&Arc<super::stt::Stt>> {
        self.stt.as_ref()
    }

    /// Installs the run file export service (`None` keeps exports off).
    pub fn with_exports(mut self, exports: Option<Arc<crate::export::Exports>>) -> Self {
        self.exports = exports;
        self
    }

    pub fn exports(&self) -> Option<&Arc<crate::export::Exports>> {
        self.exports.as_ref()
    }

    /// Installs the database slot waiter and this replica's instance id (active mode), the owner of its maintenance rows. One setter
    /// for both, so a control never has the waiter without the id (or the reverse): either alone would silently take the single path.
    pub fn with_db_slots(
        mut self,
        slots: Arc<super::db_slots::DbSlots>,
        instance_id: uuid::Uuid,
    ) -> Self {
        self.db_slots = Some(slots);
        self.instance_id = Some(instance_id);
        self
    }

    /// Installs the approval waiters (the wiring, both modes).
    pub fn with_approval_waits(self, waits: Arc<super::approval_wait::ApprovalWaits>) -> Self {
        let _ = self.approval_waits.set(waits);
        self
    }

    /// The approval waiters the wiring installed, if any (the bus loop starts their dispatcher).
    pub fn installed_approval_waits(&self) -> Option<&Arc<super::approval_wait::ApprovalWaits>> {
        self.approval_waits.get()
    }

    /// The approval waiters: the installed set, else a poll-only set over `pool` (built once; every gate and decider of this control
    /// shares it, so a decision committed here wakes the gate here at once).
    pub fn approval_waits(&self, pool: &sqlx::PgPool) -> Arc<super::approval_wait::ApprovalWaits> {
        self.approval_waits
            .get_or_init(|| super::approval_wait::ApprovalWaits::local(pool.clone()))
            .clone()
    }

    /// The replica's instance id when the control runs in active mode (`None` in single mode).
    pub fn instance_id(&self) -> Option<uuid::Uuid> {
        self.instance_id
    }

    /// The database slot waiter; `None` in single mode.
    pub fn db_slots(&self) -> Option<&Arc<super::db_slots::DbSlots>> {
        self.db_slots.as_ref()
    }

    /// Sets whether tool definitions carry the `kubeclaw_rationale` property (`KUBECLAW_TOOL_RATIONALE`, default on).
    pub fn with_tool_rationale(mut self, on: bool) -> Self {
        self.tool_rationale = on;
        self
    }

    pub fn tool_rationale(&self) -> bool {
        self.tool_rationale
    }

    /// Sets whether `kubeclaw/sandbox_exec` may be offered (`KUBECLAW_SANDBOX_EXEC`, default off).
    pub fn with_sandbox_exec(mut self, on: bool) -> Self {
        self.sandbox_exec = on;
        self
    }

    pub fn sandbox_exec(&self) -> bool {
        self.sandbox_exec
    }

    /// Sets the warm sandbox knobs (`KUBECLAW_SANDBOX_WARM`, `_MAX_SECONDS`, `_PER_PRINCIPAL`, `_TOTAL`, `_TASK_MAX_SECONDS`, `_TASK_PER_PRINCIPAL`).
    pub fn with_sandbox_warm(mut self, warm: SandboxWarm) -> Self {
        self.sandbox_warm = warm;
        self
    }

    /// Whether warm sandboxes may run: `KUBECLAW_SANDBOX_WARM` and `KUBECLAW_SANDBOX_EXEC`.
    pub fn sandbox_warm(&self) -> bool {
        self.sandbox_warm.enabled && self.sandbox_exec
    }

    pub fn sandbox_warm_settings(&self) -> SandboxWarm {
        self.sandbox_warm
    }

    /// Sets the managed volume switch and caps (`KUBECLAW_VOLUMES`, `KUBECLAW_VOLUME_PER_PRINCIPAL`, `_PRINCIPAL_MAX_MIB`, `_TOTAL`).
    pub fn with_volumes(mut self, volumes: ManagedVolumes) -> Self {
        self.volumes = volumes;
        self
    }

    /// Sets the per-task NetworkPolicy gate and deny ranges (`KUBECLAW_TASK_NETWORK_POLICIES`, `KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS`).
    pub fn with_task_network_policies(mut self, policies: TaskNetworkPolicies) -> Self {
        self.task_network_policies = policies;
        self
    }

    /// `KUBECLAW_TASK_NETWORK_POLICIES`: whether a scoped task's profile pods run under a per-task NetworkPolicy instead of being refused.
    pub fn task_network_policies(&self) -> bool {
        self.task_network_policies.enabled
    }

    /// The ranges a per-task policy never allows: the operator's list and the built-in ones, sorted.
    pub fn task_network_policy_deny(&self) -> &[ipnet::IpNet] {
        &self.task_network_policies.deny
    }

    /// The ranges a scope's `cidr` target must equal or lie inside, sorted; empty refuses every `cidr` target.
    pub fn task_network_policy_allow(&self) -> &[ipnet::IpNet] {
        &self.task_network_policies.allow
    }

    /// `KUBECLAW_VOLUMES`: whether tools and sandboxes declaring volumes may be offered and run (the runner's probe is checked too).
    pub fn volumes_enabled(&self) -> bool {
        self.volumes.enabled
    }

    /// How long the release barrier of a call's volumes may take before they are left `busy` for the sweep (V7); 30 s unless a test shortens it.
    pub fn volume_barrier_timeout(&self) -> Duration {
        self.volume_barrier
    }

    #[doc(hidden)]
    pub fn with_volume_barrier_timeout(mut self, timeout: Duration) -> Self {
        self.volume_barrier = timeout;
        self
    }

    /// How long a warm pod start waits for the pod to run.
    pub fn warm_start_wait(&self) -> Duration {
        self.warm_start_wait
    }

    #[doc(hidden)]
    pub fn with_warm_start_wait(mut self, wait: Duration) -> Self {
        self.warm_start_wait = wait;
        self
    }

    pub fn volume_caps(&self) -> kubeclaw_store::volume::Caps {
        self.volumes.caps
    }

    /// Sets how long a tool-approval request stays pending (`KUBECLAW_APPROVAL_TIMEOUT_SECONDS`).
    pub fn with_approval_timeout(mut self, timeout: Duration) -> Self {
        self.approval_timeout = timeout;
        self
    }

    pub fn approval_timeout(&self) -> Duration {
        self.approval_timeout
    }

    /// Sets how long a parked background run's approval request stays pending (`KUBECLAW_AGENT_RUN_APPROVAL_SECONDS`).
    pub fn with_agent_run_approval(mut self, timeout: Duration) -> Self {
        self.agent_run_approval = timeout;
        self
    }

    pub fn agent_run_approval(&self) -> Duration {
        self.agent_run_approval
    }

    /// Sets the approval argument ceiling (`KUBECLAW_APPROVAL_MAX_ARGS_BYTES`); clamped to
    /// `MIN_APPROVAL_MAX_ARGS_BYTES..=MAX_APPROVAL_MAX_ARGS_BYTES`. The parser refuses an out-of-range value at startup, so the
    /// clamp only guards callers in code.
    pub fn with_approval_max_args_bytes(mut self, n: usize) -> Self {
        use super::approval::{MAX_APPROVAL_MAX_ARGS_BYTES, MIN_APPROVAL_MAX_ARGS_BYTES};
        self.approval_max_args_bytes = n.clamp(MIN_APPROVAL_MAX_ARGS_BYTES, MAX_APPROVAL_MAX_ARGS_BYTES);
        self
    }

    pub fn approval_max_args_bytes(&self) -> usize {
        self.approval_max_args_bytes
    }

    /// Sets the parked-approval notice settings (docs/specs/2026-11-25-v2-parked-approval-notices.md A6).
    pub fn with_parked_notices(mut self, s: super::approval::ParkedNoticeSettings) -> Self {
        self.parked_notices = s;
        self
    }

    /// Replaces the channel-code generator. Test seam: a constant generator makes park-time code collisions deterministic.
    pub fn with_code_generator(mut self, generator: fn() -> String) -> Self {
        self.code_generator = generator;
        self
    }

    /// A fresh channel code for a parked request's notice.
    pub fn generate_code(&self) -> String {
        (self.code_generator)()
    }

    pub fn parked_notices(&self) -> &super::approval::ParkedNoticeSettings {
        &self.parked_notices
    }

    /// Sets how many opted-in tool calls of one turn run at once (`KUBECLAW_TURN_TOOL_CONCURRENCY`); clamped to
    /// `1..=MAX_TURN_TOOL_CONCURRENCY`. The parser refuses an out-of-range value at startup, so the clamp only guards callers in code.
    pub fn with_tool_concurrency(mut self, n: usize) -> Self {
        self.tool_concurrency = n.clamp(1, MAX_TURN_TOOL_CONCURRENCY);
        self
    }

    pub fn tool_concurrency(&self) -> usize {
        self.tool_concurrency
    }

    /// Sets the operator ceiling of a capability's per-tool call timeout (`KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS`).
    pub fn with_capability_tool_timeout_max(mut self, d: Duration) -> Self {
        self.capability_tool_timeout_max = d;
        self
    }

    pub fn capability_tool_timeout_max(&self) -> Duration {
        self.capability_tool_timeout_max
    }

    /// The pending tool-approval entries, one per conversation slot.
    pub fn approvals(&self) -> &super::approval::ApprovalRegistry {
        &self.approvals
    }

    /// Overrides the PREPARE bound (tests; production uses `DEFAULT_PREPARE_TIMEOUT`).
    pub fn with_prepare_timeout(mut self, prepare_timeout: Duration) -> Self {
        self.prepare_timeout = prepare_timeout;
        self
    }

    /// Overrides the graceful-stop wait (tests; production uses `DEFAULT_INBOUND_DRAIN_TIMEOUT`).
    pub fn with_inbound_drain_timeout(mut self, timeout: Duration) -> Self {
        self.inbound_drain_timeout = timeout;
        self
    }

    /// The bound a half-closed session puts on waiting for its in-flight inbounds (#171).
    pub fn inbound_drain_timeout(&self) -> Duration {
        self.inbound_drain_timeout
    }

    /// The bound `handle_inbound_body` puts on one `Inbound`'s PREPARE phase.
    pub fn prepare_timeout(&self) -> Duration {
        self.prepare_timeout
    }

    /// Running and queued turns over every key, read under the one lock (the `kubeclaw_turns_in_flight` and
    /// `kubeclaw_turn_queue_depth` gauges). A running turn that is ending still counts as running until its guard drops.
    pub fn counts(&self) -> TurnCounts {
        let inner = self.lock();
        let (mut running, mut queued) = (0, 0);
        for slot in inner.slots.values() {
            running += usize::from(slot.running.is_some());
            queued += slot.queue.len();
        }
        let waiting = self.db_slots.as_ref().map_or(0, |d| d.waiting());
        TurnCounts { queued: queued + waiting, running }
    }

    /// The wall-clock turn deadline `run_turn` applies (spec D13).
    pub fn max_turn(&self) -> Duration {
        self.max_turn
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // A panic while holding the lock must not wedge every conversation.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Admits a message: runs now (idle key), queues FIFO (busy key, room), or is a
    /// duplicate / busy refusal. One lock, so the duplicate check and the insert are atomic.
    pub fn enter(self: &Arc<Self>, key: SlotKey, adm: Admission) -> Entered {
        self.admit(key, adm, true, true)
    }

    /// `enter` for a queued inbound turn found by restart recovery (docs/specs/2026-11-30-v2-durable-turns.md T6): it was admitted once
    /// already, so the per-owner queue cap does not apply; the per-key FIFO and its cap of `MAX_QUEUED_PER_KEY` do (`Busy(QueueFull)`).
    /// An idle key returns `Running`: the caller handles both outcomes.
    pub fn enter_recovered(self: &Arc<Self>, key: SlotKey, adm: Admission) -> Entered {
        self.admit(key, adm, true, false)
    }

    /// Whether `turn_id` is a turn this scheduler knows (running or queued): the orphan sweep's "live set".
    pub fn is_live(&self, turn_id: &str) -> bool {
        self.lock().by_turn.contains_key(turn_id)
    }

    /// The ids of every turn this scheduler knows (running or queued), for the orphan sweep's listing.
    pub fn live_ids(&self) -> Vec<String> {
        self.lock().by_turn.keys().cloned().collect()
    }

    /// Whether a turn holds `key`'s slot right now.
    pub fn key_busy(&self, key: &SlotKey) -> bool {
        self.lock().slots.get(key).is_some_and(|s| s.running.is_some())
    }

    /// The scheduler's admission: never waits, never queues. `None` = the key is busy.
    pub fn try_start(self: &Arc<Self>, key: SlotKey, adm: Admission) -> Option<SlotGuard> {
        match self.admit(key, adm, false, true) {
            Entered::Running(guard) => Some(guard),
            _ => None,
        }
    }

    /// A turn the database already granted (`running` row, active mode): no duplicate check, no caps. Its slot may still be held by a
    /// local turn that just ended, so it queues behind it (FIFO) without a second row. `Running` or `Queued`, or `Shutdown`.
    pub fn enter_granted(self: &Arc<Self>, key: SlotKey, adm: Admission) -> Entered {
        self.admit_with(key, adm, Mode::Granted)
    }

    fn admit(self: &Arc<Self>, key: SlotKey, adm: Admission, may_queue: bool, owner_cap: bool) -> Entered {
        self.admit_with(key, adm, Mode::Fresh { may_queue, owner_cap })
    }

    fn admit_with(self: &Arc<Self>, key: SlotKey, adm: Admission, mode: Mode) -> Entered {
        let (may_queue, owner_cap, granted) = match mode {
            Mode::Fresh { may_queue, owner_cap } => (may_queue, owner_cap, false),
            Mode::Granted => (true, false, true),
        };
        let now = Utc::now();
        let mut inner = self.lock();
        if inner.shut_down {
            return Entered::Shutdown;
        }
        if let (false, Some(k), Some(slot)) = (granted, adm.idempotency_key.as_deref(), inner.slots.get(&key)) {
            if slot.has_key(k) {
                return Entered::Duplicate;
            }
        }
        let Admission {
            turn_id,
            owner,
            idempotency_key,
        } = adm;
        debug_assert!(
            !inner.by_turn.contains_key(&turn_id),
            "turn id {turn_id} admitted twice"
        );
        let seq = inner.next_seq;
        inner.next_seq += 1;
        let busy = inner.slots.get(&key).is_some_and(|s| s.running.is_some());
        if !busy {
            inner.by_turn.insert(turn_id.clone(), key.clone());
            inner.slots.entry(key.clone()).or_default().running = Some(Running {
                seq,
                turn_id: turn_id.clone(),
                owner,
                idem: idempotency_key,
                enqueued_at: now,
                started_at: now,
                cancel: CancellationToken::new(),
                cancelled_by: None,
                ending: false,
            });
            drop(inner);
            return Entered::Running(SlotGuard {
                control: self.clone(),
                key,
                turn_id,
            });
        }
        let queued_len = inner.slots.get(&key).map_or(0, |s| s.queue.len());
        let owner_queued = inner
            .slots
            .get(&key)
            .map_or(0, |s| s.queue.iter().filter(|q| q.owner == owner).count());
        if !may_queue {
            return Entered::Busy(BusyReason::Busy);
        }
        if !granted && queued_len >= MAX_QUEUED_PER_KEY {
            return Entered::Busy(BusyReason::QueueFull);
        }
        if owner_cap && owner_queued >= MAX_QUEUED_PER_OWNER {
            return Entered::Busy(BusyReason::OwnerCap);
        }
        let (grant, rx) = oneshot::channel();
        inner.by_turn.insert(turn_id.clone(), key.clone());
        if let Some(slot) = inner.slots.get_mut(&key) {
            slot.queue.push_back(Queued {
                seq,
                turn_id: turn_id.clone(),
                owner,
                idem: idempotency_key,
                enqueued_at: now,
                grant,
            });
        }
        drop(inner);
        Entered::Queued(Waiter {
            rx,
            _entry: WaiterEntry {
                control: self.clone(),
                turn_id,
            },
        })
    }

    /// Called by `SlotGuard::drop`. Pops the next queued message under the lock, drops the
    /// lock, THEN hands it a fresh guard (a failed hand-off drops that guard, which
    /// re-enters this function with the lock free).
    fn release(self: &Arc<Self>, key: &SlotKey, turn_id: &str) {
        let next = {
            let mut inner = self.lock();
            inner.by_turn.remove(turn_id);
            let Some(slot) = inner.slots.get_mut(key) else {
                tracing::error!(turn_id, "slot guard dropped for a key with no slot");
                debug_assert!(false, "slot guard dropped for a key with no slot");
                return;
            };
            match slot.running.take() {
                Some(r) if r.turn_id == turn_id => {}
                other => {
                    // Not this turn's slot (cannot happen): put it back untouched, loudly.
                    slot.running = other;
                    tracing::error!(turn_id, "slot guard dropped but the key runs another turn");
                    debug_assert!(false, "slot guard dropped but the key runs another turn");
                    return;
                }
            }
            let next = slot.queue.pop_front();
            match next {
                Some(q) => {
                    slot.running = Some(Running {
                        seq: q.seq,
                        turn_id: q.turn_id.clone(),
                        owner: q.owner,
                        idem: q.idem,
                        enqueued_at: q.enqueued_at,
                        started_at: Utc::now(),
                        // A queued turn is never cancelled through a token (a cancel removes the
                        // entry and sends `Denied`); its token exists from promotion on.
                        cancel: CancellationToken::new(),
                        cancelled_by: None,
                        ending: false,
                    });
                    Some((q.turn_id, q.grant))
                }
                None => {
                    inner.slots.remove(key);
                    None
                }
            }
        };
        match next {
            Some((next_turn, grant)) => {
                let guard = SlotGuard {
                    control: self.clone(),
                    key: key.clone(),
                    turn_id: next_turn,
                };
                // A dead receiver returns the guard in `Err(Ok(guard))`: dropping it
                // releases the slot onward (bounded by the queue length).
                if let Err(Ok(guard)) = grant.send(Ok(guard)) {
                    drop(guard);
                }
            }
            None => self.idle.notify_waiters(),
        }
    }

    fn remove_queued(&self, turn_id: &str) {
        let mut inner = self.lock();
        let Some(key) = inner.by_turn.get(turn_id).cloned() else {
            return;
        };
        let removed = inner.slots.get_mut(&key).and_then(|s| {
            let pos = s.queue.iter().position(|q| q.turn_id == turn_id)?;
            s.queue.remove(pos)
        });
        if removed.is_some() {
            inner.by_turn.remove(turn_id);
        }
    }

    /// Channel cancel (spec D9, D11): cancels the running turn of `key` if `owner` owns it,
    /// and removes every queued message of `key` that `owner` owns (each waiter is told
    /// `Denied::Cancelled`). A turn that is already ending, or already cancelled, is not
    /// counted: the caller then answers `nothing_to_cancel`.
    pub fn cancel_for_owner(&self, key: &SlotKey, owner: &Owner, by: Canceller) -> CancelReport {
        let mut inner = self.lock();
        let mut report = CancelReport::default();
        let mut gone: Vec<String> = Vec::new();
        if let Some(slot) = inner.slots.get_mut(key) {
            if let Some(r) = slot.running.as_mut() {
                if r.owner == *owner && r.begin_cancel(&by) {
                    report.running = true;
                }
            }
            let mut keep = VecDeque::with_capacity(slot.queue.len());
            for q in slot.queue.drain(..) {
                if q.owner == *owner {
                    gone.push(q.turn_id.clone());
                    // The send only carries `Denied`, never a guard: safe under the lock.
                    let _ = q.grant.send(Err(Denied::Cancelled(by.clone())));
                    report.queued += 1;
                } else {
                    keep.push_back(q);
                }
            }
            slot.queue = keep;
        }
        for id in gone {
            inner.by_turn.remove(&id);
        }
        report
    }

    /// Conversation erase (#50): cancels the running turn of `key` and removes EVERY queued message of `key`, whatever
    /// its owner (no owner filter, unlike `cancel_for_owner`). Each queued waiter is told `Denied::Cancelled(by)`, so a
    /// queued message can never run later and recreate the conversation. A turn already ending or already cancelled is
    /// not counted. Returns the cancelled turn ids, the running one first. The caller still has to wait for the running
    /// turn's guard to drop (`try_start`) before touching the store.
    pub fn cancel_key(&self, key: &SlotKey, by: Canceller) -> Vec<String> {
        let mut inner = self.lock();
        let mut cancelled: Vec<String> = Vec::new();
        let mut gone: Vec<String> = Vec::new();
        if let Some(slot) = inner.slots.get_mut(key) {
            if let Some(r) = slot.running.as_mut() {
                if r.begin_cancel(&by) {
                    cancelled.push(r.turn_id.clone());
                }
            }
            for q in slot.queue.drain(..) {
                gone.push(q.turn_id.clone());
                cancelled.push(q.turn_id.clone());
                // The send only carries `Denied`, never a guard: safe under the lock.
                let _ = q.grant.send(Err(Denied::Cancelled(by.clone())));
            }
        }
        for id in gone {
            inner.by_turn.remove(&id);
        }
        cancelled
    }

    /// Principal erase (#52, D21): cancels every running and queued turn owned by `principal`, on every slot. In-memory and
    /// complete only because the coordinator is a single replica (risk 169). Returns the cancelled turn ids, running
    /// first per slot. A turn already ending or cancelled is not counted. The caller still waits on the slot guards
    /// (`try_start`) before touching the store.
    pub fn cancel_principal(&self, principal: PrincipalId, by: Canceller) -> Vec<String> {
        let mut inner = self.lock();
        let mut cancelled: Vec<String> = Vec::new();
        let mut gone: Vec<String> = Vec::new();
        for slot in inner.slots.values_mut() {
            if let Some(r) = slot.running.as_mut() {
                if r.owner.principal() == principal && r.begin_cancel(&by) {
                    cancelled.push(r.turn_id.clone());
                }
            }
            let mut keep = VecDeque::with_capacity(slot.queue.len());
            for q in slot.queue.drain(..) {
                if q.owner.principal() == principal {
                    gone.push(q.turn_id.clone());
                    cancelled.push(q.turn_id.clone());
                    // The send only carries `Denied`, never a guard: safe under the lock.
                    let _ = q.grant.send(Err(Denied::Cancelled(by.clone())));
                } else {
                    keep.push_back(q);
                }
            }
            slot.queue = keep;
        }
        for id in gone {
            inner.by_turn.remove(&id);
        }
        cancelled
    }

    /// Admin cancel by turn id (spec D12): no owner check.
    pub fn cancel_turn(&self, turn_id: &str, by: Canceller) -> TurnCancel {
        let mut inner = self.lock();
        let Some(key) = inner.by_turn.get(turn_id).cloned() else {
            return TurnCancel::NotFound;
        };
        let Some(slot) = inner.slots.get_mut(&key) else {
            return TurnCancel::NotFound;
        };
        if let Some(r) = slot.running.as_mut() {
            if r.turn_id == turn_id {
                if r.ending {
                    return TurnCancel::NotFound;
                }
                return if r.begin_cancel(&by) {
                    TurnCancel::Running
                } else {
                    TurnCancel::AlreadyCancelling
                };
            }
        }
        let removed = slot
            .queue
            .iter()
            .position(|q| q.turn_id == turn_id)
            .and_then(|pos| slot.queue.remove(pos));
        match removed {
            Some(q) => {
                let _ = q.grant.send(Err(Denied::Cancelled(by)));
                inner.by_turn.remove(turn_id);
                TurnCancel::Queued
            }
            None => TurnCancel::NotFound,
        }
    }

    /// The token `run_turn` races its body against. `None` = this turn holds no slot
    /// (a direct `run_turn` call): it cannot be cancelled, and `run_turn` says so by
    /// racing a future that never resolves, not by inventing a token.
    pub fn running_token(&self, turn_id: &str) -> Option<CancellationToken> {
        let inner = self.lock();
        let key = inner.by_turn.get(turn_id)?;
        let r = inner.slots.get(key)?.running.as_ref()?;
        (r.turn_id == turn_id).then(|| r.cancel.clone())
    }

    /// Called by `run_turn` the moment its race resolves. Marks the turn
    /// `ending` (a later cancel reports nothing) and says whether a cancel had already
    /// been RECORDED: a recorded cancel is always honoured. An unregistered turn is
    /// `Natural` (nothing could have cancelled it).
    pub fn begin_end(&self, turn_id: &str) -> EndDecision {
        let mut inner = self.lock();
        let Some(key) = inner.by_turn.get(turn_id).cloned() else {
            return EndDecision::Natural;
        };
        let Some(r) = inner
            .slots
            .get_mut(&key)
            .and_then(|s| s.running.as_mut())
            .filter(|r| r.turn_id == turn_id)
        else {
            return EndDecision::Natural;
        };
        r.ending = true;
        match &r.cancelled_by {
            Some(by) => EndDecision::Cancelled(by.clone()),
            None => EndDecision::Natural,
        }
    }

    /// Running then queued turns, oldest first (the admin view).
    pub fn snapshot(&self) -> Vec<TurnInfo> {
        let inner = self.lock();
        let mut out: Vec<(u64, TurnInfo)> = Vec::new();
        for (key, slot) in &inner.slots {
            if let Some(r) = &slot.running {
                out.push((
                    r.seq,
                    TurnInfo {
                        turn_id: r.turn_id.clone(),
                        key: key.clone(),
                        principal: r.owner.principal(),
                        state: TurnState::Running,
                        enqueued_at: r.enqueued_at,
                        started_at: Some(r.started_at),
                        cancelling: r.cancel.is_cancelled(),
                    },
                ));
            }
            for q in &slot.queue {
                out.push((
                    q.seq,
                    TurnInfo {
                        turn_id: q.turn_id.clone(),
                        key: key.clone(),
                        principal: q.owner.principal(),
                        state: TurnState::Queued,
                        enqueued_at: q.enqueued_at,
                        started_at: None,
                        cancelling: false,
                    },
                ));
            }
        }
        out.sort_by_key(|(seq, _)| *seq);
        out.into_iter().map(|(_, info)| info).collect()
    }

    /// Process shutdown (spec D14): every QUEUED message's waiter is told `Denied::Shutdown`
    /// (its task ends it with a generic terminal End instead of leaving the adapter's Start
    /// orphaned); running turns are untouched. Senders are only dropped HERE or by a waiter's own
    /// drop, so `Waiter::wait` can never observe a vanished sender while it waits.
    pub fn shutdown(&self) {
        let mut inner = self.lock();
        inner.shut_down = true;
        let mut gone: Vec<String> = Vec::new();
        for slot in inner.slots.values_mut() {
            for q in slot.queue.drain(..) {
                gone.push(q.turn_id.clone());
                // Only `Denied` travels under the lock, never a guard.
                let _ = q.grant.send(Err(Denied::Shutdown));
            }
        }
        for id in gone {
            inner.by_turn.remove(&id);
        }
        drop(inner);
        // Waiters of the database slot see the flag on their next pass; wake them now.
        if let Some(d) = &self.db_slots {
            d.wake_all();
        }
    }

    /// Sets the restart bounds (see [`RestartPolicy`]).
    pub fn set_restart_policy(&self, policy: RestartPolicy) {
        *self.restart.lock().unwrap_or_else(|e| e.into_inner()) = policy;
    }

    /// The restart bounds.
    pub fn restart_policy(&self) -> RestartPolicy {
        *self.restart.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether `shutdown` ran: the shutdown flag of docs/specs/2026-12-01-v2-turn-resume.md section 11 (a cut turn's row stays `running`).
    pub fn is_shut_down(&self) -> bool {
        self.lock().shut_down
    }

    /// Starts the drain (HA-D22): from now on `is_draining` is true. Idempotent; running turns and queued waiters are untouched.
    pub fn begin_drain(&self) {
        self.draining.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(d) = &self.db_slots {
            d.wake_all();
        }
    }

    pub fn is_draining(&self) -> bool {
        self.draining.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The channel instances that have a running turn here (their sessions stay open through a drain).
    pub fn running_instances(&self) -> HashSet<String> {
        let inner = self.lock();
        inner
            .slots
            .iter()
            .filter(|(_, slot)| slot.running.is_some())
            .map(|(key, _)| key.channel_instance.clone())
            .collect()
    }

    /// Counts one admission as in flight until the guard drops. Taken BEFORE the drain flag is read, so an admission that read "not
    /// draining" is always counted by the time `admissions_settled` is asked.
    pub fn admissions_in_flight(&self) -> AdmissionGuard {
        self.admissions.in_flight.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        AdmissionGuard(self.admissions.clone())
    }

    /// Resolves once no admission holds a guard.
    pub async fn admissions_settled(&self) {
        loop {
            let notified = self.admissions.settled.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.admissions.in_flight.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                return;
            }
            self.admissions.parked.notify_one();
            notified.await;
        }
    }

    /// Test signal: resolves once `admissions_settled` has parked waiting for an admission (the drain is at that wait).
    #[doc(hidden)]
    pub async fn admissions_settle_parked(&self) {
        self.admissions.parked.notified().await;
    }

    /// Test hook: the next admission stops before its transaction commits. Returns `(reached, release)`: `reached` is notified when an
    /// admission is parked at the point, and the admission continues once `release` is notified (both use `notify_one`).
    #[doc(hidden)]
    pub fn pause_admission_before_commit(&self) -> (Arc<Notify>, Arc<Notify>) {
        let (reached, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        *self.admission_pause.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(AdmissionPause { reached: reached.clone(), release: release.clone() });
        (reached, release)
    }

    /// The pause point of [`Self::pause_admission_before_commit`]; a no-op unless a test armed it (once).
    pub(crate) async fn admission_pause_point(&self) {
        let pause = self.admission_pause.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(p) = pause {
            p.reached.notify_one();
            p.release.notified().await;
        }
    }

    fn is_busy(&self, key: &SlotKey) -> bool {
        self.lock().slots.contains_key(key)
    }

    /// Resolves once `key` has no running turn and no queue. (`#[doc(hidden)]` users:
    /// tests, which need "the detached scheduled turn finished" without a sleep.)
    #[doc(hidden)]
    pub async fn wait_idle(&self, key: &SlotKey) {
        loop {
            let notified = self.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self.is_busy(key) {
                return;
            }
            notified.await;
        }
    }

    /// `true` the first time a schedule is deferred in an episode (the caller logs once).
    pub fn note_deferred(&self, schedule: uuid::Uuid) -> bool {
        self.lock().deferred.insert(schedule)
    }

    pub fn clear_deferred(&self, schedule: uuid::Uuid) {
        self.lock().deferred.remove(&schedule);
    }

    /// Drops deferral markers of schedules that are no longer due (cancelled, failed).
    pub fn retain_deferred(&self, due: &HashSet<uuid::Uuid>) {
        self.lock().deferred.retain(|id| due.contains(id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_network_policy_allow_returns_what_was_set() {
        let control = TurnControl::new(Duration::from_secs(60));
        assert!(control.task_network_policy_allow().is_empty());
        let allow: Vec<ipnet::IpNet> = vec!["192.0.2.0/24".parse().unwrap()];
        let control = control.with_task_network_policies(TaskNetworkPolicies { enabled: true, deny: Vec::new(), allow: allow.clone() });
        assert_eq!(control.task_network_policy_allow(), allow.as_slice());
        let config = crate::config::CoordinatorConfig::from_lookup(&|k| {
            let v = match k {
                "KUBECLAW_DATABASE_URL" => "postgres://u:p@postgres:5432/k",
                "KUBECLAW_NAMESPACE" => "ns",
                "KUBECLAW_CATALOG_PATH" => "/c.json",
                "KUBECLAW_KEYRING_PATH" => "/k.json",
                "KUBECLAW_BROKER_ANTHROPIC_BASE_URL" => "http://b/anthropic",
                "KUBECLAW_RESTRICTED_DNS_IP" => "10.0.0.1",
                "KUBECLAW_WORKSPACE_INIT_IMAGE" => "img",
                "KUBECLAW_TASK_NETWORK_POLICY_ALLOW_CIDRS" => "198.51.100.0/24,192.0.2.0/24",
                _ => return None,
            };
            Some(v.into())
        })
        .unwrap();
        let want: Vec<ipnet::IpNet> = vec!["192.0.2.0/24".parse().unwrap(), "198.51.100.0/24".parse().unwrap()];
        assert_eq!(TurnControl::from_config(&config).task_network_policy_allow(), want.as_slice());
    }

    #[test]
    fn task_network_policies_are_off_with_no_deny_ranges_until_set() {
        let control = TurnControl::new(Duration::from_secs(60));
        assert!(!control.task_network_policies() && control.task_network_policy_deny().is_empty());
        let deny: Vec<ipnet::IpNet> = vec!["10.0.0.0/8".parse().unwrap()];
        let control = control.with_task_network_policies(TaskNetworkPolicies { enabled: true, deny: deny.clone(), allow: Vec::new() });
        assert!(control.task_network_policies());
        assert_eq!(control.task_network_policy_deny(), deny.as_slice());
    }

    #[test]
    fn sandbox_warm_defaults_carry_the_task_knobs() {
        let warm = SandboxWarm::default();
        assert_eq!((warm.task_max_seconds, warm.task_per_principal), (86_400, 4));
        let control = TurnControl::default();
        assert_eq!(control.warm_start_wait(), Duration::from_secs(120));
        let control = control.with_warm_start_wait(Duration::from_millis(50));
        assert_eq!(control.warm_start_wait(), Duration::from_millis(50));
    }

    fn secs(n: i64) -> chrono::Duration {
        chrono::Duration::seconds(n)
    }

    #[test]
    fn the_queued_gate_needs_a_max_age_above_the_margin_and_a_young_enough_row() {
        let max = |n| Duration::from_secs(n);
        // Max age 0 or at most 120 s: never left.
        assert!(!queued_survives_restart(max(0), secs(0)));
        assert!(!queued_survives_restart(max(60), secs(0)));
        assert!(!queued_survives_restart(max(120), secs(0)));
        // 121 s: only a row of age 0 or 1 s.
        assert!(queued_survives_restart(max(121), secs(1)));
        assert!(!queued_survives_restart(max(121), secs(2)));
        // 900 s: exactly at the margin (780 s) is left, one second more is not.
        assert!(queued_survives_restart(max(900), secs(0)));
        assert!(queued_survives_restart(max(900), secs(780)));
        assert!(!queued_survives_restart(max(900), secs(781)));
    }

    #[test]
    fn the_drain_gate_is_false_when_any_one_of_its_conditions_is_false() {
        let max = Duration::from_secs(3600);
        let gate = |shut, acks, buffered, max_resumes, count, age| {
            drain_end_left_for_resend(shut, acks, buffered, max_resumes, count, max, secs(age))
        };
        assert!(gate(true, false, true, 3, 0, 10));
        assert!(!gate(false, false, true, 3, 0, 10), "not shutting down");
        assert!(!gate(true, true, true, 3, 0, 10), "an acks instance");
        assert!(!gate(true, false, false, 3, 0, 10), "the End was not only buffered");
        assert!(!gate(true, false, true, 0, 0, 10), "max_resumes 0");
        assert!(!gate(true, false, true, 3, 3, 10), "resumes exhausted");
        assert!(gate(true, false, true, 3, 2, 10), "one resume left");
        assert!(gate(true, false, true, 3, 0, 3480), "exactly at the margin");
        assert!(!gate(true, false, true, 3, 0, 3481), "too old");
        assert!(!drain_end_left_for_resend(true, false, true, 3, 0, Duration::from_secs(120), secs(0)));
    }

    #[test]
    fn default_turn_control_has_an_enabled_hub() {
        let c = TurnControl::default();
        assert!(c.activity().enabled());
        assert_eq!(c.activity().retention(), Duration::from_secs(900));
        let hub = crate::activity::ActivityHub::new(crate::activity::ActivityConfig { enabled: false, ..Default::default() });
        let c = TurnControl::default().with_activity(hub.clone());
        assert!(Arc::ptr_eq(c.activity(), &hub));
        assert!(!c.activity().enabled());
    }

    #[test]
    fn output_rules_default_to_empty_and_can_be_replaced() {
        let c = TurnControl::default();
        assert_eq!(c.output_rules().generation(), 0);
        let rules = crate::output_rules::OutputRules::empty();
        let c = c.with_output_rules(rules.clone());
        assert!(Arc::ptr_eq(c.output_rules(), &rules));
    }

    #[test]
    fn tool_rationale_defaults_on_and_with_tool_rationale_switches_it() {
        assert!(TurnControl::default().tool_rationale());
        assert!(!TurnControl::default().with_tool_rationale(false).tool_rationale());
    }

    #[test]
    fn from_config_feeds_run_admission_the_gateway_list_plus_routed_models() {
        let mut config = crate::config::CoordinatorConfig::from_lookup(&|k| {
            let v = match k {
                "KUBECLAW_DATABASE_URL" => "postgres://u:p@postgres:5432/k",
                "KUBECLAW_NAMESPACE" => "ns",
                "KUBECLAW_CATALOG_PATH" => "/c.json",
                "KUBECLAW_KEYRING_PATH" => "/k.json",
                "KUBECLAW_BROKER_ANTHROPIC_BASE_URL" => "http://b/anthropic",
                "KUBECLAW_RESTRICTED_DNS_IP" => "10.0.0.1",
                "KUBECLAW_WORKSPACE_INIT_IMAGE" => "img",
                "KUBECLAW_GATEWAY_ALLOWED_MODELS" => "g1",
                "KUBECLAW_LLM_PROVIDERS" => "openai=openai_chat:chat",
                "KUBECLAW_MODEL_ROUTES" => "routed-model=openai;g1=openai",
                _ => return None,
            };
            Some(v.into())
        })
        .unwrap();
        assert_eq!(TurnControl::from_config(&config).agent_run_limits().allowed_models, ["g1", "routed-model"]);
        config.llm = Default::default();
        assert_eq!(TurnControl::from_config(&config).agent_run_limits().allowed_models, ["g1"]);
    }

    #[test]
    fn capability_park_limits_maps_the_three_fields() {
        let l = AgentRunLimits { capability_parked_per_task: 2, capability_parked_per_user: 7, capability_parks_per_hour: 40, ..Default::default() };
        let p = l.capability_park_limits();
        assert_eq!((p.per_task, p.per_user, p.per_hour), (2, 7, 40));
        let d = AgentRunLimits::default().capability_park_limits();
        assert_eq!((d.per_task, d.per_user, d.per_hour), (1, 3, 10));
    }

    #[test]
    fn the_running_task_limit_defaults_to_the_store_limit_and_follows_the_builder() {
        let d = TurnControl::default();
        assert_eq!(d.max_running_tasks_per_principal(), kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL);
        assert_eq!(d.with_max_running_tasks_per_principal(7).max_running_tasks_per_principal(), 7);
    }

    #[test]
    fn agent_run_limits_default_and_builder() {
        let d = TurnControl::default();
        assert_eq!(d.agent_run_limits(), &AgentRunLimits { max_per_turn: 8, max_deadline_seconds: 3600, max_background: 50, max_per_task: 4, max_iterations: 25, allowed_models: vec![], max_chain_depth: 3, max_run_depth: 1, api_max_per_principal: 5, capability_parked_per_task: 1, capability_parked_per_user: 3, capability_parks_per_hour: 10, model_windows: Default::default() });
        let l = AgentRunLimits { max_per_turn: 2, max_deadline_seconds: 60, max_background: 3, max_per_task: 2, max_iterations: 10, allowed_models: vec!["m".into()], max_chain_depth: 1, max_run_depth: 0, api_max_per_principal: 2, capability_parked_per_task: 2, capability_parked_per_user: 4, capability_parks_per_hour: 20, model_windows: [("m".to_string(), 64_000)].into() };
        assert_eq!(TurnControl::default().with_agent_run_limits(l.clone()).agent_run_limits(), &l);
    }

    #[test]
    fn capability_tool_timeout_max_defaults_to_120_and_comes_from_config() {
        assert_eq!(TurnControl::default().capability_tool_timeout_max(), Duration::from_secs(120));
        let config = crate::config::CoordinatorConfig::from_lookup(&|k| {
            let v = match k {
                "KUBECLAW_DATABASE_URL" => "postgres://u:p@postgres:5432/k",
                "KUBECLAW_NAMESPACE" => "ns",
                "KUBECLAW_CATALOG_PATH" => "/c.json",
                "KUBECLAW_KEYRING_PATH" => "/k.json",
                "KUBECLAW_BROKER_ANTHROPIC_BASE_URL" => "http://b/anthropic",
                "KUBECLAW_RESTRICTED_DNS_IP" => "10.0.0.1",
                "KUBECLAW_WORKSPACE_INIT_IMAGE" => "img",
                "KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS" => "900",
                "KUBECLAW_AGENT_MAX_ITERATIONS" => "40",
                _ => return None,
            };
            Some(v.into())
        })
        .unwrap();
        let control = TurnControl::from_config(&config);
        assert_eq!(control.capability_tool_timeout_max(), Duration::from_secs(900));
        assert_eq!(control.agent_run_limits().max_iterations, 40);
    }

    #[test]
    fn tool_concurrency_defaults_to_4_and_with_tool_concurrency_clamps() {
        assert_eq!(TurnControl::default().tool_concurrency(), 4);
        assert_eq!(MAX_TURN_TOOL_CONCURRENCY, 8);
        assert_eq!(TurnControl::default().with_tool_concurrency(2).tool_concurrency(), 2);
        assert_eq!(TurnControl::default().with_tool_concurrency(8).tool_concurrency(), 8);
        assert_eq!(TurnControl::default().with_tool_concurrency(0).tool_concurrency(), 1, "clamped up to 1");
        assert_eq!(TurnControl::default().with_tool_concurrency(9).tool_concurrency(), 8, "clamped down to 8");
        assert_eq!(TurnControl::default().with_tool_concurrency(usize::MAX).tool_concurrency(), 8);
        // the other bounds are untouched by it
        let c = TurnControl::default().with_tool_concurrency(3);
        assert_eq!(c.approval_timeout(), Duration::from_secs(super::super::approval::DEFAULT_APPROVAL_TIMEOUT_SECS));
    }

    #[test]
    fn approval_max_args_bytes_defaults_and_clamps() {
        assert_eq!(TurnControl::default().approval_max_args_bytes(), 4000);
        assert_eq!(TurnControl::default().with_approval_max_args_bytes(8000).approval_max_args_bytes(), 8000);
        assert_eq!(TurnControl::default().with_approval_max_args_bytes(1).approval_max_args_bytes(), 1000);
        assert_eq!(TurnControl::default().with_approval_max_args_bytes(1 << 20).approval_max_args_bytes(), 32768);
    }

    #[test]
    fn the_prepare_bound_defaults_to_thirty_seconds_and_can_be_overridden() {
        assert_eq!(
            TurnControl::default().prepare_timeout(),
            DEFAULT_PREPARE_TIMEOUT
        );
        assert_eq!(DEFAULT_PREPARE_TIMEOUT, Duration::from_secs(30));
        let c = TurnControl::default().with_prepare_timeout(Duration::from_millis(5));
        assert_eq!(c.prepare_timeout(), Duration::from_millis(5));
    }

    fn p(n: u128) -> PrincipalId {
        PrincipalId(uuid::Uuid::from_u128(n))
    }

    fn adm(id: &str, who: u128, idem: Option<&str>) -> Admission {
        Admission {
            turn_id: id.to_string(),
            owner: Owner::new(p(who), ""),
            idempotency_key: idem.map(str::to_string),
        }
    }

    fn key() -> SlotKey {
        SlotKey::new("chan", "conv")
    }

    fn running(e: Entered) -> SlotGuard {
        match e {
            Entered::Running(g) => g,
            _ => panic!("expected Running"),
        }
    }

    fn queued(e: Entered) -> Waiter {
        match e {
            Entered::Queued(w) => w,
            _ => panic!("expected Queued"),
        }
    }

    #[tokio::test]
    async fn counts_sum_running_and_queued_turns_over_every_key() {
        let c = Arc::new(TurnControl::default());
        assert_eq!(c.counts(), TurnCounts { queued: 0, running: 0 });
        let g1 = running(c.enter(key(), adm("t1", 1, None)));
        let _w2 = queued(c.enter(key(), adm("t2", 1, None)));
        let _w3 = queued(c.enter(key(), adm("t3", 1, None)));
        let other = SlotKey::new("chan", "other");
        let _g4 = running(c.enter(other.clone(), adm("t4", 1, None)));
        let _w5 = queued(c.enter(other, adm("t5", 1, None)));
        assert_eq!(c.counts(), TurnCounts { queued: 3, running: 2 });
        drop(g1);
        // t2 was handed the slot: one fewer queued, still two running.
        assert_eq!(c.counts(), TurnCounts { queued: 2, running: 2 });
    }

    #[tokio::test]
    async fn a_second_turn_in_one_conversation_queues_and_runs_after_the_first_in_fifo_order() {
        let c = Arc::new(TurnControl::default());
        let g1 = running(c.enter(key(), adm("t1", 1, None)));
        let w2 = queued(c.enter(key(), adm("t2", 1, None)));
        let w3 = queued(c.enter(key(), adm("t3", 1, None)));
        // Positive control: another conversation is independent and runs now.
        let other = running(c.enter(SlotKey::new("chan", "other"), adm("t9", 1, None)));

        drop(g1);
        let g2 = w2.wait().await.expect("t2 is granted the slot");
        assert_eq!(g2.turn_id(), "t2");
        let still_queued = c
            .snapshot()
            .iter()
            .filter(|t| t.state == TurnState::Queued)
            .count();
        assert_eq!(still_queued, 1, "t3 is still waiting behind t2");
        drop(g2);
        let g3 = w3.wait().await.expect("t3 is granted the slot");
        assert_eq!(g3.turn_id(), "t3");
        drop((g3, other));
        tokio::time::timeout(Duration::from_secs(5), c.wait_idle(&key()))
            .await
            .expect("the key went idle");
        assert!(c.snapshot().is_empty());
    }

    #[tokio::test]
    async fn the_queue_holds_eight_and_the_ninth_is_busy() {
        let c = Arc::new(TurnControl::default());
        let _g = running(c.enter(key(), adm("run", 1, None)));
        let mut waiters = Vec::new();
        // Two owners, four each: the whole key cap, within every owner's own cap.
        for i in 0..MAX_QUEUED_PER_KEY {
            let who = 1 + (i as u128 % 2);
            // Positive control: each of the first eight is accepted.
            waiters.push(queued(c.enter(key(), adm(&format!("q{i}"), who, None))));
        }
        assert!(matches!(
            c.enter(key(), adm("q-overflow", 3, None)),
            Entered::Busy(BusyReason::QueueFull)
        ));
        // The running turn is not counted against the cap, and the refused one stored nothing.
        assert_eq!(c.snapshot().len(), 1 + MAX_QUEUED_PER_KEY);
        drop(waiters);
    }

    #[tokio::test]
    async fn one_owner_holds_at_most_four_queue_slots_and_the_others_still_queue() {
        let c = Arc::new(TurnControl::default());
        // The running turn is owner 1's and does NOT count against its four queue slots.
        let _g = running(c.enter(key(), adm("run", 1, None)));
        let mut mine = Vec::new();
        for i in 0..MAX_QUEUED_PER_OWNER {
            mine.push(queued(c.enter(key(), adm(&format!("a{i}"), 1, None))));
        }
        assert!(
            matches!(
                c.enter(key(), adm("a-extra", 1, None)),
                Entered::Busy(BusyReason::OwnerCap)
            ),
            "the fifth queued message of one owner is refused"
        );
        // Positive control: another owner still queues, up to its own four.
        let mut theirs = Vec::new();
        for i in 0..MAX_QUEUED_PER_OWNER {
            theirs.push(queued(c.enter(key(), adm(&format!("b{i}"), 2, None))));
        }
        assert_eq!(c.snapshot().len(), 1 + MAX_QUEUED_PER_KEY);
        // An owner's slot frees when its entry goes away.
        drop(mine.pop());
        assert!(matches!(
            c.enter(key(), adm("a-again", 1, None)),
            Entered::Queued(_)
        ));
        drop((mine, theirs));
    }

    #[tokio::test]
    async fn a_recovered_entry_ignores_the_owner_cap_but_not_the_key_cap() {
        let c = Arc::new(TurnControl::default());
        let _g = running(c.enter(key(), adm("run", 1, None)));
        let mut held = Vec::new();
        for i in 0..MAX_QUEUED_PER_OWNER + 2 {
            held.push(queued(c.enter_recovered(key(), adm(&format!("r{i}"), 1, None))));
        }
        assert!(matches!(
            c.enter(key(), adm("live", 1, None)),
            Entered::Busy(BusyReason::OwnerCap)
        ));
        while held.len() < MAX_QUEUED_PER_KEY {
            held.push(queued(c.enter_recovered(key(), adm(&format!("f{}", held.len()), 2, None))));
        }
        assert!(matches!(
            c.enter_recovered(key(), adm("over", 3, None)),
            Entered::Busy(BusyReason::QueueFull)
        ));
        let idle = SlotKey::new("chan", "idle");
        assert!(matches!(c.enter_recovered(idle.clone(), adm("i", 1, None)), Entered::Running(_)));
        assert!(!c.key_busy(&idle), "the dropped guard freed the key");
    }

    #[tokio::test]
    async fn shutdown_ends_every_queued_waiter_and_leaves_running_turns_alone() {
        let c = Arc::new(TurnControl::default());
        let g = running(c.enter(key(), adm("run", 1, None)));
        let w = queued(c.enter(key(), adm("wait", 2, None)));
        let token = c.running_token("run").unwrap();
        c.shutdown();
        assert!(matches!(w.wait().await, Err(Denied::Shutdown)));
        assert!(!token.is_cancelled(), "a running turn is not touched");
        assert_eq!(c.snapshot().len(), 1, "only the running turn remains");
        drop(g);
    }

    #[tokio::test]
    async fn an_idempotency_key_equal_to_the_running_or_a_queued_one_is_a_duplicate() {
        let c = Arc::new(TurnControl::default());
        let g1 = running(c.enter(key(), adm("t1", 1, Some("k1"))));
        let w2 = queued(c.enter(key(), adm("t2", 1, Some("k2"))));
        assert!(matches!(
            c.enter(key(), adm("t3", 1, Some("k1"))),
            Entered::Duplicate
        ));
        assert!(matches!(
            c.enter(key(), adm("t4", 1, Some("k2"))),
            Entered::Duplicate
        ));
        // Positive control: a distinct key queues, and a duplicate stored nothing.
        let w5 = queued(c.enter(key(), adm("t5", 1, Some("k5"))));
        assert_eq!(c.snapshot().len(), 3);
        // A released key is accepted again.
        drop(g1);
        let g2 = w2.wait().await.unwrap();
        drop(g2);
        let g5 = w5.wait().await.unwrap();
        drop(g5);
        assert!(matches!(
            c.enter(key(), adm("t6", 1, Some("k1"))),
            Entered::Running(_)
        ));
    }

    #[test]
    fn the_slot_is_released_when_the_holder_panics() {
        let c = Arc::new(TurnControl::default());
        let g = running(c.enter(key(), adm("t1", 1, None)));
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _held = g;
            panic!("boom");
        }));
        assert!(r.is_err());
        assert!(
            matches!(c.enter(key(), adm("t2", 1, None)), Entered::Running(_)),
            "the key must be free after the panic"
        );
    }

    #[tokio::test]
    async fn cancel_for_owner_cancels_only_that_owners_running_and_queued_turns() {
        let c = Arc::new(TurnControl::default());
        let a = Owner::new(p(1), "");
        let b = Owner::new(p(2), "");
        let g1 = running(c.enter(key(), adm("a-run", 1, None)));
        let wa = queued(c.enter(key(), adm("a-q", 1, None)));
        let wb = queued(c.enter(key(), adm("b-q", 2, None)));
        let token = c.running_token("a-run").expect("running turn has a token");

        // A different owner cancels nothing (and the token is untouched).
        let none = c.cancel_for_owner(&key(), &b, Canceller::Principal(p(2)));
        // B owns only its queued entry: that one IS removed; A's turns are not touched.
        assert_eq!(
            none,
            CancelReport {
                running: false,
                queued: 1
            }
        );
        assert!(!token.is_cancelled(), "B cannot cancel A's running turn");

        let wb_result = wb.wait().await;
        assert!(matches!(
            wb_result,
            Err(Denied::Cancelled(Canceller::Principal(_)))
        ));

        // A cancels its own running turn and its own queued entry.
        let report = c.cancel_for_owner(&key(), &a, Canceller::Principal(p(1)));
        assert_eq!(
            report,
            CancelReport {
                running: true,
                queued: 1
            }
        );
        assert!(token.is_cancelled());
        assert!(matches!(wa.wait().await, Err(Denied::Cancelled(_))));
        drop(g1);
        assert!(c.snapshot().is_empty());
    }

    fn key_of(c: &str) -> SlotKey {
        SlotKey::new("chan", c)
    }

    #[tokio::test]
    async fn cancel_principal_cancels_running_and_queued_across_keys_and_spares_others() {
        let c = Arc::new(TurnControl::default());
        let _g1 = running(c.enter(key_of("a"), adm("a-run", 1, None)));
        let w1 = queued(c.enter(key_of("a"), adm("a-q-mine", 1, None)));
        let w2 = queued(c.enter(key_of("a"), adm("a-q-other", 2, None)));
        let _g2 = running(c.enter(key_of("b"), adm("b-run", 1, None)));
        let _g3 = running(c.enter(key_of("c"), adm("c-run-other", 2, None)));
        let by = Canceller::Admin(p(99));
        let mut cancelled = c.cancel_principal(p(1), by.clone());
        cancelled.sort();
        assert_eq!(cancelled, vec!["a-q-mine", "a-run", "b-run"]);
        assert!(c.running_token("a-run").unwrap().is_cancelled());
        assert!(c.running_token("b-run").unwrap().is_cancelled());
        assert!(
            !c.running_token("c-run-other").unwrap().is_cancelled(),
            "another principal's turn is untouched"
        );
        assert!(matches!(w1.wait().await, Err(Denied::Cancelled(b)) if b == by));
        drop(w2); // still queued, not cancelled
        assert!(
            c.cancel_principal(p(1), by).is_empty(),
            "second call finds nothing new"
        );
    }

    #[tokio::test]
    async fn cancel_key_cancels_the_running_turn_and_every_queued_message_of_any_owner() {
        let c = Arc::new(TurnControl::default());
        let g1 = running(c.enter(key(), adm("t1", 1, None)));
        let token = c.running_token("t1").unwrap();
        let w2 = queued(c.enter(key(), adm("t2", 2, None)));
        let w3 = queued(c.enter(key(), adm("t3", 3, None)));
        let other = SlotKey::new("chan", "other-conv");
        let g_other = running(c.enter(other.clone(), adm("t9", 1, None)));
        let other_token = c.running_token("t9").unwrap();

        let ids = c.cancel_key(&key(), Canceller::Channel("chan".into()));
        assert_eq!(
            ids,
            vec!["t1".to_string(), "t2".to_string(), "t3".to_string()]
        );
        assert!(token.is_cancelled());
        assert!(!other_token.is_cancelled(), "another key is untouched");
        for id in ["t2", "t3"] {
            assert!(c.running_token(id).is_none(), "{id} left the registry");
        }
        assert!(
            c.running_token("t1").is_some(),
            "the running turn stays registered"
        );
        for w in [w2, w3] {
            assert!(
                matches!(w.wait().await, Err(Denied::Cancelled(Canceller::Channel(i))) if i == "chan")
            );
        }
        // The running turn still holds the slot until its guard drops; the queue is empty so nobody inherits it.
        assert!(c.try_start(key(), adm("t4", 1, None)).is_none());
        drop(g1);
        assert!(c.try_start(key(), adm("t5", 1, None)).is_some());
        drop(g_other);
    }

    #[tokio::test]
    async fn cancel_key_on_an_idle_or_unknown_key_cancels_nothing_and_an_ending_turn_is_not_counted(
    ) {
        let c = Arc::new(TurnControl::default());
        assert!(c
            .cancel_key(&key(), Canceller::Channel("chan".into()))
            .is_empty());
        let _g = running(c.enter(key(), adm("t1", 1, None)));
        let _ = c.begin_end("t1"); // the turn is already ending
        assert!(c
            .cancel_key(&key(), Canceller::Channel("chan".into()))
            .is_empty());
    }

    #[test]
    fn a_channel_canceller_has_no_principal_and_its_own_kind() {
        let by = Canceller::Channel("chan".into());
        assert_eq!(by.principal(), None);
        assert_eq!(by.kind(), "channel");
        assert_eq!(Canceller::Admin(p(1)).principal(), Some(p(1)));
    }

    #[tokio::test]
    async fn a_different_owners_cancel_leaves_a_running_turn_alone_positive_control_the_owner_cancels(
    ) {
        let c = Arc::new(TurnControl::default());
        let _g = running(c.enter(key(), adm("t1", 1, None)));
        let token = c.running_token("t1").unwrap();
        let stranger =
            c.cancel_for_owner(&key(), &Owner::new(p(2), ""), Canceller::Principal(p(2)));
        assert_eq!(stranger, CancelReport::default());
        assert!(!stranger.any());
        assert!(!token.is_cancelled());
        let owner = c.cancel_for_owner(&key(), &Owner::new(p(1), ""), Canceller::Principal(p(1)));
        assert!(owner.running);
        assert!(token.is_cancelled());
    }

    #[test]
    fn the_anonymous_principal_is_split_by_native_identity_and_linked_principals_are_not() {
        let anon = PrincipalId(kubeclaw_store::ANONYMOUS_PRINCIPAL);
        assert_ne!(Owner::new(anon, "mallory"), Owner::new(anon, "alice"));
        assert_eq!(Owner::new(anon, "alice"), Owner::new(anon, "alice"));
        // A linked principal ignores the native identity (the same user on two nicks).
        assert_eq!(Owner::new(p(7), "nick-a"), Owner::new(p(7), "nick-b"));
        assert_ne!(Owner::new(p(7), "x"), Owner::new(p(8), "x"));
    }

    #[tokio::test]
    async fn begin_end_honours_a_recorded_cancel_and_a_later_cancel_loses() {
        let c = Arc::new(TurnControl::default());
        let owner = Owner::new(p(1), "");
        // Cancel recorded first: begin_end reports it.
        let g1 = running(c.enter(key(), adm("t1", 1, None)));
        assert!(
            c.cancel_for_owner(&key(), &owner, Canceller::Principal(p(1)))
                .running
        );
        assert_eq!(
            c.begin_end("t1"),
            EndDecision::Cancelled(Canceller::Principal(p(1)))
        );
        drop(g1);
        // begin_end first: the cancel then reports nothing and the decision stays Natural.
        let _g2 = running(c.enter(key(), adm("t2", 1, None)));
        assert_eq!(c.begin_end("t2"), EndDecision::Natural);
        assert_eq!(
            c.cancel_for_owner(&key(), &owner, Canceller::Principal(p(1))),
            CancelReport::default(),
            "a turn that is already ending cannot be cancelled"
        );
        // An unregistered turn is Natural, not an invented cancel.
        assert_eq!(c.begin_end("never-registered"), EndDecision::Natural);
        assert!(c.running_token("never-registered").is_none());
    }

    #[tokio::test]
    async fn admin_cancel_covers_running_queued_repeated_ending_and_unknown() {
        let c = Arc::new(TurnControl::default());
        let admin = Canceller::Admin(p(99));
        let _g = running(c.enter(key(), adm("run", 1, None)));
        let w = queued(c.enter(key(), adm("wait", 2, None)));
        assert_eq!(c.cancel_turn("run", admin.clone()), TurnCancel::Running);
        assert_eq!(
            c.cancel_turn("run", admin.clone()),
            TurnCancel::AlreadyCancelling
        );
        assert_eq!(c.cancel_turn("wait", admin.clone()), TurnCancel::Queued);
        assert!(matches!(
            w.wait().await,
            Err(Denied::Cancelled(Canceller::Admin(_)))
        ));
        assert_eq!(c.cancel_turn("nope", admin.clone()), TurnCancel::NotFound);
        let _other = running(c.enter(SlotKey::new("chan", "c2"), adm("end", 1, None)));
        assert_eq!(c.begin_end("end"), EndDecision::Natural);
        assert_eq!(c.cancel_turn("end", admin), TurnCancel::NotFound);
    }

    #[tokio::test]
    async fn a_dropped_waiter_removes_its_entry_and_the_slot_skips_it() {
        let c = Arc::new(TurnControl::default());
        let g1 = running(c.enter(key(), adm("t1", 1, None)));
        let w2 = queued(c.enter(key(), adm("t2", 1, None)));
        let w3 = queued(c.enter(key(), adm("t3", 1, None)));
        drop(w2); // the waiting task died
        assert_eq!(c.snapshot().len(), 2, "t2's entry is gone");
        drop(g1);
        let g3 = w3.wait().await.expect("t3, not the dead t2, gets the slot");
        assert_eq!(g3.turn_id(), "t3");
    }

    #[tokio::test]
    async fn try_start_never_queues_and_reports_busy_as_none() {
        let c = Arc::new(TurnControl::default());
        let g = c.try_start(key(), adm("s1", 1, None));
        assert!(g.is_some(), "positive control: an idle key starts");
        assert!(c.try_start(key(), adm("s2", 1, None)).is_none());
        assert_eq!(c.snapshot().len(), 1, "the refused schedule was not queued");
    }

    #[tokio::test]
    async fn snapshot_lists_running_then_queued_and_deferral_markers_work() {
        let c = Arc::new(TurnControl::default());
        let _g = running(c.enter(key(), adm("r", 1, None)));
        let _w = queued(c.enter(key(), adm("q", 2, None)));
        let snap = c.snapshot();
        assert_eq!(snap.len(), 2);
        assert_eq!(
            (snap[0].turn_id.as_str(), snap[0].state),
            ("r", TurnState::Running)
        );
        assert_eq!(
            (snap[1].turn_id.as_str(), snap[1].state),
            ("q", TurnState::Queued)
        );
        assert!(snap[0].started_at.is_some() && snap[1].started_at.is_none());

        let id = uuid::Uuid::from_u128(5);
        assert!(c.note_deferred(id), "first deferral of the episode");
        assert!(!c.note_deferred(id), "the same episode logs once");
        c.clear_deferred(id);
        assert!(
            c.note_deferred(id),
            "a new episode after the schedule fired"
        );
        c.retain_deferred(&HashSet::new());
        assert!(
            c.note_deferred(id),
            "a schedule no longer due loses its marker"
        );
    }

    #[tokio::test]
    async fn wait_idle_stays_pending_while_held_then_resolves_on_the_last_release() {
        let c = Arc::new(TurnControl::default());
        let g = running(c.enter(key(), adm("t1", 1, None)));
        let k = key();
        let mut idle = Box::pin(c.wait_idle(&k));
        // Polled once while the key is busy: it registers with the Notify and must NOT resolve.
        assert!(futures::poll!(idle.as_mut()).is_pending());
        drop(g);
        // Only the release's notify can wake it now (the future already checked "busy").
        tokio::time::timeout(Duration::from_secs(5), idle)
            .await
            .expect("hang guard: the release must wake wait_idle");
    }

    #[tokio::test]
    async fn enter_granted_skips_duplicate_and_cap_checks_and_queues_behind_a_held_slot() {
        let c = Arc::new(TurnControl::default());
        // An idle key: runs at once, even with an idempotency key a running turn of the key already carries elsewhere.
        let g1 = running(c.enter_granted(key(), adm("g1", 1, Some("k"))));
        // Behind a held slot, the same idempotency key is not a duplicate and more than the per-key cap queues: the rows exist.
        let mut waiters = Vec::new();
        for i in 0..(MAX_QUEUED_PER_KEY + 2) {
            waiters.push(queued(c.enter_granted(key(), adm(&format!("g{}", i + 2), 1, Some("k")))));
        }
        assert_eq!(c.counts(), TurnCounts { queued: MAX_QUEUED_PER_KEY + 2, running: 1 });
        // FIFO: releasing hands the slot to the first.
        drop(g1);
        let mut it = waiters.into_iter();
        let g2 = granted(it.next().unwrap(), "g2 is first").await;
        assert_eq!(g2.turn_id(), "g2");
        // After shutdown nothing new is admitted, as `enter`.
        c.shutdown();
        assert!(matches!(c.enter_granted(key(), adm("late", 1, None)), Entered::Shutdown));
    }

    /// Awaits a grant with a hang guard (a broken hand-off must fail, not hang).
    async fn granted(w: Waiter, msg: &str) -> SlotGuard {
        tokio::time::timeout(Duration::from_secs(5), w.wait())
            .await
            .expect("hang guard: the slot was never handed over")
            .expect(msg)
    }

    /// Splits a queued waiter into its parts so a test can kill the receiver while the
    /// queue entry is still present (the window `release` must survive).
    fn kill_receiver(w: Waiter) -> WaiterEntry {
        let Waiter { rx, _entry } = w;
        drop(rx);
        _entry
    }

    #[tokio::test]
    async fn a_grant_to_a_dead_receiver_passes_the_slot_to_the_next_waiter() {
        let c = Arc::new(TurnControl::default());
        let g1 = running(c.enter(key(), adm("t1", 1, None)));
        let e2 = kill_receiver(queued(c.enter(key(), adm("t2", 1, None))));
        let w3 = queued(c.enter(key(), adm("t3", 1, None)));
        drop(g1);
        let g3 = granted(w3, "t3 gets the slot t2 could not take").await;
        assert_eq!(g3.turn_id(), "t3");
        drop(e2); // the late entry drop is a no-op
        assert_eq!(c.snapshot().len(), 1, "only t3 runs; nothing leaked");
        drop(g3);
        assert!(c.snapshot().is_empty());
    }

    #[tokio::test]
    async fn a_chain_of_dead_receivers_is_skipped_and_an_all_dead_queue_frees_the_key() {
        let c = Arc::new(TurnControl::default());
        let g1 = running(c.enter(key(), adm("t1", 1, None)));
        let e2 = kill_receiver(queued(c.enter(key(), adm("t2", 1, None))));
        let e3 = kill_receiver(queued(c.enter(key(), adm("t3", 1, None))));
        let w4 = queued(c.enter(key(), adm("t4", 1, None)));
        drop(g1);
        let g4 = granted(w4, "t4 gets the slot after two dead waiters").await;
        assert_eq!(g4.turn_id(), "t4");
        drop((e2, e3));
        assert_eq!(c.snapshot().len(), 1);
        drop(g4);
        assert!(c.snapshot().is_empty());

        // Every waiter dead: the last hand-off failure frees the key and wakes wait_idle.
        let g5 = running(c.enter(key(), adm("t5", 1, None)));
        let e6 = kill_receiver(queued(c.enter(key(), adm("t6", 1, None))));
        let e7 = kill_receiver(queued(c.enter(key(), adm("t7", 1, None))));
        drop(g5);
        assert!(
            c.snapshot().is_empty(),
            "the key is idle, not stuck on a dead grant"
        );
        tokio::time::timeout(Duration::from_secs(5), c.wait_idle(&key()))
            .await
            .expect("idle");
        drop((e6, e7));
        assert!(matches!(
            c.enter(key(), adm("t8", 1, None)),
            Entered::Running(_)
        ));
    }

    #[tokio::test]
    async fn a_waiter_dropped_after_its_grant_was_sent_hands_the_slot_on() {
        let c = Arc::new(TurnControl::default());
        let g1 = running(c.enter(key(), adm("t1", 1, None)));
        let w2 = queued(c.enter(key(), adm("t2", 1, None)));
        let w3 = queued(c.enter(key(), adm("t3", 1, None)));
        drop(g1); // t2 is promoted; its guard sits in the oneshot buffer
        drop(w2); // the receiver dies with the guard unread: the guard's drop releases
        let g3 = granted(w3, "t3 gets the slot").await;
        assert_eq!(g3.turn_id(), "t3");
        assert_eq!(c.snapshot().len(), 1);
    }

    #[tokio::test]
    async fn cancelling_a_promoted_turn_whose_waiter_has_not_awaited_fires_its_token() {
        let c = Arc::new(TurnControl::default());
        let g1 = running(c.enter(key(), adm("t1", 1, None)));
        let w2 = queued(c.enter(key(), adm("t2", 2, None)));
        assert!(
            c.running_token("t2").is_none(),
            "queued turns have no running token"
        );
        drop(g1); // promoted, but w2 has not been awaited
        let token = c.running_token("t2").expect("promoted turn has its token");
        let report = c.cancel_for_owner(&key(), &Owner::new(p(2), ""), Canceller::Principal(p(2)));
        assert_eq!(
            report,
            CancelReport {
                running: true,
                queued: 0
            }
        );
        assert!(token.is_cancelled());
        let g2 = granted(w2, "the grant still arrives").await;
        assert_eq!(
            c.begin_end(g2.turn_id()),
            EndDecision::Cancelled(Canceller::Principal(p(2)))
        );
    }

    #[tokio::test]
    async fn after_shutdown_nothing_is_admitted() {
        let c = Arc::new(TurnControl::default());
        let g = running(c.enter(key(), adm("t1", 1, None)));
        c.shutdown();
        assert!(matches!(
            c.enter(key(), adm("late-busy", 1, None)),
            Entered::Shutdown
        ));
        assert!(matches!(
            c.enter(SlotKey::new("chan", "idle"), adm("late-idle", 1, None)),
            Entered::Shutdown
        ));
        assert!(c.try_start(key(), adm("late-sched", 1, None)).is_none());
        assert_eq!(c.snapshot().len(), 1, "nothing was stored");
        drop(g);
        assert!(matches!(
            c.enter(key(), adm("later", 1, None)),
            Entered::Shutdown
        ));
    }

    #[tokio::test]
    async fn snapshot_orders_by_admission_across_keys() {
        let c = Arc::new(TurnControl::default());
        let k2 = SlotKey::new("chan", "other");
        let _g1 = running(c.enter(key(), adm("a", 1, None)));
        let _g2 = running(c.enter(k2.clone(), adm("b", 1, None)));
        let _w3 = queued(c.enter(key(), adm("c", 1, None)));
        let _w4 = queued(c.enter(k2, adm("d", 1, None)));
        let ids: Vec<String> = c.snapshot().into_iter().map(|t| t.turn_id).collect();
        assert_eq!(ids, ["a", "b", "c", "d"]);
    }

    #[tokio::test]
    async fn busy_carries_the_reason() {
        let c = Arc::new(TurnControl::default());
        let _g = running(c.enter(key(), adm("run", 1, None)));
        match c.admit(key(), adm("sched", 1, None), false, true) {
            Entered::Busy(BusyReason::Busy) => {}
            other => panic!("expected Busy(Busy), got {other:?}"),
        }
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "admitted twice")]
    fn admitting_the_same_turn_id_twice_is_a_bug_caught_in_debug() {
        let c = Arc::new(TurnControl::default());
        let _g = running(c.enter(key(), adm("dup", 1, None)));
        let _ = c.enter(key(), adm("dup", 2, None));
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "runs another turn")]
    fn a_guard_for_a_turn_that_does_not_hold_the_slot_is_a_bug_caught_in_debug() {
        let c = Arc::new(TurnControl::default());
        let _g = running(c.enter(key(), adm("t1", 1, None)));
        drop(SlotGuard {
            control: c.clone(),
            key: key(),
            turn_id: "forged".to_string(),
        });
    }

    #[test]
    fn a_panic_while_the_lock_is_held_does_not_wedge_the_registry() {
        let c = Arc::new(TurnControl::default());
        let g = running(c.enter(key(), adm("t1", 1, None)));
        let c2 = c.clone();
        let r = std::thread::spawn(move || {
            let _held = c2.inner.lock().unwrap();
            panic!("boom while holding the lock");
        })
        .join();
        assert!(r.is_err());
        assert!(
            c.inner.is_poisoned(),
            "positive control: the lock is poisoned"
        );
        assert!(matches!(
            c.enter(key(), adm("t2", 1, None)),
            Entered::Queued(_)
        ));
        drop(g);
        assert!(matches!(
            c.enter(key(), adm("t3", 1, None)),
            Entered::Running(_)
        ));
    }
}
