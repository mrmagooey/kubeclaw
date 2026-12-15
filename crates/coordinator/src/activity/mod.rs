//! The in-process activity hub (docs/specs/2026-11-27-v2-activity.md section 4): a bounded, per-turn event log with a broadcast
//! channel, read by the user API (a later task) with the access levels of `access`. Nothing here blocks or fails a turn: a disabled
//! hub, an unknown or ended entry and every bound degrade to dropping (and counting) events.
//!
//! Locking rule: one `std::sync::Mutex<State>`, held only for the append, eviction and counter updates and never across an
//! `.await`. Broadcast sends happen inside the critical section, right after the append or eviction that produced them, so the
//! broadcast order is the seq order (`broadcast::Sender::send` never blocks or awaits).

pub mod access;
pub mod event;
pub mod roster;
mod row;
pub mod tap;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use chrono::{DateTime, Utc};
use kubeclaw_store::agent_run::{RunCounts, RunStatus};
use kubeclaw_store::PrincipalId;
use tokio::sync::broadcast;
use tokio::time::Instant;
use uuid::Uuid;

use self::access::{Level, Viewer};
pub use self::event::{
    summary_json, ConversationKind, EntryKind, EventBody, Outcome, RefusedBy, RunLabel,
    StoredEvent, ToolFinishedDetail, ToolStartedDetail, TurnSummary,
};
pub use self::tap::{ActivityTap, ModelCallScope, RunScope};
use crate::turn::approval::ApprovalEvent;
use crate::turn::{TurnContext, TurnDeps, TurnKind};

pub const MAX_EVENTS_PER_ENTRY: usize = 512;
pub const MAX_ENTRIES: usize = 256;
pub const MAX_BYTES: usize = 32 * 1024 * 1024;
pub const BROADCAST_CAPACITY: usize = 1024;
const ROSTER_BROADCAST_CAPACITY: usize = 64;
/// Estimated bytes per stored event on top of its field lengths.
pub const EVENT_OVERHEAD: usize = 128;
/// How often the sweep task removes expired entries.
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(30);
/// `KUBECLAW_ACTIVITY_RETENTION_SECS`' default.
pub const DEFAULT_RETENTION: Duration = Duration::from_secs(900);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActivityConfig {
    pub enabled: bool,
    /// How long an ended turn's entry is kept.
    pub retention: Duration,
}

