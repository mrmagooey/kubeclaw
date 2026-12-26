//! The coordinator's live-turn set (docs/specs/2026-10-02-v2-capability-composition.md
//! §4.7): a turn delegation token is valid only while its turn is registered
//! here. The per-turn nested-call counter lives in the same entry and is
//! dropped with it. In-memory by design (risk 111): a restart empties the set
//! and every outstanding turn token dies (fail closed).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::{watch, Semaphore};
use tokio_util::sync::CancellationToken;

use super::lease::LeaseClock;

use kubeclaw_store::attachment_handle::ResolveError;
use kubeclaw_store::conversation::ConversationId;
use kubeclaw_store::PrincipalId;

pub struct LiveTurns {
    inner: Mutex<HashMap<String, TurnCounters>>,
    /// The lease clock the `turn_lease` loop confirms: owner admission and every turn's self-stop read it.
    clock: Arc<LeaseClock>,
    /// Execution epochs recovery announced for a run it is about to start (`expect_epoch`); `register` takes the turn's entry.
    expected: Mutex<HashMap<String, i32>>,
    /// Turns this process stopped itself (`LeaseLost`) whose row check never got an answer from the database: the orphan sweep sends
    /// their End (`note_locally_fenced`, `take_locally_fenced`). Small by construction (bounded, see `LOCALLY_FENCED_MAX`).
    locally_fenced: Mutex<std::collections::HashSet<String>>,
}

/// The most turn ids `LiveTurns::note_locally_fenced` keeps (a database that stays away for long cannot grow it without bound).
const LOCALLY_FENCED_MAX: usize = 1024;

impl Default for LiveTurns {
    fn default() -> Self {
        Self::with_lease_clock(Arc::new(LeaseClock::default()))
    }
}

/// Why a live turn must stop (`LiveTurnGuard::stopped`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// The lease loop found the row held elsewhere (`LiveTurns::fence_turn`).
    Fenced,
    /// No renewal was confirmed for the clock's allowed time: the turn stops before its lease can lapse.
    LeaseLost,
}

/// What `LiveTurns::admit` decided (HA-D11 rule 0b).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    Admitted,
    /// Absent, or registered under another epoch.
    NotLive,
    /// Fenced, or the lease clock is stale.
    Fenced,
}

/// The stop handle of one registration.
struct StopHandle {
    token: CancellationToken,
    finishing: std::sync::atomic::AtomicBool,
}

/// C7: the most nested approval prompts one turn may show its user; the next one is refused `too_many_approvals` without prompting.
pub const MAX_NESTED_PROMPTS_PER_TURN: u32 = 8;

/// `(caller via, qualified tool, canonical post-rewrite arguments)`: what a nested decline is remembered against.
pub type NestedKey = (String, String, String);

#[derive(Default)]
struct NestedPrompts {
    declined: std::collections::HashSet<NestedKey>,
    shown: u32,
}

/// What [`LiveTurns::nested_admit`] decided before a nested prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NestedAdmit {
    /// An identical call of the same caller was declined (or expired) earlier in this turn.
    Declined,
    /// The turn already showed `MAX_NESTED_PROMPTS_PER_TURN` prompts.
    TooMany,
    /// A prompt slot is reserved (give it back with `nested_release` if nothing was shown).
    Reserved,
    NotLive,
}

/// The per-turn state that lives and dies with the registration: the nested-call budget (`consume_budget`), the subagent starts
/// (`consume_agent_slot`), the turn's chain depth (docs/specs/2026-11-23-v2-subagent-hardening.md D1) and the semaphore that bounds
/// the concurrent inner tool executions of the subagent runs the turn owns (D8).
struct TurnCounters {
    /// The turn's principal: the capability origin refuses a request whose claims name another one (defence in depth).
    principal: PrincipalId,
    /// The turn row's execution epoch (migration 0098) this registration runs under: 0 for a first execution, higher for every re-execution
    /// under the same turn id. A turn-mode delegation token carries it and the gateway refuses a token whose epoch differs (S3-1, T1).
    epoch: i32,
    /// `Some` only when a nested call of this turn may prompt its user (`user_present` and no agent run at registration).
    approval_ctx: Option<ApprovalContext>,
    nested: u32,
    /// C7: the turn's nested prompts (declines remembered, prompts shown); dies with the turn.
    nested_prompts: NestedPrompts,
    agents: u32,
    depth: u32,
    inner: Arc<Semaphore>,
    /// P4 (docs/specs/2026-11-24-v2-agent-run-approvals.md): one approval at a time per turn. The approval gate holds it from before
    /// `register` until it returns, so the concurrent callers of one turn (parallel foreground runs, a parent call beside an Agent
    /// call) queue instead of colliding on the conversation's single registry slot.
    approval: Arc<tokio::sync::Mutex<()>>,
    /// The turn's end signal: never sent on, only dropped with the entry (`LiveTurnGuard::drop`), which makes every receiver's `changed()` return `Err` (`watch::Receiver` has no `closed()`; only `Sender` does).
    end: watch::Sender<()>,
    stop: Arc<StopHandle>,
    /// The ids of the calls in flight under this turn (`LiveTurns::open_call`): a turn-mode delegation is accepted only while its call
    /// id is here. Dropped with the entry when the turn ends.
    calls: std::collections::HashSet<String>,
}

/// What a nested call's approval prompt needs of its turn (docs/specs/2026-12-07-v2-tool-execution-hardening.md C7): the owner and the
/// conversation the prompt is delivered to. Registered only for a turn with a user present and no agent run; `PromptSubject` is
/// built from it plus the turn id (`ApprovalContext::subject`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalContext {
    pub principal: PrincipalId,
    pub channel_instance: String,
    pub conversation_ref: String,
    pub native_identity: Option<String>,
}

/// The outcome of `consume_agent_slot_and_subscribe`.
#[derive(Debug)]
pub enum SlotResult {
    /// A slot was taken; the receiver's `changed()` returns `Err` when the turn ends.
    Taken(watch::Receiver<()>),
    /// The turn is live but already has `max` slots taken. Nothing was taken.
    Full,
    /// The turn is not live (ended or never registered). Nothing was taken.
    Ended,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetOutcome {
    Allowed { used: u32 },
    Exceeded,
    NotLive,
}

/// The turn id is already registered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DuplicateTurn;

impl std::fmt::Display for DuplicateTurn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("turn id is already live")
    }
}

impl std::error::Error for DuplicateTurn {}

impl LiveTurns {
    /// A set whose admission and self-stop read `clock` (tests pass a short one).
    pub fn with_lease_clock(clock: Arc<LeaseClock>) -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            clock,
            expected: Mutex::new(HashMap::new()),
            locally_fenced: Mutex::new(std::collections::HashSet::new()),
        }
    }

    /// Records a turn that stopped itself because its renewals stalled and whose row could not be checked (the database did not answer):
    /// the orphan sweep ends its row and sends its End. A no-op past `LOCALLY_FENCED_MAX` ids.
    pub fn note_locally_fenced(&self, turn_id: &str) {
        let mut set = self.locally_fenced.lock().unwrap_or_else(|e| e.into_inner());
        if set.len() < LOCALLY_FENCED_MAX {
            set.insert(turn_id.to_string());
        }
    }

    /// Whether [`Self::note_locally_fenced`] recorded the turn; forgets it.
    pub fn take_locally_fenced(&self, turn_id: &str) -> bool {
        self.locally_fenced.lock().unwrap_or_else(|e| e.into_inner()).remove(turn_id)
    }

    pub fn is_locally_fenced(&self, turn_id: &str) -> bool {
        self.locally_fenced.lock().unwrap_or_else(|e| e.into_inner()).contains(turn_id)
    }

    pub fn lease_clock(&self) -> &Arc<LeaseClock> {
        &self.clock
    }

    /// Owner admission (HA-D11 rule 0b): live at this epoch, not fenced, and the lease clock fresh. A thawed process whose renewals
    /// stopped is refused here before its lease tick has run.
    pub fn admit(&self, turn_id: &str, epoch: Option<i32>) -> Admission {
        let turns = self.lock();
        match turns.get(turn_id) {
            Some(c) if c.epoch == epoch.unwrap_or(0) => {
                if c.stop.token.is_cancelled() || !self.clock.is_fresh() {
                    Admission::Fenced
                } else {
                    Admission::Admitted
                }
            }
            _ => Admission::NotLive,
        }
    }

    /// Owner admission of a gate that has just read `approved` (HA R10): the turn is live under the epoch it is registered at, not
    /// fenced and its lease clock fresh. A turn taken over by another replica (fenced, or no longer registered here) is refused, so a
    /// zombie's gate never runs a tool a peer approved.
    pub fn admits_gate(&self, turn_id: &str) -> bool {
        self.admit(turn_id, Some(self.epoch_or_zero(turn_id))) == Admission::Admitted
    }

    /// Why a registered turn is not admitted for its log line: `"fenced"` (its stop token fired) or `"stale_lease"` (the lease clock is
    /// stale); `None` when the turn is absent or fine.
    pub fn fenced_or_stale(&self, turn_id: &str) -> Option<&'static str> {
        let turns = self.lock();
        let c = turns.get(turn_id)?;
        if c.stop.token.is_cancelled() {
            Some("fenced")
        } else if !self.clock.is_fresh() {
            Some("stale_lease")
        } else {
            None
        }
    }

    /// The live turns that are not finishing, with their epochs: what a renewal tick judges.
    pub fn snapshot(&self) -> Vec<(String, i32)> {
        self.lock()
            .iter()
            .filter(|(_, c)| !c.stop.finishing.load(std::sync::atomic::Ordering::SeqCst))
            .map(|(id, c)| (id.clone(), c.epoch))
            .collect()
    }

    /// Marks the turn fenced and wakes its `stopped`. True when it was live and not finishing (a turn that already ended its row is
    /// not stopped: its row is `ended`, not lost).
    pub fn fence_turn(&self, turn_id: &str) -> bool {
        match self.lock().get(turn_id) {
            Some(c) if !c.stop.finishing.load(std::sync::atomic::Ordering::SeqCst) => {
                c.stop.token.cancel();
                true
            }
            _ => false,
        }
    }

    /// The epoch of the live entry, else the one recovery announced with `expect_epoch`, else 0.
    pub fn announced_epoch(&self, turn_id: &str) -> i32 {
        if let Some(e) = self.epoch(turn_id) {
            return e;
        }
        self.expected.lock().unwrap_or_else(|e| e.into_inner()).get(turn_id).copied().unwrap_or(0)
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, TurnCounters>> {
        // A panic while holding the lock must not take the whole gateway down.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Registers a live turn. A turn id that is ALREADY live is refused (in every
    /// build): overwriting would reset the first turn's budget and let its guard's
    /// drop revoke the second's registration. The existing entry is left untouched.
    /// `depth` is the turn's chain depth; `inner_permits` sizes its inner-execution semaphore (at least 1: a semaphore with no permits would
    /// deadlock every inner run).
    pub fn register(self: &Arc<Self>, turn_id: &str, principal: PrincipalId, depth: u32, inner_permits: usize) -> Result<LiveTurnGuard, DuplicateTurn> {
        self.register_with_approval_context(turn_id, principal, depth, inner_permits, None)
    }

    /// [`Self::register`] for a turn whose nested calls may prompt its user: `approval_ctx` is what the prompt needs (`None`: they may not).
    pub fn register_with_approval_context(
        self: &Arc<Self>,
        turn_id: &str,
        principal: PrincipalId,
        depth: u32,
        inner_permits: usize,
        approval_ctx: Option<ApprovalContext>,
    ) -> Result<LiveTurnGuard, DuplicateTurn> {
        match self.lock().entry(turn_id.to_string()) {
            std::collections::hash_map::Entry::Occupied(_) => {
                // The announced epoch belongs to the refused run: it must not linger for a later one.
                self.clear_expected(turn_id);
                tracing::error!(
                    turn_id,
                    "live-turn registration refused: the id is already live"
                );
                Err(DuplicateTurn)
            }
            std::collections::hash_map::Entry::Vacant(v) => {
                let epoch = self.expected.lock().unwrap_or_else(|e| e.into_inner()).remove(turn_id).unwrap_or(0);
                let stop = Arc::new(StopHandle { token: CancellationToken::new(), finishing: std::sync::atomic::AtomicBool::new(false) });
                let registered_at = tokio::time::Instant::now();
                v.insert(TurnCounters {
                    principal,
                    epoch,
                    approval_ctx,
                    nested: 0,
                    nested_prompts: NestedPrompts::default(),
                    agents: 0,
                    depth,
                    inner: Arc::new(Semaphore::new(inner_permits.max(1))),
                    approval: Arc::new(tokio::sync::Mutex::new(())),
                    end: watch::channel(()).0,
                    stop: stop.clone(),
                    calls: std::collections::HashSet::new(),
                });
                Ok(LiveTurnGuard {
                    turns: self.clone(),
                    turn_id: turn_id.to_string(),
                    stop,
                    registered_at,
                    confirmed: self.clock.subscribe(),
                    clock: self.clock.clone(),
                })
            }
        }
    }

    /// Decides, before the per-turn lock and the prompt, whether a nested prompt may be shown: a remembered decline, the per-turn cap, or a
    /// reserved slot.
    pub fn nested_admit(&self, turn_id: &str, key: &NestedKey) -> NestedAdmit {
        let mut turns = self.lock();
        let Some(c) = turns.get_mut(turn_id) else { return NestedAdmit::NotLive };
        if c.nested_prompts.declined.contains(key) {
            NestedAdmit::Declined
        } else if c.nested_prompts.shown >= MAX_NESTED_PROMPTS_PER_TURN {
            NestedAdmit::TooMany
        } else {
            c.nested_prompts.shown += 1;
            NestedAdmit::Reserved
        }
    }

    /// Gives back a slot reserved by `nested_admit` for a prompt that was never shown.
    pub fn nested_release(&self, turn_id: &str) {
        if let Some(c) = self.lock().get_mut(turn_id) {
            c.nested_prompts.shown = c.nested_prompts.shown.saturating_sub(1);
        }
    }

    /// Remembers a declined (or expired) nested prompt for the rest of the turn.
    pub fn nested_record_decline(&self, turn_id: &str, key: NestedKey) {
        if let Some(c) = self.lock().get_mut(turn_id) {
            c.nested_prompts.declined.insert(key);
        }
    }

    /// Opens one call of a live turn: a fresh call id is added to the turn's in-flight set and removed again when the returned guard
    /// drops, whatever ends the call (a return, a cancel, a timeout, a panic). `None` when the turn is not live.
    pub fn open_call(self: &Arc<Self>, turn_id: &str) -> Option<CallGuard> {
        let cid = uuid::Uuid::new_v4();
        self.lock().get_mut(turn_id)?.calls.insert(cid.to_string());
        Some(CallGuard { turns: self.clone(), turn_id: turn_id.to_string(), cid })
    }

    /// Whether `cid` names a call in flight under the live turn `turn_id` (`false` for an ended or unknown turn).
    pub fn call_in_flight(&self, turn_id: &str, cid: &str) -> bool {
        self.lock().get(turn_id).is_some_and(|c| c.calls.contains(cid))
    }

    pub fn is_live(&self, turn_id: &str) -> bool {
        self.lock().contains_key(turn_id)
    }

    /// Records the execution epoch the next registration of `turn_id` runs under. Recovery calls it for every row it re-executes (a
    /// resume, a scheduled `pre_input` re-run, a young queued re-run) before the run starts; `register` consumes it. A turn nobody
    /// announced registers at epoch 0 (a first execution).
    pub fn expect_epoch(&self, turn_id: &str, epoch: i32) {
        self.expected.lock().unwrap_or_else(|e| e.into_inner()).insert(turn_id.to_string(), epoch);
    }

    /// Forgets an announced epoch no registration took (a run that bailed before `register`, panicked, or was refused). Harmless when
    /// the registration already consumed it.
    pub fn clear_expected(&self, turn_id: &str) {
        self.expected.lock().unwrap_or_else(|e| e.into_inner()).remove(turn_id);
    }

    /// The execution epoch of the live turn (`None` when it is not live).
    pub fn epoch(&self, turn_id: &str) -> Option<i32> {
        self.lock().get(turn_id).map(|c| c.epoch)
    }

    /// [`Self::epoch`], 0 for a turn that is not live (a token minted for it is refused at the gateway anyway).
    pub fn epoch_or_zero(&self, turn_id: &str) -> i32 {
        self.epoch(turn_id).unwrap_or(0)
    }

    /// Live AND registered under this epoch: a token minted by an earlier execution of the same turn id is not live (S3-1, T1). A claim with
    /// no epoch is epoch 0.
    pub fn is_live_at(&self, turn_id: &str, claim_epoch: Option<i32>) -> bool {
        self.epoch(turn_id).is_some_and(|e| e == claim_epoch.unwrap_or(0))
    }

    /// The turn's approval context, only when the turn is live AND registered under `claim_epoch` (a claim with no epoch is epoch 0) AND it
    /// was registered with one.
    pub fn approval_context(&self, turn_id: &str, claim_epoch: Option<i32>) -> Option<ApprovalContext> {
        self.lock().get(turn_id).filter(|c| c.epoch == claim_epoch.unwrap_or(0)).and_then(|c| c.approval_ctx.clone())
    }

    /// The chain depth the turn was registered with; 0 for a turn that is not live.
    pub fn chain_depth(&self, turn_id: &str) -> u32 {
        self.lock().get(turn_id).map_or(0, |c| c.depth)
    }

    /// The turn's inner-execution semaphore (`None` when the turn is not live). Every call returns the same semaphore.
    pub fn inner_semaphore(&self, turn_id: &str) -> Option<Arc<Semaphore>> {
        self.lock().get(turn_id).map(|c| c.inner.clone())
    }

    /// The turn's approval mutex (`None` when the turn is not live: the gate then fails closed). Every call returns the same mutex.
    pub fn approval_lock(&self, turn_id: &str) -> Option<Arc<tokio::sync::Mutex<()>>> {
        self.lock().get(turn_id).map(|c| c.approval.clone())
    }

    /// Increments the turn's shared nested-call counter (spec §4.7 step 8) and reports it.
    pub fn consume_budget(&self, turn_id: &str, max: u32) -> BudgetOutcome {
        match self.lock().get_mut(turn_id) {
            None => BudgetOutcome::NotLive,
            Some(c) => {
                c.nested = c.nested.saturating_add(1);
                if c.nested > max {
                    BudgetOutcome::Exceeded
                } else {
                    BudgetOutcome::Allowed { used: c.nested }
                }
            }
        }
    }

    /// Gives back one unit taken by `consume_budget` (saturating at 0). Does nothing for a turn that is not live: an ended turn's
    /// counter is gone, and a refund never registers anything.
    pub fn refund_budget(&self, turn_id: &str) {
        if let Some(c) = self.lock().get_mut(turn_id) {
            c.nested = c.nested.saturating_sub(1);
        }
    }

    /// The units of the turn's shared nested-call budget taken so far (`None` when the turn is not live).
    pub fn nested_calls(&self, turn_id: &str) -> Option<u32> {
        self.lock().get(turn_id).map(|c| c.nested)
    }

    /// Takes one subagent slot of the turn (`run_agent` and `start_agent` share it). `true` while fewer than `max` have been
    /// taken; a refused attempt does not count, so the counter never exceeds `max`. An unknown (not live) turn is `false`.
    pub fn consume_agent_slot(&self, turn_id: &str, max: u32) -> bool {
        matches!(self.consume_agent_slot_and_subscribe(turn_id, None, max), SlotResult::Taken(_))
    }

    /// The turn's end signal (`None` when the turn is not live). `Receiver::changed()` returns `Err` when the turn's entry is removed (its
    /// sender is dropped with it); nothing is ever sent, so `Err` is the end signal.
    pub fn subscribe_end(&self, turn_id: &str) -> Option<watch::Receiver<()>> {
        self.lock().get(turn_id).map(|c| c.end.subscribe())
    }

    /// `consume_agent_slot` and `subscribe_end` in ONE locked step: an ended turn takes nothing (`Ended`), a full one takes nothing
    /// (`Full`), and a turn that ends right after still hands the receiver out, whose `changed()` then errors at once.
    /// `principal`, when given, must be the one the turn registered with: another principal is `Ended` (not live for that caller) and takes nothing.
    pub fn consume_agent_slot_and_subscribe(&self, turn_id: &str, principal: Option<PrincipalId>, max: u32) -> SlotResult {
        match self.lock().get_mut(turn_id) {
            None => SlotResult::Ended,
            Some(c) if principal.is_some_and(|p| p != c.principal) => SlotResult::Ended,
            Some(c) if c.agents < max => {
                c.agents += 1;
                SlotResult::Taken(c.end.subscribe())
            }
            Some(_) => SlotResult::Full,
        }
    }
}

/// Removes the turn on drop -- every exit path, including panic unwinding.
pub struct LiveTurnGuard {
    turns: Arc<LiveTurns>,
    turn_id: String,
    stop: Arc<StopHandle>,
    registered_at: tokio::time::Instant,
    confirmed: watch::Receiver<tokio::time::Instant>,
    clock: Arc<LeaseClock>,
}

impl LiveTurnGuard {
    /// The turn's row is ended: a renewal that no longer finds it is not a loss. The registration stays until the guard drops.
    pub fn finishing(&self) {
        self.stop.finishing.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Completes when the turn must stop: it was fenced, or the lease clock's allowed time passed since the later of its registration and
    /// the last confirmation (re-evaluated on every confirmation; not while the clock's self-stop is disabled). Cancel-safe.
    pub async fn stopped(&mut self) -> StopReason {
        let allowed = self.clock.allowed();
        loop {
            let at = (*self.confirmed.borrow()).max(self.registered_at) + allowed;
            tokio::select! {
                () = self.stop.token.cancelled() => return StopReason::Fenced,
                () = tokio::time::sleep_until(at) => {
                    let due = (*self.confirmed.borrow()).max(self.registered_at) + allowed;
                    if tokio::time::Instant::now() >= due {
                        if !self.clock.self_stop_disabled() {
                            return StopReason::LeaseLost;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await; // a frozen process: look again shortly
                    }
                }
                changed = self.confirmed.changed() => {
                    if changed.is_err() {
                        return StopReason::LeaseLost;
                    }
                }
            }
        }
    }
}

impl Drop for LiveTurnGuard {
    fn drop(&mut self) {
        self.turns.lock().remove(&self.turn_id);
    }
}

/// One call in flight under a live turn (`LiveTurns::open_call`): holds the call id for as long as the call runs.
#[must_use = "the call id leaves the in-flight set when the guard drops"]
pub struct CallGuard {
    turns: Arc<LiveTurns>,
    turn_id: String,
    cid: uuid::Uuid,
}

impl CallGuard {
    pub fn cid(&self) -> uuid::Uuid {
        self.cid
    }
}

impl Drop for CallGuard {
    fn drop(&mut self) {
        if let Some(c) = self.turns.lock().get_mut(&self.turn_id) {
            c.calls.remove(&self.cid.to_string());
        }
    }
}

/// One attachment of the current inbound message that is not persisted yet (docs/specs/2026-10-29-v2-small-interface-items.md C17).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingItem {
    pub channel_instance_id: String,
    pub sha256: String,
    /// The stored blob row's mime; `name` is the sanitised inbound name (`inbound_names`).
    pub mime: String,
    pub name: Option<String>,
}

type PendingMap = HashMap<String, (ConversationId, Vec<PendingItem>)>;

/// The current message's attachments per live turn: `on_attachment` (and `on_turn_pre`) run BEFORE the user row is persisted, so
/// `attachment_handle::resolve` cannot find them yet; the gateway falls back to this. Same lifetime rules as `LiveTurns`: in memory by
/// design, single replica (docs/INSTALL.md "Run exactly one coordinator replica"), lost on restart (which ends the turn anyway).
#[derive(Default)]
pub struct PendingAttachments {
    inner: Mutex<PendingMap>,
}

impl PendingAttachments {
    fn lock(&self) -> MutexGuard<'_, PendingMap> {
        // A panic while holding the lock must not take the gateway down.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Registers `items` for `turn_id`. A turn id that is already registered is refused and the existing entry is left untouched,
    /// exactly like `LiveTurns::register`.
    pub fn register(
        self: &Arc<Self>,
        turn_id: &str,
        conversation: ConversationId,
        items: Vec<PendingItem>,
    ) -> Result<PendingGuard, DuplicateTurn> {
        match self.lock().entry(turn_id.to_string()) {
            std::collections::hash_map::Entry::Occupied(_) => {
                tracing::error!(turn_id, "pending-attachment registration refused: the id is already registered");
                Err(DuplicateTurn)
            }
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert((conversation, items));
                Ok(PendingGuard { pending: self.clone(), turn_id: turn_id.to_string() })
            }
        }
    }

    /// The one item of `turn_id` (in `conversation`) whose sha256 starts with the handle's 12 hex characters. Zero distinct matches, an
    /// unknown turn, another conversation or a malformed handle are `NotFound`; two or more DIFFERENT shas are `Ambiguous`, exactly like
    /// `attachment_handle::resolve`.
    pub fn lookup(&self, turn_id: &str, conversation: ConversationId, handle: &str) -> Result<PendingItem, ResolveError> {
        let prefix = kubeclaw_store::attachment_handle::parse_handle(handle).ok_or(ResolveError::NotFound)?;
        let map = self.lock();
        let Some((conv, items)) = map.get(turn_id) else {
            return Err(ResolveError::NotFound);
        };
        if *conv != conversation {
            return Err(ResolveError::NotFound);
        }
        let mut matched: Vec<&PendingItem> = Vec::new();
        for i in items.iter().filter(|i| i.sha256.get(..kubeclaw_store::attachment_handle::HANDLE_HEX_LEN) == Some(prefix)) {
            if !matched.iter().any(|m| m.sha256 == i.sha256) {
                matched.push(i);
            }
        }
        match matched.as_slice() {
            [] => Err(ResolveError::NotFound),
            [one] => Ok((*one).clone()),
            _ => Err(ResolveError::Ambiguous),
        }
    }

    /// Registered turns right now (tests assert it returns to zero).
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Removes the turn's entry on drop: every exit path, including panic unwinding.
pub struct PendingGuard {
    pending: Arc<PendingAttachments>,
    turn_id: String,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.pending.lock().remove(&self.turn_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_of_an_earlier_execution_is_not_live() {
        let nil = || kubeclaw_store::PrincipalId(uuid::Uuid::nil());
        let turns = Arc::new(LiveTurns::default());
        let first = turns.register("t", nil(), 0, 4).unwrap();
        assert!(turns.is_live_at("t", None), "a first execution is epoch 0 and a claim without an epoch is 0");
        assert!(turns.is_live_at("t", Some(0)));
        assert!(!turns.is_live_at("t", Some(1)), "a token of a later epoch is not live either");
        drop(first);
        // The re-execution under the same id (recovery announces epoch 2).
        turns.expect_epoch("t", 2);
        let _second = turns.register("t", nil(), 0, 4).unwrap();
        assert_eq!(turns.epoch("t"), Some(2));
        assert!(!turns.is_live_at("t", None), "the cut attempt's epoch-0 token is refused");
        assert!(!turns.is_live_at("t", Some(1)));
        assert!(turns.is_live_at("t", Some(2)), "positive control: the current execution's token");
        assert!(!turns.is_live_at("other", Some(2)), "an unregistered id is never live");
    }

    fn approval_ctx() -> ApprovalContext {
        ApprovalContext { principal: kubeclaw_store::PrincipalId(uuid::Uuid::nil()), channel_instance: "chan".into(), conversation_ref: "conv".into(), native_identity: Some("n".into()) }
    }

    #[test]
    fn approval_context_requires_the_same_epoch() {
        let nil = || kubeclaw_store::PrincipalId(uuid::Uuid::nil());
        let turns = Arc::new(LiveTurns::default());
        turns.expect_epoch("t", 2);
        let live = turns.register_with_approval_context("t", nil(), 0, 4, Some(approval_ctx())).unwrap();
        assert_eq!(turns.approval_context("t", Some(2)), Some(approval_ctx()), "positive control");
        assert_eq!(turns.approval_context("t", None), None, "an epoch-0 token of the cut attempt");
        assert_eq!(turns.approval_context("t", Some(1)), None);
        assert_eq!(turns.approval_context("t", Some(3)), None);
        assert_eq!(turns.approval_context("other", Some(2)), None, "not live");
        // A turn registered without one (no user present), and the plain `register`, have none.
        let _plain = turns.register("p", nil(), 0, 4).unwrap();
        assert_eq!(turns.approval_context("p", None), None);
        drop(live);
        assert_eq!(turns.approval_context("t", Some(2)), None, "an ended turn has none");
    }

    #[test]
    fn a_start_that_never_registers_leaves_no_announced_epoch() {
        let nil = || kubeclaw_store::PrincipalId(uuid::Uuid::nil());
        let turns = Arc::new(LiveTurns::default());
        let _live = turns.register("t", nil(), 0, 1).unwrap();
        // A duplicate run refused at register drops its announcement.
        turns.expect_epoch("t", 5);
        assert!(turns.register("t", nil(), 0, 1).is_err());
        assert_eq!(turns.epoch("t"), Some(0), "the live turn keeps its epoch");
        assert!(turns.expected.lock().unwrap().is_empty());
        // A run that bailed before register is cleared explicitly.
        turns.expect_epoch("u", 2);
        turns.clear_expected("u");
        assert!(turns.expected.lock().unwrap().is_empty());
    }

    #[test]
    fn a_registered_turn_is_live_until_its_guard_drops() {
        let turns = Arc::new(LiveTurns::default());
        assert!(!turns.is_live("t1"), "never registered");
        let g = turns.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
        assert!(turns.is_live("t1"));
        assert!(!turns.is_live("t2"), "a different id is not live");
        drop(g);
        assert!(!turns.is_live("t1"));
    }

    #[test]
    fn a_duplicate_turn_id_is_refused_and_leaves_the_first_registration_intact() {
        let turns = Arc::new(LiveTurns::default());
        // Positive control: distinct ids both register.
        let first = turns.register("t", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
        let _other = turns.register("u", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
        assert_eq!(
            turns.consume_budget("t", 5),
            BudgetOutcome::Allowed { used: 1 }
        );
        assert!(turns.register("t", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).is_err(), "same id refused");
        assert_eq!(
            turns.consume_budget("t", 5),
            BudgetOutcome::Allowed { used: 2 },
            "the refused registration did not reset the counter"
        );
        drop(first);
        assert!(!turns.is_live("t"));
        assert!(
            turns.register("t", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).is_ok(),
            "free again after the guard drops"
        );
    }

    #[test]
    fn the_guard_removes_the_turn_even_on_panic() {
        let turns = Arc::new(LiveTurns::default());
        let t = turns.clone();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _g = t.register("t-panic", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
            panic!("boom");
        }));
        assert!(r.is_err());
        assert!(!turns.is_live("t-panic"));
        // Positive control: a normal register still works afterwards (lock not poisoned for good).
        let _g = turns.register("t-ok", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
        assert!(turns.is_live("t-ok"));
    }

    #[test]
    fn the_budget_is_per_turn_and_exceeds_strictly_after_max() {
        let turns = Arc::new(LiveTurns::default());
        let _a = turns.register("a", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
        let _b = turns.register("b", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
        for n in 1..=3 {
            assert_eq!(
                turns.consume_budget("a", 3),
                BudgetOutcome::Allowed { used: n }
            );
        }
        assert_eq!(
            turns.consume_budget("a", 3),
            BudgetOutcome::Exceeded,
            "4th call over max=3"
        );
        assert_eq!(
            turns.consume_budget("b", 3),
            BudgetOutcome::Allowed { used: 1 },
            "another turn has its own budget"
        );
        assert_eq!(turns.consume_budget("ghost", 3), BudgetOutcome::NotLive);
    }

    #[test]
    fn agent_slots_are_per_turn_capped_and_independent_of_the_nested_budget() {
        let turns = Arc::new(LiveTurns::default());
        let _a = turns.register("a", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
        let _b = turns.register("b", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
        assert!(turns.consume_agent_slot("a", 2));
        assert!(turns.consume_agent_slot("a", 2));
        assert!(!turns.consume_agent_slot("a", 2), "the third is over max=2");
        assert!(!turns.consume_agent_slot("a", 2), "a refusal stays a refusal");
        assert!(turns.consume_agent_slot("b", 2), "another turn has its own slots");
        assert!(!turns.consume_agent_slot("ghost", 2), "an unknown turn gets none");
        assert_eq!(turns.consume_budget("a", 3), BudgetOutcome::Allowed { used: 1 }, "the nested budget is separate");
    }

    #[test]
    fn refund_budget_gives_one_unit_back_saturating_and_ignores_an_ended_turn() {
        let turns = Arc::new(LiveTurns::default());
        let g = turns.register("t", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
        turns.refund_budget("t");
        assert_eq!(turns.nested_calls("t"), Some(0), "saturates at zero");
        assert_eq!(turns.consume_budget("t", 2), BudgetOutcome::Allowed { used: 1 });
        assert_eq!(turns.consume_budget("t", 2), BudgetOutcome::Allowed { used: 2 });
        turns.refund_budget("t");
        assert_eq!(turns.nested_calls("t"), Some(1));
        assert_eq!(turns.consume_budget("t", 2), BudgetOutcome::Allowed { used: 2 }, "the refunded unit is usable again");
        drop(g);
        turns.refund_budget("t");
        assert_eq!(turns.nested_calls("t"), None, "an ended turn is not registered again");
        assert_eq!(turns.consume_budget("t", 2), BudgetOutcome::NotLive);
    }

    #[tokio::test]
    async fn subscribe_end_resolves_when_the_turn_ends() {
        let turns = Arc::new(LiveTurns::default());
        let g = turns.register("t", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
        let mut rx = turns.subscribe_end("t").expect("live");
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), rx.changed()).await.is_err(),
            "still live: the signal has not fired"
        );
        let waiter = tokio::spawn(async move { rx.changed().await });
        drop(g);
        tokio::time::timeout(std::time::Duration::from_secs(5), waiter).await.expect("resolves on turn end").unwrap().expect_err("the sender was dropped");
        let mut rx2 = {
            let g2 = turns.register("u", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
            let rx = turns.subscribe_end("u").unwrap();
            drop(g2);
            rx
        };
        assert!(rx2.changed().await.is_err(), "changed() errors once the sender is gone");
    }

    #[test]
    fn subscribe_end_is_none_for_an_ended_turn() {
        let turns = Arc::new(LiveTurns::default());
        assert!(turns.subscribe_end("never").is_none());
        let g = turns.register("t", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
        assert!(turns.subscribe_end("t").is_some());
        drop(g);
        assert!(turns.subscribe_end("t").is_none());
    }

    #[test]
    fn slot_and_subscribe_is_one_step_and_an_ended_turn_takes_nothing() {
        let turns = Arc::new(LiveTurns::default());
        assert!(matches!(turns.consume_agent_slot_and_subscribe("ghost", None, 2), SlotResult::Ended));
        let g = turns.register("t", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
        assert!(matches!(turns.consume_agent_slot_and_subscribe("t", None, 1), SlotResult::Taken(_)));
        assert!(matches!(turns.consume_agent_slot_and_subscribe("t", None, 1), SlotResult::Full), "over max");
        drop(g);
        assert!(matches!(turns.consume_agent_slot_and_subscribe("t", None, 5), SlotResult::Ended), "ended");
        // Re-registering the id starts from zero slots: the ended attempt took nothing.
        let _g = turns.register("t", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
        assert!(matches!(turns.consume_agent_slot_and_subscribe("t", None, 1), SlotResult::Taken(_)));
    }

    #[test]
    fn another_principal_is_ended_and_takes_no_slot() {
        let turns = Arc::new(LiveTurns::default());
        let (ann, bob) = (PrincipalId(uuid::Uuid::from_u128(1)), PrincipalId(uuid::Uuid::from_u128(2)));
        let _g = turns.register("t", ann, 0, 4).unwrap();
        assert!(matches!(turns.consume_agent_slot_and_subscribe("t", Some(bob), 1), SlotResult::Ended));
        assert!(matches!(turns.consume_agent_slot_and_subscribe("t", Some(ann), 1), SlotResult::Taken(_)), "twin: the owner; bob took nothing");
    }

    #[test]
    fn concurrent_consumption_never_overshoots() {
        let turns = Arc::new(LiveTurns::default());
        let _g = turns.register("t", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
        let allowed = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let handles: Vec<_> = (0..64)
            .map(|_| {
                let (turns, allowed) = (turns.clone(), allowed.clone());
                std::thread::spawn(move || {
                    if matches!(turns.consume_budget("t", 32), BudgetOutcome::Allowed { .. }) {
                        allowed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                })
            })
            .collect();
        handles.into_iter().for_each(|h| h.join().unwrap());
        assert_eq!(allowed.load(std::sync::atomic::Ordering::SeqCst), 32);
    }

    #[test]
    fn concurrent_agent_slots_never_overshoot() {
        let turns = Arc::new(LiveTurns::default());
        let _g = turns.register("t", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
        let taken = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let handles: Vec<_> = (0..64)
            .map(|_| {
                let (turns, taken) = (turns.clone(), taken.clone());
                std::thread::spawn(move || {
                    if turns.consume_agent_slot("t", 8) {
                        taken.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                })
            })
            .collect();
        handles.into_iter().for_each(|h| h.join().unwrap());
        assert_eq!(taken.load(std::sync::atomic::Ordering::SeqCst), 8, "exactly the cap, however the threads interleave");
        assert!(!turns.consume_agent_slot("t", 8), "and nothing is left");
    }

    #[test]
    fn chain_depth_is_per_turn_and_0_when_not_live() {
        let turns = Arc::new(LiveTurns::default());
        assert_eq!(turns.chain_depth("ghost"), 0, "not live");
        let a = turns.register("a", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 3, 1).unwrap();
        let _b = turns.register("b", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 1, 1).unwrap();
        assert_eq!(turns.chain_depth("a"), 3);
        assert_eq!(turns.chain_depth("b"), 1, "another turn keeps its own depth");
        assert_eq!(turns.chain_depth("ghost"), 0, "still 0 for an unknown id");
        drop(a);
        assert_eq!(turns.chain_depth("a"), 0, "0 again once the turn is gone");
    }

    #[test]
    fn inner_semaphore_has_the_registered_permits() {
        let turns = Arc::new(LiveTurns::default());
        assert!(turns.inner_semaphore("ghost").is_none(), "not live");
        let g = turns.register("a", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 3).unwrap();
        let _h = turns.register("b", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 1).unwrap();
        let sem = turns.inner_semaphore("a").unwrap();
        assert_eq!(sem.available_permits(), 3);
        assert_eq!(turns.inner_semaphore("b").unwrap().available_permits(), 1, "per-turn permits");
        assert!(Arc::ptr_eq(&sem, &turns.inner_semaphore("a").unwrap()), "one shared semaphore per turn");
        let _p = sem.try_acquire_many(3).unwrap();
        assert!(sem.try_acquire().is_err(), "exactly the registered permits");
        drop(g);
        assert!(turns.inner_semaphore("a").is_none(), "gone with the guard");
    }

    #[test]
    fn zero_inner_permits_are_clamped_to_one() {
        let turns = Arc::new(LiveTurns::default());
        let _g = turns.register("z", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 0).unwrap();
        assert_eq!(turns.inner_semaphore("z").unwrap().available_permits(), 1);
        let _h = turns.register("y", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 2).unwrap();
        assert_eq!(turns.inner_semaphore("y").unwrap().available_permits(), 2, "larger values are kept");
    }

    fn item(sha: &str) -> PendingItem {
        PendingItem { channel_instance_id: "chan".into(), sha256: sha.into(), mime: "application/pdf".into(), name: Some("r.pdf".into()) }
    }
    fn conv(n: u128) -> ConversationId {
        ConversationId(uuid::Uuid::from_u128(n))
    }
    const A: &str = "0123456789abcccccccccccccccccccccccccccccccccccccccccccccccccccc";

    #[test]
    fn a_registered_turns_unique_prefix_is_found_and_the_entry_leaves_with_its_guard() {
        let reg = Arc::new(PendingAttachments::default());
        let g = reg.register("t1", conv(1), vec![item(A)]).unwrap();
        assert_eq!(reg.len(), 1);
        assert_eq!(reg.lookup("t1", conv(1), "att_0123456789ab").unwrap(), item(A));
        drop(g);
        assert_eq!(reg.len(), 0);
        assert!(matches!(reg.lookup("t1", conv(1), "att_0123456789ab"), Err(ResolveError::NotFound)), "gone with the guard");
    }

    #[test]
    fn the_entry_is_removed_when_the_registering_function_returns_an_error_or_panics() {
        let reg = Arc::new(PendingAttachments::default());
        let r2 = reg.clone();
        let failing = move || -> anyhow::Result<()> {
            let _g = r2.register("t1", conv(1), vec![item(A)])?;
            anyhow::bail!("the turn failed after registering")
        };
        assert!(failing().is_err());
        assert_eq!(reg.len(), 0, "an Err exit drops the guard");
        let r3 = reg.clone();
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _g = r3.register("t2", conv(1), vec![item(A)]).unwrap();
            panic!("a panic unwinding the turn task");
        }));
        assert!(unwound.is_err());
        assert_eq!(reg.len(), 0, "a panic drops the guard");
        // and the mutex is not left poisoned for the next registration (control)
        assert!(reg.register("t3", conv(1), vec![item(A)]).is_ok());
    }

    #[test]
    fn a_duplicate_turn_id_is_refused_and_leaves_the_first_entry_intact() {
        let reg = Arc::new(PendingAttachments::default());
        let _first = reg.register("t1", conv(1), vec![item(A)]).unwrap();
        assert!(reg.register("t1", conv(1), vec![item("ffffffffffff".repeat(5).as_str())]).is_err());
        assert_eq!(reg.lookup("t1", conv(1), "att_0123456789ab").unwrap().sha256, A, "the first registration still answers");
    }

    #[test]
    fn another_turn_another_conversation_and_a_malformed_handle_find_nothing() {
        let reg = Arc::new(PendingAttachments::default());
        let _g = reg.register("t1", conv(1), vec![item(A)]).unwrap();
        assert!(reg.lookup("t1", conv(1), "att_0123456789ab").is_ok(), "control");
        for (turn, c, h) in [
            ("t2", conv(1), "att_0123456789ab"),
            ("t1", conv(2), "att_0123456789ab"),
            ("t1", conv(1), "att_000000000000"),
            ("t1", conv(1), "att_0123456789a"),
            ("t1", conv(1), "ATT_0123456789AB"),
            ("t1", conv(1), ""),
        ] {
            assert!(matches!(reg.lookup(turn, c, h), Err(ResolveError::NotFound)), "{turn} {h}");
        }
    }

    #[test]
    fn two_shas_with_one_prefix_are_ambiguous_and_one_sha_registered_twice_is_one_match() {
        let reg = Arc::new(PendingAttachments::default());
        let b = format!("0123456789ab{}", "d".repeat(52));
        let _g = reg.register("t1", conv(1), vec![item(A), item(&b)]).unwrap();
        assert!(matches!(reg.lookup("t1", conv(1), "att_0123456789ab"), Err(ResolveError::Ambiguous)));
        let reg = Arc::new(PendingAttachments::default());
        let _g = reg.register("t1", conv(1), vec![item(A), item(A)]).unwrap();
        assert_eq!(reg.lookup("t1", conv(1), "att_0123456789ab").unwrap().sha256, A);
    }

    // ---- the lease clock: admission and the self-stop (HA R2 Task 4) ----

    use std::time::Duration;

    fn clocked(allowed_s: u64) -> (Arc<LiveTurns>, Arc<LeaseClock>) {
        let clock = Arc::new(LeaseClock::new(Duration::from_secs(allowed_s)));
        (Arc::new(LiveTurns::with_lease_clock(clock.clone())), clock)
    }

    fn nil() -> PrincipalId {
        PrincipalId(uuid::Uuid::nil())
    }

    #[tokio::test(start_paused = true)]
    async fn admit_refuses_a_fenced_turn_a_stale_clock_and_an_unknown_turn() {
        let (turns, clock) = clocked(40);
        let _g = turns.register("t", nil(), 0, 1).unwrap();
        assert_eq!(turns.admit("t", None), Admission::Admitted);
        assert_eq!(turns.admit("t", Some(1)), Admission::NotLive, "another epoch");
        assert!(turns.fence_turn("t"));
        assert_eq!(turns.admit("t", None), Admission::Fenced, "the stop flag");
        let (turns, clock2) = clocked(40);
        let _g = turns.register("t", nil(), 0, 1).unwrap();
        tokio::time::advance(Duration::from_secs(41)).await;
        assert_eq!(turns.admit("t", None), Admission::Fenced, "a stale clock");
        assert_eq!(turns.admit("nope", None), Admission::NotLive);
        clock2.confirm(tokio::time::Instant::now());
        assert_eq!(turns.admit("t", None), Admission::Admitted, "a confirmation refreshes it");
        drop(clock);
    }

    #[tokio::test]
    async fn snapshot_omits_finishing_turns() {
        let turns = Arc::new(LiveTurns::default());
        let a = turns.register("a", nil(), 0, 1).unwrap();
        let _b = turns.register("b", nil(), 0, 1).unwrap();
        a.finishing();
        assert_eq!(turns.snapshot(), vec![("b".to_string(), 0)]);
        assert!(!turns.fence_turn("a"), "a finishing turn is not fenced");
    }

    #[tokio::test]
    async fn announced_epoch_prefers_the_live_entry_then_the_announced_one() {
        let turns = Arc::new(LiveTurns::default());
        assert_eq!(turns.announced_epoch("t"), 0);
        turns.expect_epoch("t", 3);
        assert_eq!(turns.announced_epoch("t"), 3);
        let _g = turns.register("t", nil(), 0, 1).unwrap();
        turns.expect_epoch("t", 9);
        assert_eq!(turns.announced_epoch("t"), 3, "the live entry wins");
    }

    #[tokio::test(start_paused = true)]
    async fn stopped_fires_at_the_last_confirmation_plus_allowed() {
        let (turns, _clock) = clocked(40);
        let mut g = turns.register("t", nil(), 0, 1).unwrap();
        let start = tokio::time::Instant::now();
        let mut stopped = Box::pin(g.stopped());
        tokio::time::advance(Duration::from_secs(39)).await;
        assert!(futures::poll!(&mut stopped).is_pending(), "not before 40 s");
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(stopped.await, StopReason::LeaseLost);
        assert_eq!(tokio::time::Instant::now() - start, Duration::from_secs(40));
    }

    #[tokio::test(start_paused = true)]
    async fn a_confirmation_postpones_the_self_stop() {
        let (turns, clock) = clocked(40);
        let mut g = turns.register("t", nil(), 0, 1).unwrap();
        let mut stopped = Box::pin(g.stopped());
        tokio::time::advance(Duration::from_secs(30)).await;
        clock.confirm(tokio::time::Instant::now());
        tokio::time::advance(Duration::from_secs(39)).await;
        assert!(futures::poll!(&mut stopped).is_pending(), "30 + 39 s: the confirmation moved the deadline to 70 s");
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(stopped.await, StopReason::LeaseLost);
    }

    #[tokio::test(start_paused = true)]
    async fn fence_turn_wakes_stopped_with_fenced() {
        let (turns, _clock) = clocked(40);
        let mut g = turns.register("t", nil(), 0, 1).unwrap();
        let mut stopped = Box::pin(g.stopped());
        assert!(futures::poll!(&mut stopped).is_pending());
        assert!(turns.fence_turn("t"));
        assert_eq!(stopped.await, StopReason::Fenced);
        assert!(!turns.fence_turn("unknown"));
    }

    #[tokio::test(start_paused = true)]
    async fn disable_self_stop_keeps_the_timer_from_firing_but_not_the_flag() {
        let (turns, clock) = clocked(40);
        clock.disable_self_stop(true);
        let mut g = turns.register("t", nil(), 0, 1).unwrap();
        let mut stopped = Box::pin(g.stopped());
        tokio::time::advance(Duration::from_secs(120)).await;
        assert!(futures::poll!(&mut stopped).is_pending(), "the timer is off");
        turns.fence_turn("t");
        assert_eq!(stopped.await, StopReason::Fenced);
    }

    // ---- the in-flight call set ----

    fn live(turns: &Arc<LiveTurns>, id: &str) -> LiveTurnGuard {
        turns.register(id, PrincipalId(uuid::Uuid::nil()), 0, 1).unwrap()
    }

    #[test]
    fn call_guard_adds_and_removes_the_cid() {
        let turns = Arc::new(LiveTurns::default());
        let _t = live(&turns, "t");
        let a = turns.open_call("t").expect("a live turn opens a call");
        let b = turns.open_call("t").unwrap();
        assert_ne!(a.cid(), b.cid(), "a fresh id per call");
        assert!(turns.call_in_flight("t", &a.cid().to_string()));
        assert!(turns.call_in_flight("t", &b.cid().to_string()));
        let a_id = a.cid().to_string();
        drop(a);
        assert!(!turns.call_in_flight("t", &a_id), "dropping the guard ends that call only");
        assert!(turns.call_in_flight("t", &b.cid().to_string()));
        assert!(!turns.call_in_flight("t", "not-a-call"));
        assert!(!turns.call_in_flight("other", &b.cid().to_string()), "another turn does not hold it");
        assert!(turns.open_call("absent").is_none(), "a turn that is not live opens no call");
    }

    #[tokio::test]
    async fn call_guard_removes_on_drop_cancel_and_timeout() {
        let turns = Arc::new(LiveTurns::default());
        let _t = live(&turns, "t");
        // Cancel: the future holding the guard is aborted.
        let g = turns.open_call("t").unwrap();
        let cancelled = g.cid().to_string();
        let task = tokio::spawn(async move {
            let _g = g;
            std::future::pending::<()>().await;
        });
        tokio::task::yield_now().await;
        assert!(turns.call_in_flight("t", &cancelled));
        task.abort();
        let _ = task.await;
        assert!(!turns.call_in_flight("t", &cancelled), "a cancelled call is gone");
        // Timeout.
        let g = turns.open_call("t").unwrap();
        let timed_out = g.cid().to_string();
        let r = tokio::time::timeout(std::time::Duration::from_millis(20), async move {
            let _g = g;
            std::future::pending::<()>().await;
        })
        .await;
        assert!(r.is_err());
        assert!(!turns.call_in_flight("t", &timed_out), "a timed-out call is gone");
        // Panic.
        let g = turns.open_call("t").unwrap();
        let panicked = g.cid().to_string();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _g = g;
            panic!("the call panics");
        }));
        assert!(r.is_err());
        assert!(!turns.call_in_flight("t", &panicked), "a panicking call is gone");
    }

    #[test]
    fn turn_end_drops_the_set() {
        let turns = Arc::new(LiveTurns::default());
        let t = live(&turns, "t");
        let g = turns.open_call("t").unwrap();
        let cid = g.cid().to_string();
        drop(t);
        assert!(!turns.call_in_flight("t", &cid), "the turn ended: its calls are gone");
        drop(g); // a guard outliving its turn drops without effect
        let _again = live(&turns, "t");
        assert!(!turns.call_in_flight("t", &cid), "a re-registered turn id does not inherit the old set");
    }
}