impl Default for ActivityConfig {
    fn default() -> Self {
        ActivityConfig {
            enabled: true,
            retention: DEFAULT_RETENTION,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Limits {
    events: usize,
    entries: usize,
    bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            events: MAX_EVENTS_PER_ENTRY,
            entries: MAX_ENTRIES,
            bytes: MAX_BYTES,
        }
    }
}

/// What opens an entry.
#[derive(Debug, Clone)]
pub struct EntryInfo {
    pub turn_id: String,
    pub kind: EntryKind,
    pub parent_turn_id: Option<String>,
    pub run: Option<RunLabel>,
    pub owner: PrincipalId,
    pub owner_name: Option<String>,
    /// The owner's `integration` flag (for the `user` reference of the summary).
    pub owner_integration: bool,
    pub conversation_id: Uuid,
    pub channel_instance: String,
    pub conversation_ref: String,
    pub conversation_kind: ConversationKind,
    pub model: String,
    pub context_window_tokens: u32,
    pub detail_allowed: bool,
    pub members_allowed: bool,
}

/// The immutable part of an entry: `EntryInfo` plus the start time.
#[derive(Debug, Clone)]
pub struct EntryMeta {
    pub turn_id: String,
    pub kind: EntryKind,
    pub parent_turn_id: Option<String>,
    pub run: Option<RunLabel>,
    pub owner: PrincipalId,
    pub owner_name: Option<String>,
    /// The owner's `integration` flag (for the `user` reference of the summary).
    pub owner_integration: bool,
    pub conversation_id: Uuid,
    pub channel_instance: String,
    pub conversation_ref: String,
    pub conversation_kind: ConversationKind,
    pub model: String,
    pub context_window_tokens: u32,
    pub detail_allowed: bool,
    pub members_allowed: bool,
    pub started_at: DateTime<Utc>,
}

impl From<EntryInfo> for EntryMeta {
    fn from(i: EntryInfo) -> Self {
        EntryMeta {
            turn_id: i.turn_id,
            kind: i.kind,
            parent_turn_id: i.parent_turn_id,
            run: i.run,
            owner: i.owner,
            owner_name: i.owner_name,
            owner_integration: i.owner_integration,
            conversation_id: i.conversation_id,
            channel_instance: i.channel_instance,
            conversation_ref: i.conversation_ref,
            conversation_kind: i.conversation_kind,
            model: i.model,
            context_window_tokens: i.context_window_tokens,
            detail_allowed: i.detail_allowed,
            members_allowed: i.members_allowed,
            started_at: Utc::now(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum PublishedItem {
    Event(Arc<StoredEvent>),
    /// The entry's new total of events dropped from its ring (never stored).
    Dropped {
        count: u64,
    },
    /// The entry was removed (eviction or retention expiry).
    Evicted,
}

/// What the broadcast channel carries. The meta lets a receiver decide visibility per reader.
#[derive(Debug, Clone)]
pub struct Published {
    pub meta: Arc<EntryMeta>,
    /// The stream position of the item: an event's own seq; for `Dropped` and `Evicted` (which are not stored events) the seq of the newest
    /// stored event at that moment. It is the `id:` of the frame (`admin::sse`).
    pub seq: u64,
    pub item: PublishedItem,
}

/// One entry as a reader sees it (levels are applied by the caller with `project`).
#[derive(Debug, Clone)]
pub struct TurnView {
    /// `summary.level` is the reader's level.
    pub summary: TurnSummary,
    pub is_owner: bool,
    /// Oldest first, unprojected.
    pub events: Vec<Arc<StoredEvent>>,
    pub dropped: u64,
}

#[derive(Debug)]
pub enum Replay {
    /// Every visible buffered event with a higher seq, in seq order.
    Events(Vec<(Arc<EntryMeta>, Arc<StoredEvent>)>),
    /// A visible entry dropped events the reader has not seen.
    TooOld,
    /// The seq is above the newest stored event (a malformed `Last-Event-ID`, erratum E5).
    Future,
}

struct Ended {
    ended_at: DateTime<Utc>,
    order: u64,
    outcome: Outcome,
}

struct Entry {
    meta: Arc<EntryMeta>,
    events: VecDeque<Arc<StoredEvent>>,
    dropped: u64,
    /// The seq of the newest event dropped from the ring (0 = none).
    last_dropped_seq: u64,
    ended: Option<Ended>,
    model_calls: u32,
    input_tokens: u64,
    output_tokens: u64,
    last_input_tokens: Option<u32>,
    /// STARTED calls without a FINISHED, by (run, call id): `(call_index, tool)`. A FINISHED with no STARTED (a refused call) changes nothing.
    open_calls: HashMap<(Option<Uuid>, String), (Option<u32>, String)>,
    pending_approvals: u32,
    /// Admins already audited for detail access (A15).
    audited: HashSet<PrincipalId>,
    /// Runs registered in the hub's run index for this entry.
    runs: Vec<Uuid>,
}

impl Entry {
    fn new(meta: Arc<EntryMeta>) -> Self {
        Entry {
            meta,
            events: VecDeque::new(),
            dropped: 0,
            last_dropped_seq: 0,
            ended: None,
            model_calls: 0,
            input_tokens: 0,
            output_tokens: 0,
            last_input_tokens: None,
            open_calls: HashMap::new(),
            pending_approvals: 0,
            audited: HashSet::new(),
            runs: Vec::new(),
        }
    }

    /// Updates the live counters from a stored event. Only the entry's own loop counts toward `model_calls` and the tokens: a foreground
    /// run's events (tagged with another run id) do not.
    fn apply(&mut self, ev: &StoredEvent) {
        match &ev.body {
            EventBody::ModelFinished {
                input_tokens,
                output_tokens,
                ..
            } if ev.run_id.is_none() || ev.run_id == self.meta.run.as_ref().map(|r| r.id) => {
                self.model_calls = self.model_calls.saturating_add(1);
                self.input_tokens = self
                    .input_tokens
                    .saturating_add(u64::from(input_tokens.unwrap_or(0)));
                self.output_tokens = self
                    .output_tokens
                    .saturating_add(u64::from(output_tokens.unwrap_or(0)));
                self.last_input_tokens = *input_tokens;
            }
            EventBody::ToolStarted {
                call_id,
                call_index,
                tool,
                ..
            } => {
                self.open_calls
                    .insert((ev.run_id, call_id.clone()), (*call_index, tool.clone()));
            }
            EventBody::ToolFinished { call_id, .. } => {
                self.open_calls.remove(&(ev.run_id, call_id.clone()));
            }
            EventBody::ApprovalPending { .. } => {
                self.pending_approvals = self.pending_approvals.saturating_add(1)
            }
            EventBody::ApprovalResolved { .. } => {
                self.pending_approvals = self.pending_approvals.saturating_sub(1)
            }
            _ => {}
        }
    }

    fn summary(&self, level: Level) -> TurnSummary {
        let m = &self.meta;
        TurnSummary {
            turn_id: m.turn_id.clone(),
            kind: m.kind,
            parent_turn_id: m.parent_turn_id.clone(),
            run: m.run.clone(),
            channel_instance: m.channel_instance.clone(),
            conversation_id: m.conversation_id,
            conversation_ref: m.conversation_ref.clone(),
            conversation_kind: m.conversation_kind,
            owner: m.owner_name.clone(),
            owner_integration: m.owner_integration,
            owner_id: m.owner.0,
            model: m.model.clone(),
            ended: self.ended.is_some(),
            outcome: self.ended.as_ref().map(|e| e.outcome),
            started_at: m.started_at,
            ended_at: self.ended.as_ref().map(|e| e.ended_at),
            model_calls: self.model_calls,
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            context_window_tokens: m.context_window_tokens,
            last_input_tokens: self.last_input_tokens,
            // Nothing of an ended turn is still running, whatever calls a late `tool.finished` may yet close.
            open_tools: if self.ended.is_some() {
                0
            } else {
                u32::try_from(self.open_calls.len()).unwrap_or(u32::MAX)
            },
            pending_approvals: self.pending_approvals,
            dropped: self.dropped,
            level,
            buffered: true,
        }
    }
}

#[derive(Default)]
struct State {
    /// The last assigned sequence number.
    last_seq: u64,
    entries: HashMap<String, Entry>,
    /// Background and capability-started run id -> its entry's turn id.
    runs: HashMap<Uuid, String>,
    /// Estimated bytes of every stored event.
    bytes: usize,
    ended_counter: u64,
    /// Ended entries in end order: `(ended instant, order, turn id)`. Entries removed another way leave stale items.
    ended_queue: VecDeque<(Instant, u64, String)>,
}

impl State {
    /// The entries `r` may see (optionally of one conversation or turn), live first, then newest first, with whether `r` owns each.
    fn visible(
        &self,
        r: &impl Viewer,
        conversation: Option<Uuid>,
        turn: Option<&str>,
    ) -> Vec<(TurnSummary, bool)> {
        let mut v: Vec<(TurnSummary, bool)> = self
            .entries
            .values()
            .filter(|e| {
                conversation.is_none_or(|c| e.meta.conversation_id == c)
                    && turn.is_none_or(|t| e.meta.turn_id == t)
            })
            .filter_map(|e| r.level_of(&e.meta).map(|l| (e.summary(l), r.owns(&e.meta))))
            .collect();
        v.sort_by(|(a, _), (b, _)| {
            a.ended
                .cmp(&b.ended)
                .then(b.started_at.cmp(&a.started_at))
                .then(a.turn_id.cmp(&b.turn_id))
        });
        v
    }

    /// The oldest ended entry still present, dropping stale queue items on the way.
    fn oldest_ended(&mut self) -> Option<(Instant, String)> {
        while let Some((at, order, id)) = self.ended_queue.front() {
            if self
                .entries
                .get(id)
                .and_then(|e| e.ended.as_ref())
                .is_some_and(|e| e.order == *order)
            {
                return Some((*at, id.clone()));
            }
            self.ended_queue.pop_front();
        }
        None
    }

    fn remove_entry(&mut self, id: &str, out: &mut Vec<Published>) {
        let Some(e) = self.entries.remove(id) else {
            return;
        };
        self.bytes = self
            .bytes
            .saturating_sub(e.events.iter().map(|ev| ev.estimated_bytes()).sum());
        for run in &e.runs {
            self.runs.remove(run);
        }
        out.push(Published {
            meta: e.meta,
            seq: self.last_seq,
            item: PublishedItem::Evicted,
        });
    }
}

static EVENTS_STORED: AtomicU64 = AtomicU64::new(0);
static EVENTS_NO_ENTRY: AtomicU64 = AtomicU64::new(0);
static OVER_CAP: AtomicU64 = AtomicU64::new(0);

/// `kubeclaw_activity_events_total{outcome="stored|no_entry"}` and `kubeclaw_activity_entries_over_cap_total`, process-wide.
pub fn render() -> String {
    format!(
        "# HELP kubeclaw_activity_events_total Activity events by outcome: stored, or no_entry (no live entry to take them).\n\
         # TYPE kubeclaw_activity_events_total counter\n\
         kubeclaw_activity_events_total{{outcome=\"stored\"}} {}\n\
         kubeclaw_activity_events_total{{outcome=\"no_entry\"}} {}\n\
         # HELP kubeclaw_activity_entries_over_cap_total Activity entries opened above the entry cap because every entry was live.\n\
         # TYPE kubeclaw_activity_entries_over_cap_total counter\n\
         kubeclaw_activity_entries_over_cap_total {}\n",
        EVENTS_STORED.load(Ordering::Relaxed),
        EVENTS_NO_ENTRY.load(Ordering::Relaxed),
        OVER_CAP.load(Ordering::Relaxed),
    ) + &roster::render()
}

pub struct ActivityHub {
    state: Mutex<State>,
    tx: broadcast::Sender<Arc<Published>>,
    epoch: String,
    cfg: ActivityConfig,
    limits: Limits,
    stored: AtomicU64,
    no_entry: AtomicU64,
    over_cap: AtomicU64,
    /// `roster_changed{conversation_id}`: in-process only, independent of `enabled`.
    roster_tx: broadcast::Sender<Uuid>,
}

impl ActivityHub {
    /// Draws the epoch; spawns no task (see `spawn_sweeper`).
    pub fn new(cfg: ActivityConfig) -> Arc<Self> {
        Self::build(cfg, Limits::default())
    }

    fn build(cfg: ActivityConfig, limits: Limits) -> Arc<Self> {
        Self::build_with_capacity(cfg, limits, BROADCAST_CAPACITY)
    }

    fn build_with_capacity(cfg: ActivityConfig, limits: Limits, capacity: usize) -> Arc<Self> {
        Arc::new(ActivityHub {
            state: Mutex::new(State::default()),
            tx: broadcast::channel(capacity).0,
            epoch: format!("{:016x}", rand::random::<u64>()),
            cfg,
            limits,
            stored: AtomicU64::new(0),
            no_entry: AtomicU64::new(0),
            over_cap: AtomicU64::new(0),
            roster_tx: broadcast::channel(ROSTER_BROADCAST_CAPACITY).0,
        })
    }

    /// Tells in-process subscribers a conversation's roster was replaced. Never blocks; no subscriber is fine.
    pub fn notify_roster_changed(&self, conversation_id: Uuid) {
        let _ = self.roster_tx.send(conversation_id);
    }

    pub fn subscribe_roster(&self) -> broadcast::Receiver<Uuid> {
        self.roster_tx.subscribe()
    }

    /// Test support: a hub with explicit per-entry event, entry and byte bounds.
    #[doc(hidden)]
    pub fn with_limits(cfg: ActivityConfig, events: usize, entries: usize, bytes: usize) -> Arc<Self> {
        Self::build(
            cfg,
            Limits {
                events,
                entries,
                bytes,
            },
        )
    }

    /// Test support: a hub with a tiny broadcast channel, so a slow receiver lags.
    #[doc(hidden)]
    pub fn with_broadcast_capacity(cfg: ActivityConfig, capacity: usize) -> Arc<Self> {
        Self::build_with_capacity(cfg, Limits::default(), capacity)
    }

    /// Removes expired entries every 30 s until the hub is dropped (the task holds a weak reference).
    pub fn spawn_sweeper(self: &Arc<Self>) {
        if !self.enabled() {
            return;
        }
        let weak = Arc::downgrade(self);
        crate::supervise::spawn_loop("activity_sweeper", move |handle| async move {
            let mut interval = tokio::time::interval(SWEEP_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                let Some(hub) = weak.upgrade() else {
                    handle.finish(); // the owner is gone: a normal end
                    break;
                };
                // A panic here ends the task (no catch_unwind: it is a lock and a retain), which `spawn_loop` reports.
                hub.sweep();
                handle.pass(crate::supervise::PassResult::Ok);
            }
        });
    }

    /// Removes the entries whose retention has passed.
    pub fn sweep(&self) {
        self.with_state(|_| ());
    }

    pub fn enabled(&self) -> bool {
        self.cfg.enabled
    }

    pub fn retention(&self) -> Duration {
        self.cfg.retention
    }

    pub fn epoch(&self) -> &str {
        &self.epoch
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<Published>> {
        self.tx.subscribe()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Runs `f` on the state after expiring entries past their retention, then broadcasts what it (and the expiry) produced, still
    /// under the lock so the broadcast order equals the seq order. Send errors (no receivers) are ignored.
    fn with_state<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        self.with_state_out(|st, _| f(st))
    }

    fn with_state_out<R>(&self, f: impl FnOnce(&mut State, &mut Vec<Published>) -> R) -> R {
        let mut out = Vec::new();
        let mut st = self.lock();
        let now = Instant::now();
        while let Some((at, id)) = st.oldest_ended() {
            if now.saturating_duration_since(at) < self.cfg.retention {
                break;
            }
            st.remove_entry(&id, &mut out);
        }
        let r = f(&mut st, &mut out);
        for p in out {
            let _ = self.tx.send(Arc::new(p));
        }
        r
    }

    fn count_stored(&self) {
        self.stored.fetch_add(1, Ordering::Relaxed);
        EVENTS_STORED.fetch_add(1, Ordering::Relaxed);
    }

    fn count_no_entry(&self) {
        self.no_entry.fetch_add(1, Ordering::Relaxed);
        EVENTS_NO_ENTRY.fetch_add(1, Ordering::Relaxed);
    }

    /// Appends one event to a live entry: assigns the next seq, updates the counters, applies the ring bound. `false` when the entry
    /// is unknown or already ended.
    fn append(
        &self,
        st: &mut State,
        out: &mut Vec<Published>,
        turn_id: &str,
        run_id: Option<Uuid>,
        body: EventBody,
    ) -> bool {
        let Some(entry) = st.entries.get_mut(turn_id) else {
            return false;
        };
        if entry.ended.is_some() {
            // Erratum E8: what a turn leaves behind may still settle while the entry is retained.
            let accepted = match &body {
                EventBody::TaskSettled { .. } | EventBody::ApprovalResolved { .. } => true,
                EventBody::ToolFinished { call_id, .. } => entry
                    .open_calls
                    .contains_key(&(run_id, call_id.clone())),
                _ => false,
            };
            if !accepted {
                return false;
            }
        }
        let mut body = body;
        if !entry.meta.detail_allowed {
            // Erratum E9: no reader can be served detail of this entry, so it is not kept.
            match &mut body {
                EventBody::ToolStarted { detail, .. } => *detail = None,
                EventBody::ToolFinished { detail, .. } => *detail = None,
                _ => {}
            }
        }
        st.last_seq += 1;
        let ev = StoredEvent {
            seq: st.last_seq,
            turn_id: turn_id.to_string(),
            at: Utc::now(),
            run_id,
            body,
            detail_dropped: false,
        };
        entry.apply(&ev);
        st.bytes += ev.estimated_bytes();
        let ev = Arc::new(ev);
        entry.events.push_back(ev.clone());
        out.push(Published {
            meta: entry.meta.clone(),
            seq: ev.seq,
            item: PublishedItem::Event(ev),
        });
        if entry.events.len() > self.limits.events {
            if let Some(old) = entry.events.pop_front() {
                st.bytes = st.bytes.saturating_sub(old.estimated_bytes());
                entry.dropped += 1;
                entry.last_dropped_seq = old.seq;
                out.push(Published {
                    meta: entry.meta.clone(),
                    seq: st.last_seq,
                    item: PublishedItem::Dropped {
                        count: entry.dropped,
                    },
                });
            }
        }
        true
    }

    /// Spec 4.3 rule 2: evict ended entries oldest-ended first while over the entry or byte cap; then, if live entries alone are
    /// over the byte cap, strip detail from the oldest events of the largest live entry.
    fn enforce(&self, st: &mut State, out: &mut Vec<Published>) {
        while st.entries.len() > self.limits.entries || st.bytes > self.limits.bytes {
            let Some((_, id)) = st.oldest_ended() else {
                break;
            };
            st.remove_entry(&id, out);
        }
        while st.bytes > self.limits.bytes {
            let largest = st
                .entries
                .iter()
                .filter(|(_, e)| {
                    e.events.iter().any(|ev| {
                        matches!(
                            ev.body,
                            EventBody::ToolStarted {
                                detail: Some(_),
                                ..
                            } | EventBody::ToolFinished {
                                detail: Some(_),
                                ..
                            }
                        )
                    })
                })
                .max_by_key(|(_, e)| {
                    e.events
                        .iter()
                        .map(|ev| ev.estimated_bytes())
                        .sum::<usize>()
                })
                .map(|(id, _)| id.clone());
            let Some(id) = largest else { break };
            let (bytes, cap) = (&mut st.bytes, self.limits.bytes);
            let Some(entry) = st.entries.get_mut(&id) else {
                break;
            };
            for ev in entry.events.iter_mut() {
                if *bytes <= cap {
                    break;
                }
                let before = ev.estimated_bytes();
                // Readers and broadcast receivers may hold the event: strip a private copy and replace the shared one.
                let mut stripped = (**ev).clone();
                if stripped.strip_detail() {
                    *bytes = bytes.saturating_sub(before - stripped.estimated_bytes());
                    *ev = Arc::new(stripped);
                }
            }
        }
    }

    pub(crate) fn publish(&self, turn_id: &str, run_id: Option<Uuid>, body: EventBody) {
        if !self.enabled() {
            return;
        }
        let stored = self.with_state_out(|st, out| {
            let stored = self.append(st, out, turn_id, run_id, body);
            if stored {
                self.enforce(st, out);
            }
            stored
        });
        if stored {
            self.count_stored();
        } else {
            self.count_no_entry();
        }
    }

    /// Opens an entry and publishes `turn.started`. A disabled hub (or a turn id already open) returns an inert guard.
    pub fn open(self: &Arc<Self>, info: EntryInfo) -> ActivityTurn {
        let turn_id = info.turn_id.clone();
        let inert = ActivityTurn {
            hub: self.clone(),
            turn_id: turn_id.clone(),
            ended: true,
        };
        if !self.enabled() {
            return inert;
        }
        let meta = Arc::new(EntryMeta::from(info));
        let opened = self.with_state_out(|st, out| {
            if st.entries.contains_key(&turn_id) {
                return false;
            }
            let entry = Entry::new(meta);
            let summary = entry.summary(Level::Status);
            st.entries.insert(turn_id.clone(), entry);
            self.append(
                st,
                out,
                &turn_id,
                None,
                EventBody::TurnStarted(Box::new(summary)),
            );
            self.enforce(st, out);
            if st.entries.len() > self.limits.entries {
                self.over_cap.fetch_add(1, Ordering::Relaxed);
                OVER_CAP.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(
                    entries = st.entries.len(),
                    cap = self.limits.entries,
                    "activity entry cap exceeded: every entry is live"
                );
            }
            true
        });
        if !opened {
            tracing::warn!(%turn_id, "activity entry already open; the second turn is not tracked");
            return inert;
        }
        self.count_stored();
        ActivityTurn {
            hub: self.clone(),
            turn_id,
            ended: false,
        }
    }

    /// The calls of an entry (of one run, or the entry's own loop when `run_id` is `None`) that have a `tool.started` and no `tool.finished`,
    /// in call order: `(call_id, call_index, tool)`.
    pub(crate) fn open_calls(
        &self,
        turn_id: &str,
        run_id: Option<Uuid>,
    ) -> Vec<(String, Option<u32>, String)> {
        if !self.enabled() {
            return Vec::new();
        }
        let mut open: Vec<_> = self.with_state(|st| {
            st.entries.get(turn_id).map_or_else(Vec::new, |e| {
                e.open_calls
                    .iter()
                    .filter(|((run, _), _)| *run == run_id)
                    .map(|((_, id), (index, tool))| (id.clone(), *index, tool.clone()))
                    .collect()
            })
        });
        open.sort_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));
        open
    }

    pub fn tap(self: &Arc<Self>, turn_id: &str) -> ActivityTap {
        ActivityTap {
            hub: self.clone(),
            turn_id: turn_id.to_string(),
            run: None,
        }
    }

    /// Routes approval events of a background or capability-started run to its entry.
    pub fn register_run(&self, run: Uuid, entry_turn_id: &str) {
        if !self.enabled() {
            return;
        }
        self.with_state(|st| {
            if let Some(e) = st
                .entries
                .get_mut(entry_turn_id)
                .filter(|e| e.ended.is_none())
            {
                e.runs.push(run);
                st.runs.insert(run, entry_turn_id.to_string());
            }
        });
    }

    pub fn unregister_run(&self, run: Uuid) {
        if !self.enabled() {
            return;
        }
        self.with_state(|st| {
            if let Some(id) = st.runs.remove(&run) {
                if let Some(e) = st.entries.get_mut(&id) {
                    e.runs.retain(|r| *r != run);
                }
            }
        });
    }

    /// Feeds an approval event to the entry of its run (when registered), else of its turn.
    pub fn approval_event(&self, ev: &ApprovalEvent) {
        if !self.enabled() {
            return;
        }
        let (view, pending) = match ev {
            ApprovalEvent::Created(v) => (v, true),
            ApprovalEvent::Resolved(v) => (v, false),
        };
        let run_id = view.agent_run.as_ref().map(|l| l.id);
        let turn_id = run_id
            .and_then(|r| self.with_state(|st| st.runs.get(&r).cloned()))
            .unwrap_or_else(|| view.turn_id.clone());
        let body = if pending {
            EventBody::ApprovalPending {
                approval_id: view.id,
                tool: crate::turn::failure::sanitize_tool_name(&view.tool),
                expires_at: view.expires_at,
                parked: view.parked,
            }
        } else {
            EventBody::ApprovalResolved {
                approval_id: view.id,
                tool: crate::turn::failure::sanitize_tool_name(&view.tool),
                state: view.state.as_str().to_string(),
                resolution: view.resolution.map(|r| r.as_str().to_string()),
            }
        };
        self.publish(&turn_id, run_id, body);
    }

    /// Publishes `turn.ended` for a live entry and marks it ended (the counters come from the entry).
    fn end_entry(&self, turn_id: &str, outcome: Outcome) {
        if !self.enabled() {
            return;
        }
        let stored = self.with_state_out(|st, out| {
            let Some(e) = st.entries.get(turn_id).filter(|e| e.ended.is_none()) else {
                return false;
            };
            let ended_at = Utc::now();
            let body = EventBody::TurnEnded {
                outcome,
                ended_at,
                model_calls: e.model_calls,
                input_tokens: e.input_tokens,
                output_tokens: e.output_tokens,
            };
            if !self.append(st, out, turn_id, None, body) {
                return false;
            }
            st.ended_counter += 1;
            let order = st.ended_counter;
            let now = Instant::now();
            let mut runs = Vec::new();
            if let Some(e) = st.entries.get_mut(turn_id) {
                e.ended = Some(Ended {
                    ended_at,
                    order,
                    outcome,
                });
                runs = std::mem::take(&mut e.runs);
                // A cancelled, timed-out or failed turn's approvals die with it; their later `approval.resolved` saturates at zero.
                if matches!(
                    outcome,
                    Outcome::Cancelled | Outcome::TimedOut | Outcome::Failed
                ) {
                    e.pending_approvals = 0;
                }
            }
            for r in runs {
                st.runs.remove(&r);
            }
            st.ended_queue.push_back((now, order, turn_id.to_string()));
            self.enforce(st, out);
            true
        });
        if stored {
            self.count_stored();
        } else {
            self.count_no_entry();
        }
    }

    /// The reader's visible entries: live first, then by `started_at` descending.
    pub fn visible_summaries(
        &self,
        r: &impl Viewer,
        conversation: Option<Uuid>,
        turn: Option<&str>,
    ) -> Vec<TurnSummary> {
        self.snapshot(r, conversation, turn)
            .1
            .into_iter()
            .map(|(s, _)| s)
            .collect()
    }

    /// `visible_summaries` with whether the reader owns each entry, and the newest seq published when it was read (taken under the same
    /// lock): every event with a seq at or below it is reflected in the summaries, so a stream that subscribed first skips those and
    /// sends the rest.
    pub fn snapshot(
        &self,
        r: &impl Viewer,
        conversation: Option<Uuid>,
        turn: Option<&str>,
    ) -> (u64, Vec<(TurnSummary, bool)>) {
        self.with_state(|st| (st.last_seq, st.visible(r, conversation, turn)))
    }

    /// The turn ids of every entry the hub holds, whoever may see them.
    pub fn turn_ids(&self) -> Vec<String> {
        self.with_state(|st| st.entries.keys().cloned().collect())
    }

    /// [`ActivityHub::visible_summaries`] with the turn ids of EVERY entry the hub holds (whoever may see them), read under one lock: the
    /// activity list leaves those ids out of its row query, so an entry opened between two reads is in one source or the other.
    pub fn visible_with_ids(
        &self,
        r: &impl Viewer,
        conversation: Option<Uuid>,
    ) -> (Vec<TurnSummary>, Vec<String>) {
        self.with_state(|st| {
            let summaries = st.visible(r, conversation, None).into_iter().map(|(s, _)| s).collect();
            (summaries, st.entries.keys().cloned().collect())
        })
    }

    /// `None` when the entry is unknown or not visible to the reader (the two are indistinguishable).
    pub fn turn_view(&self, r: &impl Viewer, turn_id: &str) -> Option<TurnView> {
        self.with_state(|st| {
            let e = st.entries.get(turn_id)?;
            let level = r.level_of(&e.meta)?;
            Some(TurnView {
                summary: e.summary(level),
                is_owner: r.owns(&e.meta),
                events: e.events.iter().cloned().collect(),
                dropped: e.dropped,
            })
        })
    }

    /// Every visible buffered event with a seq above `after_seq`, in seq order; `turn` limits it to one entry.
    pub fn replay_after(&self, r: &impl Viewer, after_seq: u64, turn: Option<&str>) -> Replay {
        self.with_state(|st| {
            if after_seq > st.last_seq {
                return Replay::Future;
            }
            let mut out = Vec::new();
            for e in st
                .entries
                .values()
                .filter(|e| turn.is_none_or(|t| e.meta.turn_id == t))
            {
                if r.level_of(&e.meta).is_none() {
                    continue;
                }
                if e.last_dropped_seq > after_seq {
                    return Replay::TooOld;
                }
                out.extend(
                    e.events
                        .iter()
                        .filter(|ev| ev.seq > after_seq)
                        .map(|ev| (e.meta.clone(), ev.clone())),
                );
            }
            out.sort_by_key(|(_, ev)| ev.seq);
            Replay::Events(out)
        })
    }

    /// `true` the first time `admin` is recorded for the entry (the route then writes the audit row); `false` afterwards or for an
    /// unknown entry.
    pub fn first_detail_by(&self, turn_id: &str, admin: PrincipalId) -> bool {
        self.with_state(|st| {
            st.entries
                .get_mut(turn_id)
                .is_some_and(|e| e.audited.insert(admin))
        })
    }

    /// Undoes `first_detail_by` for the pair, when the route could not write the audit row (so the next delivery retries it).
    pub fn forget_detail_by(&self, turn_id: &str, admin: PrincipalId) {
        self.with_state(|st| {
            if let Some(e) = st.entries.get_mut(turn_id) {
                e.audited.remove(&admin);
            }
        });
    }
}

/// The RAII handle of an open entry. `end` publishes `turn.ended`; dropping it without `end` publishes `failed` when panicking and
/// `cancelled` otherwise.
pub struct ActivityTurn {
    hub: Arc<ActivityHub>,
    turn_id: String,
    ended: bool,
}

impl ActivityTurn {
    pub fn tap(&self) -> ActivityTap {
        if self.ended {
            // An inert guard (disabled hub, or a duplicate open) must not publish into the entry that exists.
            return ActivityTap::disabled_ref().clone();
        }
        self.hub.tap(&self.turn_id)
    }

    pub fn turn_id(&self) -> &str {
        &self.turn_id
    }

    pub fn end(mut self, outcome: Outcome) {
        self.ended = true;
        self.hub.end_entry(&self.turn_id, outcome);
    }
}

impl Drop for ActivityTurn {
    fn drop(&mut self) {
        if !self.ended {
            let outcome = if std::thread::panicking() {
                Outcome::Failed
            } else {
                Outcome::Cancelled
            };
            self.hub.end_entry(&self.turn_id, outcome);
        }
    }
}

/// The entry info of a main-loop turn: the conversation's recorded kind and the owner's username, read once. `None` when the hub is
/// disabled. A failed read degrades (kind unknown, no username), never fails the turn.
pub async fn open_info(deps: &TurnDeps, ctx: &TurnContext) -> Option<EntryInfo> {
    if !deps.turn_control.activity().enabled() {
        return None;
    }
    let conversation_kind = match kubeclaw_store::conversation::conversation_kind(&deps.pool, ctx.conversation.0).await {
        Ok(kind) => match kind.flatten() {
            Some(1) => ConversationKind::Direct,
            Some(2) => ConversationKind::Group,
            _ => ConversationKind::Unknown,
        },
        Err(error) => {
            tracing::warn!(%error, turn_id = %ctx.turn_id.0, "reading the conversation kind for the activity entry failed");
            ConversationKind::Unknown
        }
    };
    let (owner_name, owner_integration) = match kubeclaw_store::rbac::username_and_integration(&deps.pool, ctx.principal.0).await {
        Ok(Some((name, integration))) => (Some(name), integration),
        Ok(None) => (None, false),
        Err(error) => {
            tracing::warn!(%error, turn_id = %ctx.turn_id.0, "reading the owner's username for the activity entry failed");
            (None, false)
        }
    };
    // Fail closed: if the instance's output settings cannot be read, neither detail nor members is allowed.
    let (detail_allowed, members_allowed) = match kubeclaw_store::channel_instance_output(
        &deps.pool,
        &ctx.channel_instance,
    )
    .await
    {
        Ok(settings) => (settings.activity_detail, settings.activity_members),
        Err(error) => {
            tracing::warn!(%error, turn_id = %ctx.turn_id.0, "reading the output settings for the activity entry failed; detail and members stay off");
            (false, false)
        }
    };
    let kind = match ctx.kind {
        TurnKind::Inbound => EntryKind::Inbound,
        TurnKind::Scheduled => EntryKind::Scheduled,
        TurnKind::TaskResult => EntryKind::TaskResult,
        TurnKind::AgentRun { .. } => EntryKind::AgentRun,
    };
    Some(EntryInfo {
        turn_id: ctx.turn_id.0.clone(),
        kind,
        parent_turn_id: None,
        run: None,
        owner: ctx.principal,
        owner_name,
        owner_integration,
        conversation_id: ctx.conversation.0,
        channel_instance: ctx.channel_instance.clone(),
        conversation_ref: ctx.conversation_ref.clone(),
        conversation_kind,
        model: deps.model.clone(),
        context_window_tokens: deps.context_window_tokens,
        detail_allowed,
        members_allowed,
    })
}

/// How a run's end reads as its entry's `turn.ended` outcome: the run's own ending, with a run that stopped on its limits (iterations,
/// context) still `completed` (it delivered a report).
pub fn run_outcome(status: RunStatus) -> Outcome {
    match status {
        RunStatus::Failed => Outcome::Failed,
        RunStatus::Cancelled => Outcome::Cancelled,
        RunStatus::TimedOut => Outcome::TimedOut,
        _ => Outcome::Completed,
    }
}

/// The entry of a run that has one of its own (a capability-started or a background run, spec 4.2) with its run-tagged tap and the open
/// `RunScope`. `end` publishes `run.ended` and then `turn.ended`; a drop without it closes both as cancelled (the scope first).
pub struct RunEntry {
    // Field order is drop order: `run.ended` precedes `turn.ended`.
    scope: Option<RunScope>,
    turn: Option<ActivityTurn>,
    tap: ActivityTap,
}

impl RunEntry {
    /// The tap of the run: its events carry the run's id and land in the run's entry.
    pub fn tap(&self) -> &ActivityTap {
        &self.tap
    }

    /// The run ended with `status`: `run.ended`, then `turn.ended` with the matching outcome.
    pub fn end(mut self, status: RunStatus, counts: &RunCounts) {
        if let Some(scope) = self.scope.take() {
            scope.end(status, counts);
        }
        if let Some(turn) = self.turn.take() {
            turn.end(run_outcome(status));
        }
    }

    /// A background run parked on an approval (erratum E6): `run.ended{status:"waiting"}` last, and the entry ends `completed`. The
    /// resumed execution opens a new entry.
    pub fn wait(mut self, counts: &RunCounts) {
        if let Some(scope) = self.scope.take() {
            scope.end(RunStatus::Waiting, counts);
        }
        if let Some(turn) = self.turn.take() {
            turn.end(Outcome::Completed);
        }
    }
}

/// Opens the entry of a run that has its own (`kind agent_run`, key `key`, parent `parent_turn_id`), registers the run in the hub's run
/// index so its approvals route there, and publishes `run.started`. The owner, conversation and instance come from `ctx` (for a
/// capability-started run the delegation's, for a background run the run row's). With the hub disabled it publishes nothing.
pub async fn open_run_entry(
    deps: &TurnDeps,
    ctx: &TurnContext,
    key: String,
    parent_turn_id: &str,
    label: RunLabel,
) -> RunEntry {
    let hub = deps.turn_control.activity();
    let turn = match open_info(deps, ctx).await {
        Some(mut info) => {
            info.turn_id = key;
            info.kind = EntryKind::AgentRun;
            info.parent_turn_id = Some(parent_turn_id.to_string());
            info.run = Some(label.clone());
            let turn = hub.open(info);
            hub.register_run(label.id, turn.turn_id());
            Some(turn)
        }
        None => None,
    };
    let tap = turn
        .as_ref()
        .map_or_else(|| ActivityTap::disabled_ref().clone(), ActivityTurn::tap)
        .for_run(label, None);
    let scope = Some(tap.run_started(None));
    RunEntry { scope, turn, tap }
}

#[cfg(test)]
pub(crate) fn test_meta(
    turn_id: &str,
    owner: PrincipalId,
    conversation: Uuid,
    detail: bool,
    members: bool,
) -> EntryMeta {
    EntryMeta::from(test_info(turn_id, owner, conversation, detail, members))
}

#[cfg(test)]
fn test_info(
    turn_id: &str,
    owner: PrincipalId,
    conversation: Uuid,
    detail: bool,
    members: bool,
) -> EntryInfo {
    EntryInfo {
        turn_id: turn_id.to_string(),
        kind: EntryKind::Inbound,
        parent_turn_id: None,
        run: None,
        owner,
        owner_name: Some("alice".into()),
        owner_integration: false,
        conversation_id: conversation,
        channel_instance: "inst".into(),
        conversation_ref: "ref".into(),
        conversation_kind: ConversationKind::Direct,
        model: "m".into(),
        context_window_tokens: 200_000,
        detail_allowed: detail,
        members_allowed: members,
    }
}

#[cfg(test)]
mod tests;
