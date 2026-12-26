//! G6c capability health (docs/specs/2026-10-08-v2-capability-health.md sections 6, 9, 10, 13): the pure state machine, the
//! write throttle and the shared handle. In-memory state is authoritative for the circuit breaker (no DB read per turn); the
//! database feeds the admin surface and restores hysteresis across a restart. `last_error` is built ONLY from an error class
//! and an HTTP status (decision 7): this module never sees a reqwest error, a URL, a body or a header.
use super::{classify, ErrorClass};
use chrono::{DateTime, Utc};
use kubeclaw_store::capability_health::{self as store, HealthRow};
use sqlx::PgPool;
use std::collections::hash_map::Entry::{Occupied, Vacant};
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

pub const DEGRADED_AFTER: u32 = 1;
pub const UNREACHABLE_AFTER: u32 = 3;
/// The column is INTEGER; a counter that large is "a very long outage", not a reason to overflow.
pub const FAILURE_SATURATION: u32 = 1_000_000;
/// A steady-state row is rewritten at most this often (spec section 10).
pub const WRITE_REFRESH_SECS: i64 = 60;

pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

pub fn system_clock() -> Clock {
    Arc::new(Utc::now)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Unknown,
    Healthy,
    Degraded,
    Unreachable,
}

impl Status {
    /// Every variant (a unit test ties it to an exhaustive `match`, so a new variant cannot be forgotten).
    pub const ALL: &'static [Self] = &[
        Self::Unknown,
        Self::Healthy,
        Self::Degraded,
        Self::Unreachable,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Status::Unknown => "unknown",
            Status::Healthy => "healthy",
            Status::Degraded => "degraded",
            Status::Unreachable => "unreachable",
        }
    }

    pub fn parse(s: &str) -> Option<Status> {
        match s {
            "unknown" => Some(Status::Unknown),
            "healthy" => Some(Status::Healthy),
            "degraded" => Some(Status::Degraded),
            "unreachable" => Some(Status::Unreachable),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Observation {
    Success,
    /// The capability ANSWERED (a 4xx or an MCP error to a probe): healthy for breaker purposes, code kept (clarification (b)).
    Reachable(String),
    Failure(ErrorClass, Option<u16>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// A real `tools/list` (per-turn or `/mcp`): no user arguments are in the request, so every transport-level failure
    /// advances; user-specific outcomes are ignored (spec 9.3).
    Listing,
    /// A real `tools/call` or hook call. Its request carries user-chosen arguments, so a 5xx / invalid body / timeout
    /// can be argument-dependent; only failures BEFORE the capability answers (it cannot be dialled) advance (Correction C4).
    Call,
    /// The background prober: its identity is not a user, so an answer of any kind proves the server is up.
    Probe,
}

/// The ONE place the transport-only rule lives (spec 6.2, 9.3).
pub fn observe<T>(outcome: &anyhow::Result<T>, source: Source) -> Option<Observation> {
    match outcome {
        Ok(_) => Some(Observation::Success),
        Err(e) => match (classify(e), source) {
            (Some((class, status)), Source::Call) if class.before_response() => {
                Some(Observation::Failure(class, status))
            }
            (Some(_), Source::Call) => None,
            (Some((class, status)), _) if class.advances() => {
                Some(Observation::Failure(class, status))
            }
            (Some((class, status)), Source::Probe) => {
                Some(Observation::Reachable(class.code(status)))
            }
            (Some(_), Source::Listing) => None,
            (None, Source::Probe) => Some(Observation::Failure(ErrorClass::Unclassified, None)),
            (None, Source::Listing | Source::Call) => None,
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthState {
    pub status: Status,
    pub consecutive_failures: u32,
    pub last_ok_at: Option<DateTime<Utc>>,
    pub last_checked_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
}

impl HealthState {
    pub fn unknown() -> Self {
        HealthState {
            status: Status::Unknown,
            consecutive_failures: 0,
            last_ok_at: None,
            last_checked_at: None,
            last_error: None,
        }
    }

    pub fn step(&self, obs: &Observation, now: DateTime<Utc>) -> HealthState {
        let mut next = self.clone();
        match obs {
            Observation::Success => next.heal(now, None),
            Observation::Reachable(code) => next.heal(now, Some(code.clone())),
            Observation::Failure(class, status) => {
                let code = class.code(*status);
                next.consecutive_failures = self
                    .consecutive_failures
                    .saturating_add(1)
                    .min(FAILURE_SATURATION);
                next.last_checked_at = Some(now);
                next.last_error = Some(code);
                if next.consecutive_failures >= UNREACHABLE_AFTER {
                    next.status = Status::Unreachable;
                } else if next.consecutive_failures >= DEGRADED_AFTER {
                    next.status = Status::Degraded;
                }
            }
        }
        next
    }

    fn heal(&mut self, now: DateTime<Utc>, last_error: Option<String>) {
        self.status = Status::Healthy;
        self.consecutive_failures = 0;
        self.last_ok_at = Some(now);
        self.last_checked_at = Some(now);
        self.last_error = last_error;
    }
}

/// What the last DB write decision recorded (the throttle's memory).
#[derive(Debug, Clone)]
struct Persisted {
    at: DateTime<Utc>,
    status: Status,
    failures_bucket: u32,
}

/// Spec section 10: write on a state change, when `min(failures, 3)` changed (the first three failures persist; the
/// saturated counter does not write per probe), when nothing was persisted yet (fresh or reset), or when the row is stale.
fn write_due(persisted: Option<&Persisted>, state: &HealthState, now: DateTime<Utc>) -> bool {
    let Some(p) = persisted else { return true };
    p.status != state.status
        || p.failures_bucket != state.consecutive_failures.min(UNREACHABLE_AFTER)
        || now - p.at >= chrono::Duration::seconds(WRITE_REFRESH_SECS)
}

struct Entry {
    state: HealthState,
    /// Issued by `reset` from the handle's global counter; an observation carrying another epoch is dropped (SD5).
    epoch: u64,
    persisted: Option<Persisted>,
}

impl Entry {
    fn unknown() -> Self {
        Entry {
            state: HealthState::unknown(),
            epoch: 0,
            persisted: None,
        }
    }

    fn from_row(r: &HealthRow) -> Self {
        let status = Status::parse(&r.status).unwrap_or_else(|| {
            // The DB CHECK makes this unreachable; if it ever happens, say so rather than silently restart as unknown.
            tracing::warn!(capability = ?r.name, status = ?r.status, "unparsable persisted capability health status; treating as unknown");
            Status::Unknown
        });
        let failures = u32::try_from(r.consecutive_failures)
            .unwrap_or(0)
            .min(FAILURE_SATURATION);
        Entry {
            state: HealthState {
                status,
                consecutive_failures: failures,
                last_ok_at: r.last_ok_at,
                last_checked_at: r.last_checked_at,
                last_error: r.last_error.clone(),
            },
            epoch: 0,
            persisted: Some(Persisted {
                at: r.updated_at,
                status,
                failures_bucket: failures.min(UNREACHABLE_AFTER),
            }),
        }
    }
}

/// What the admin API serves (spec section 12). Built from the TABLE row; `unknown()` is the shape of a capability with no
/// row. Timestamps are RFC 3339 UTC with milliseconds (convention 9).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct HealthView {
    pub status: String,
    pub consecutive_failures: i32,
    pub last_ok_at: Option<String>,
    pub last_checked_at: Option<String>,
    pub last_error: Option<String>,
}

fn rfc3339(t: DateTime<Utc>) -> String {
    crate::admin::timefmt::rfc3339(t)
}

impl HealthView {
    pub fn unknown() -> Self {
        HealthView {
            status: Status::Unknown.as_str().to_string(),
            consecutive_failures: 0,
            last_ok_at: None,
            last_checked_at: None,
            last_error: None,
        }
    }

    pub fn from_row(r: &HealthRow) -> Self {
        HealthView {
            status: r.status.clone(),
            consecutive_failures: r.consecutive_failures,
            last_ok_at: r.last_ok_at.map(rfc3339),
            last_checked_at: r.last_checked_at.map(rfc3339),
            last_error: r.last_error.clone(),
        }
    }
}

fn row_of(
    name: &str,
    s: &HealthState,
    seq: i64,
    writer: Option<Uuid>,
    now: DateTime<Utc>,
) -> HealthRow {
    HealthRow {
        name: name.to_string(),
        status: s.status.as_str().to_string(),
        consecutive_failures: i32::try_from(s.consecutive_failures).unwrap_or(i32::MAX),
        last_ok_at: s.last_ok_at,
        last_checked_at: s.last_checked_at,
        last_error: s.last_error.clone(),
        seq,
        writer,
        updated_at: now,
    }
}

struct Inner {
    pool: Option<PgPool>,
    clock: Clock,
    entries: Mutex<HashMap<String, Entry>>,
    writes: AtomicU64,
    pending: AtomicU64,
    /// Write ordering (Correction C2): handed out under the `entries` lock, so seq order == state order. Seeded from the
    /// table's `max(seq)` on `load`, so a restarted process never issues a seq the table already refuses.
    last_seq: AtomicI64,
    /// This replica's identity, stamped on every write (HA-D7); `None` stores NULL.
    writer: Option<Uuid>,
    /// Epoch source (review I4): globally monotonic across `reset`/`forget`, so a deleted-then-re-registered name can never
    /// reuse an epoch an in-flight observation still carries.
    next_epoch: AtomicU64,
}

/// The shared health handle (SD4). Cloning is cheap. `disabled()` is the default of every constructor except the
/// coordinator binary's, so existing tests keep their behaviour.
#[derive(Clone)]
pub struct CapabilityHealth {
    inner: Option<Arc<Inner>>,
}

impl CapabilityHealth {
    pub fn disabled() -> Self {
        CapabilityHealth { inner: None }
    }

    fn build(
        pool: Option<PgPool>,
        clock: Clock,
        entries: HashMap<String, Entry>,
        last_seq: i64,
    ) -> Self {
        CapabilityHealth {
            inner: Some(Arc::new(Inner {
                pool,
                clock,
                entries: Mutex::new(entries),
                writes: AtomicU64::new(0),
                pending: AtomicU64::new(0),
                last_seq: AtomicI64::new(last_seq),
                writer: None,
                next_epoch: AtomicU64::new(0),
            })),
        }
    }

    /// Stamps every later write with this replica's id, so two replicas' writes are ordered by arrival rather than by their
    /// unrelated `seq` counters (HA-D7). Call before the handle is cloned.
    pub fn with_writer(mut self, writer: Uuid) -> Self {
        let disabled = self.inner.is_none();
        let inner = self.inner.as_mut().and_then(Arc::get_mut);
        // A cloned handle would drop the writer silently; the caller stamps before cloning.
        debug_assert!(
            inner.is_some() || disabled,
            "with_writer called on a shared or disabled handle"
        );
        if let Some(inner) = inner {
            inner.writer = Some(writer);
        }
        self
    }

    pub fn new(pool: PgPool) -> Self {
        Self::build(Some(pool), system_clock(), HashMap::new(), 0)
    }

    pub fn new_with_clock(pool: PgPool, clock: Clock) -> Self {
        Self::build(Some(pool), clock, HashMap::new(), 0)
    }

    pub fn in_memory(clock: Clock) -> Self {
        Self::build(None, clock, HashMap::new(), 0)
    }

    /// Restores every persisted row (spec 13): an `unreachable` capability stays hidden from the very first turn, a
    /// `degraded` one keeps its failure count. A capability with no row is simply `unknown`.
    pub async fn load(pool: PgPool) -> anyhow::Result<Self> {
        let mut entries = HashMap::new();
        let mut last_seq = 0;
        for row in store::load_all(&pool).await? {
            last_seq = last_seq.max(row.seq);
            entries.insert(row.name.clone(), Entry::from_row(&row));
        }
        Ok(Self::build(Some(pool), system_clock(), entries, last_seq))
    }

    /// Re-reads every persisted row into memory (HA-D7): a replica promoted to leader starts its probing from what the old leader
    /// wrote, not from the rows it loaded at its own start. A row replaces its entry's state and keeps the entry's epoch (a `reset`
    /// in flight stays effective); an entry without a row (a capability that has none) is left alone. The sequence counter only moves
    /// forward.
    pub async fn reload(&self) -> anyhow::Result<()> {
        let Some(inner) = &self.inner else {
            return Ok(());
        };
        let Some(pool) = &inner.pool else {
            return Ok(());
        };
        let rows = store::load_all(pool).await?;
        let mut map = inner.entries.lock().unwrap_or_else(|p| p.into_inner());
        for row in &rows {
            inner.last_seq.fetch_max(row.seq, Ordering::Relaxed);
            let mut fresh = Entry::from_row(row);
            if let Some(old) = map.get(&row.name) {
                fresh.epoch = old.epoch;
            }
            map.insert(row.name.clone(), fresh);
        }
        Ok(())
    }

    /// The registry generation moved (HA R5): resets every entry that is not `unknown` and has no row any more. A manifest PUT or a
    /// delete removes the row in its own transaction, and the replica that wrote it called `reset`/`forget` itself; this is that
    /// effect on every other replica. `reset` bumps the entry's epoch, which is part of the listing cache key. Entries with a row
    /// are left alone (`reload` owns them). A no-op without a pool.
    pub async fn sync_deleted(&self) -> anyhow::Result<()> {
        let Some(inner) = &self.inner else {
            return Ok(());
        };
        let Some(pool) = &inner.pool else {
            return Ok(());
        };
        let rows = store::load_all(pool).await?;
        let with_row: std::collections::HashSet<&str> =
            rows.iter().map(|r| r.name.as_str()).collect();
        let stale: Vec<String> = self
            .with_entries(|m| {
                m.iter()
                    .filter(|(n, e)| {
                        e.state.status != Status::Unknown && !with_row.contains(n.as_str())
                    })
                    .map(|(n, _)| n.clone())
                    .collect()
            })
            .unwrap_or_default();
        for name in stale {
            self.reset(&name);
        }
        Ok(())
    }

    fn with_entries<R>(&self, f: impl FnOnce(&mut HashMap<String, Entry>) -> R) -> Option<R> {
        let inner = self.inner.as_ref()?;
        let mut map = inner.entries.lock().unwrap_or_else(|p| p.into_inner());
        Some(f(&mut map))
    }

    /// Memory only (no DB read per turn): the breaker's one question.
    pub fn is_unreachable(&self, name: &str) -> bool {
        self.with_entries(|m| {
            m.get(name)
                .is_some_and(|e| e.state.status == Status::Unreachable)
        })
        .unwrap_or(false)
    }

    /// Read BEFORE dialling; pass it back with the observation (SD5).
    pub fn epoch(&self, name: &str) -> u64 {
        self.with_entries(|m| m.get(name).map_or(0, |e| e.epoch))
            .unwrap_or(0)
    }

    pub fn snapshot(&self, name: &str) -> Option<HealthState> {
        self.with_entries(|m| m.get(name).map(|e| e.state.clone()))
            .flatten()
    }

    /// Records the outcome of a real listing (`Source::Listing`) or call/hook (`Source::Call`).
    pub fn record_outcome<T>(
        &self,
        name: &str,
        epoch: u64,
        source: Source,
        outcome: &anyhow::Result<T>,
    ) {
        if let Some(obs) = observe(outcome, source) {
            self.record(name, epoch, obs);
        }
    }

    pub fn record(&self, name: &str, epoch: u64, obs: Observation) {
        let Some(inner) = &self.inner else { return };
        let now = (inner.clock)();
        let write = {
            let mut map = inner.entries.lock().unwrap_or_else(|p| p.into_inner());
            // No entry: only a never-registered/never-reset name (epoch 0) starts one. An observation carrying a
            // non-zero epoch belongs to a registration that `forget` removed; it must not leave a ghost entry.
            let entry = match map.entry(name.to_string()) {
                Occupied(e) => e.into_mut(),
                Vacant(v) if epoch == 0 => v.insert(Entry::unknown()),
                Vacant(_) => return,
            };
            if entry.epoch != epoch {
                return; // an observation of a superseded registration (SD5)
            }
            let before = entry.state.status;
            let next = entry.state.step(&obs, now);
            if next.status != before {
                // Names and codes only (security invariant 1).
                let (from, to) = (before.as_str(), next.status.as_str());
                if next.status == Status::Healthy {
                    tracing::info!(capability = ?name, from, to, "capability health changed");
                } else {
                    tracing::warn!(capability = ?name, from, to, last_error = ?next.last_error, "capability health changed");
                }
            }
            entry.state = next;
            if write_due(entry.persisted.as_ref(), &entry.state, now) {
                entry.persisted = Some(Persisted {
                    at: now,
                    status: entry.state.status,
                    failures_bucket: entry.state.consecutive_failures.min(UNREACHABLE_AFTER),
                });
                // Under the lock: seq order is state order, whatever order the spawned writes run in.
                let seq = inner.last_seq.fetch_add(1, Ordering::Relaxed) + 1;
                Some(row_of(name, &entry.state, seq, inner.writer, now))
            } else {
                None
            }
        };
        let Some(row) = write else { return };
        inner.writes.fetch_add(1, Ordering::Relaxed);
        let (Some(pool), Ok(handle)) = (inner.pool.clone(), tokio::runtime::Handle::try_current())
        else {
            return;
        };
        inner.pending.fetch_add(1, Ordering::SeqCst);
        let inner = inner.clone();
        handle.spawn(async move {
            // Ordered by `seq` in SQL (SD6, Correction C2); a failure leaves the in-memory state standing.
            if let Err(e) = store::upsert(&pool, &row).await {
                tracing::warn!(error = ?e, capability = ?row.name, "persisting capability health failed; the in-memory state stands");
            }
            inner.pending.fetch_sub(1, Ordering::SeqCst);
        });
    }

    /// A manifest changed (or was created): back to `unknown`, observations of the old registration are dropped, and the
    /// next observation writes. The PUT transaction already deleted the row.
    pub fn reset(&self, name: &str) {
        // Globally monotonic (review I4): deriving it from the current entry restarts at 1 after `forget`, so an
        // observation read at epoch 1 BEFORE a delete would be accepted by the re-registered capability.
        let Some(inner) = &self.inner else { return };
        // Allocated UNDER the entries lock, so two racing resets cannot publish their epochs in the opposite order.
        self.with_entries(|m| {
            let epoch = inner.next_epoch.fetch_add(1, Ordering::Relaxed) + 1;
            m.insert(
                name.to_string(),
                Entry {
                    epoch,
                    ..Entry::unknown()
                },
            );
        });
    }

    /// The capability was deleted: drop its memory entry. An in-flight observation that carries a non-zero epoch is dropped
    /// by `record` (no ghost entry). ponytail: one that read epoch 0 (a name never `reset` since start) can still re-create
    /// an `unknown` entry; a re-registration `reset`s it, and the upsert's EXISTS guard keeps the table clean.
    pub fn forget(&self, name: &str) {
        self.with_entries(|m| m.remove(name));
    }

    #[doc(hidden)]
    pub fn writes_started(&self) -> u64 {
        self.inner
            .as_ref()
            .map_or(0, |i| i.writes.load(Ordering::Relaxed))
    }

    /// Test hook: waits (at most 10 s) until every spawned write has finished.
    #[doc(hidden)]
    pub async fn wait_for_writes(&self) {
        let Some(inner) = &self.inner else { return };
        for _ in 0..1000 {
            if inner.pending.load(Ordering::SeqCst) == 0 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capability::{CapabilityError, ErrorClass};
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct ManualClock(Arc<Mutex<DateTime<Utc>>>);
    impl ManualClock {
        fn new() -> Self {
            Self(Arc::new(Mutex::new(Utc::now())))
        }
        fn advance(&self, secs: i64) {
            *self.0.lock().unwrap() += chrono::Duration::seconds(secs);
        }
        fn clock(&self) -> Clock {
            let t = self.0.clone();
            Arc::new(move || *t.lock().unwrap())
        }
    }

    fn typed(class: ErrorClass, status: Option<u16>) -> anyhow::Result<()> {
        Err(CapabilityError::err(
            class,
            status,
            "capability at http://u:p@h/mcp?token=abc answered HTTP",
        ))
    }

    fn fail(c: ErrorClass, s: Option<u16>) -> Observation {
        Observation::Failure(c, s)
    }

    #[test]
    fn observe_table() {
        use ErrorClass::*;
        let ok: anyhow::Result<()> = Ok(());
        // Ok (including a tools/call whose result had isError: true, SD3) is a success from either source.
        assert_eq!(observe(&ok, Source::Listing), Some(Observation::Success));
        assert_eq!(observe(&ok, Source::Probe), Some(Observation::Success));
        // Transport-level classes advance from a listing and from the prober.
        for (c, s) in [
            (ConnectRefused, None),
            (Dns, None),
            (Timeout, None),
            (Tls, None),
            (Connection, None),
            (Http5xx, Some(503)),
            (InvalidResponse, None),
        ] {
            assert_eq!(
                observe(&typed(c, s), Source::Listing),
                Some(fail(c, s)),
                "{c:?}"
            );
            assert_eq!(
                observe(&typed(c, s), Source::Probe),
                Some(fail(c, s)),
                "{c:?}"
            );
        }
        // A call/hook carries user-chosen arguments: ONLY a failure before the capability answers advances (C4).
        for (c, s) in [
            (ConnectRefused, None),
            (Dns, None),
            (Tls, None),
            (Connection, None),
        ] {
            assert_eq!(
                observe(&typed(c, s), Source::Call),
                Some(fail(c, s)),
                "{c:?}"
            );
        }
        for (c, s) in [
            (Timeout, None),
            (Http5xx, Some(503)),
            (InvalidResponse, None),
            (Http4xx, Some(401)),
            (McpError, None),
            (Unclassified, None),
        ] {
            assert_eq!(observe(&typed(c, s), Source::Call), None, "{c:?}");
        }
        assert_eq!(observe(&ok, Source::Call), Some(Observation::Success));
        // User-specific classes: NO observation opportunistically (not recorded, not even last_checked_at) ...
        assert_eq!(observe(&typed(Http4xx, Some(401)), Source::Listing), None);
        assert_eq!(observe(&typed(McpError, None), Source::Listing), None);
        // ... but a probe that was ANSWERED is reachable, with the code kept (clarification (b)).
        assert_eq!(
            observe(&typed(Http4xx, Some(401)), Source::Probe),
            Some(Observation::Reachable("http_401".into()))
        );
        assert_eq!(
            observe(&typed(McpError, None), Source::Probe),
            Some(Observation::Reachable("mcp_error".into()))
        );
        // Unclassified: ignored opportunistically, a failure of class `error` for the prober (SD2).
        let untyped: anyhow::Result<()> = Err(anyhow::anyhow!("FakeCapability: unreachable"));
        assert_eq!(observe(&untyped, Source::Listing), None);
        assert_eq!(
            observe(&untyped, Source::Probe),
            Some(fail(Unclassified, None))
        );
    }

    #[test]
    fn the_state_machine_walk() {
        let t0 = Utc::now();
        let s = HealthState::unknown();
        assert_eq!(
            (s.status, s.consecutive_failures, s.last_ok_at),
            (Status::Unknown, 0, None)
        );
        let s = s.step(&Observation::Success, t0);
        assert_eq!(
            (
                s.status,
                s.consecutive_failures,
                s.last_ok_at,
                s.last_checked_at,
                s.last_error.clone()
            ),
            (Status::Healthy, 0, Some(t0), Some(t0), None)
        );
        let t1 = t0 + chrono::Duration::seconds(30);
        let s = s.step(&fail(ErrorClass::Http5xx, Some(503)), t1);
        assert_eq!(
            (s.status, s.consecutive_failures, s.last_error.as_deref()),
            (Status::Degraded, 1, Some("http_503")),
            "healthy -> degraded on the 1st failure"
        );
        assert_eq!(s.last_ok_at, Some(t0), "a failure keeps last_ok_at");
        assert_eq!(s.last_checked_at, Some(t1));
        let s = s.step(&fail(ErrorClass::Timeout, None), t1);
        assert_eq!(
            (s.status, s.consecutive_failures, s.last_error.as_deref()),
            (Status::Degraded, 2, Some("timeout")),
            "the 2nd failure leaves it degraded"
        );
        let s = s.step(&fail(ErrorClass::ConnectRefused, None), t1);
        assert_eq!(
            (s.status, s.consecutive_failures, s.last_error.as_deref()),
            (Status::Unreachable, 3, Some("connect_refused")),
            "degraded -> unreachable on the 3rd"
        );
        let t2 = t1 + chrono::Duration::seconds(30);
        let s = s.step(&Observation::Success, t2);
        assert_eq!(
            (
                s.status,
                s.consecutive_failures,
                s.last_error.clone(),
                s.last_ok_at
            ),
            (Status::Healthy, 0, None, Some(t2)),
            "any success heals from unreachable"
        );
    }

    #[test]
    fn a_failure_from_unknown_reaches_unreachable_on_the_third() {
        let t = Utc::now();
        let mut s = HealthState::unknown();
        for (i, want) in [Status::Degraded, Status::Degraded, Status::Unreachable]
            .into_iter()
            .enumerate()
        {
            s = s.step(&fail(ErrorClass::Dns, None), t);
            assert_eq!((s.status, s.consecutive_failures), (want, i as u32 + 1));
        }
        assert_eq!(
            s.last_ok_at, None,
            "never healthy, still unreachable after three failures"
        );
    }

    #[test]
    fn a_success_between_failures_resets_the_counter() {
        let t = Utc::now();
        let mut s = HealthState::unknown();
        s = s.step(&fail(ErrorClass::Timeout, None), t);
        s = s.step(&fail(ErrorClass::Timeout, None), t);
        s = s.step(&Observation::Success, t);
        s = s.step(&fail(ErrorClass::Timeout, None), t);
        assert_eq!(
            (s.status, s.consecutive_failures),
            (Status::Degraded, 1),
            "two + success + one is NOT three in a row"
        );
    }

    #[test]
    fn a_reachable_observation_is_healthy_with_the_code_recorded() {
        let t = Utc::now();
        let s = HealthState::unknown().step(&Observation::Reachable("http_401".into()), t);
        assert_eq!(
            (
                s.status,
                s.consecutive_failures,
                s.last_error.as_deref(),
                s.last_ok_at
            ),
            (Status::Healthy, 0, Some("http_401"), Some(t))
        );
    }

    #[test]
    fn the_failure_counter_saturates_and_never_overflows() {
        let t = Utc::now();
        let mut s = HealthState::unknown();
        s.consecutive_failures = FAILURE_SATURATION;
        s.status = Status::Unreachable;
        let s = s.step(&fail(ErrorClass::Timeout, None), t);
        assert_eq!(s.consecutive_failures, FAILURE_SATURATION);
        let mut huge = HealthState::unknown();
        huge.consecutive_failures = u32::MAX;
        assert_eq!(
            huge.step(&fail(ErrorClass::Timeout, None), t)
                .consecutive_failures,
            FAILURE_SATURATION,
            "a hand-built state cannot overflow either"
        );
        assert!(
            i32::try_from(FAILURE_SATURATION).is_ok(),
            "the DB column is INTEGER"
        );
    }

    #[test]
    fn status_round_trips_its_database_spelling() {
        for s in [
            Status::Unknown,
            Status::Healthy,
            Status::Degraded,
            Status::Unreachable,
        ] {
            assert_eq!(Status::parse(s.as_str()), Some(s));
        }
        assert_eq!(Status::parse("HEALTHY"), None);
        assert_eq!(Status::parse(""), None);
    }

    #[test]
    fn write_due_table() {
        let t = Utc::now();
        let healthy = |f: u32| HealthState {
            status: Status::Healthy,
            consecutive_failures: f,
            ..HealthState::unknown()
        };
        let p = |status, bucket| Persisted {
            at: t,
            status,
            failures_bucket: bucket,
        };
        assert!(
            write_due(None, &healthy(0), t),
            "nothing persisted yet (fresh or reset): write"
        );
        let steady = p(Status::Healthy, 0);
        assert!(
            !write_due(
                Some(&steady),
                &healthy(0),
                t + chrono::Duration::seconds(59)
            ),
            "same state within 60 s: no write"
        );
        assert!(
            write_due(
                Some(&steady),
                &healthy(0),
                t + chrono::Duration::seconds(60)
            ),
            "60 s stale: refresh"
        );
        let degraded = |f: u32| HealthState {
            status: Status::Degraded,
            consecutive_failures: f,
            ..HealthState::unknown()
        };
        assert!(
            write_due(Some(&steady), &degraded(1), t),
            "a status change writes immediately"
        );
        // failures 1, 2, 3 each write (bucket changes); 4..n do not.
        assert!(write_due(Some(&p(Status::Degraded, 1)), &degraded(2), t));
        assert!(write_due(
            Some(&p(Status::Degraded, 2)),
            &HealthState {
                status: Status::Unreachable,
                consecutive_failures: 3,
                ..HealthState::unknown()
            },
            t
        ));
        let unreachable = |f: u32| HealthState {
            status: Status::Unreachable,
            consecutive_failures: f,
            ..HealthState::unknown()
        };
        for f in 4..50 {
            assert!(
                !write_due(
                    Some(&p(Status::Unreachable, 3)),
                    &unreachable(f),
                    t + chrono::Duration::seconds(1)
                ),
                "failure {f}: the saturated bucket does not write per probe"
            );
        }
    }

    #[test]
    fn rapid_observations_write_at_most_once_per_window() {
        let m = ManualClock::new();
        let h = CapabilityHealth::in_memory(m.clock());
        let e = h.epoch("docs");
        for _ in 0..200 {
            h.record("docs", e, Observation::Success);
        }
        assert_eq!(
            h.writes_started(),
            1,
            "200 successes inside one window: one write"
        );
        m.advance(59);
        h.record("docs", e, Observation::Success);
        assert_eq!(h.writes_started(), 1);
        m.advance(2);
        h.record("docs", e, Observation::Success);
        assert_eq!(h.writes_started(), 2, "61 s later the row is refreshed");
        h.record("docs", e, fail(ErrorClass::Http5xx, Some(503)));
        assert_eq!(h.writes_started(), 3, "a state change is immediate");
    }

    #[test]
    fn a_stale_epoch_observation_is_dropped() {
        let h = CapabilityHealth::in_memory(system_clock());
        let before = h.epoch("docs");
        h.reset("docs"); // a re-PUT happened while a probe of the OLD endpoint was in flight
        for _ in 0..3 {
            h.record("docs", before, fail(ErrorClass::ConnectRefused, None));
        }
        assert!(
            !h.is_unreachable("docs"),
            "observations of the old endpoint must not poison the new one"
        );
        assert_eq!(h.snapshot("docs").unwrap().status, Status::Unknown);
        // Positive control: the same observations with the CURRENT epoch count.
        let now = h.epoch("docs");
        assert_ne!(now, before);
        for _ in 0..3 {
            h.record("docs", now, fail(ErrorClass::ConnectRefused, None));
        }
        assert!(h.is_unreachable("docs"));
    }

    #[test]
    fn a_stale_epoch_survives_neither_forget_nor_reregistration() {
        // Review I4: delete + re-register must not restart the epoch at a value an in-flight observation already holds.
        let h = CapabilityHealth::in_memory(system_clock());
        h.reset("docs");
        let old = h.epoch("docs"); // a probe read this, then dialled the OLD registration
        h.forget("docs"); // the capability was deleted ...
        h.reset("docs"); // ... and re-registered under the same name
        assert_ne!(h.epoch("docs"), old, "an epoch is never reused");
        for _ in 0..3 {
            h.record("docs", old, fail(ErrorClass::ConnectRefused, None)); // the old probe finally reports
        }
        assert!(
            !h.is_unreachable("docs"),
            "the stale observation is dropped, not counted against the new registration"
        );
        assert_eq!(h.snapshot("docs").unwrap().status, Status::Unknown);
    }

    #[test]
    fn reset_returns_to_unknown_and_the_first_observation_after_it_writes() {
        let m = ManualClock::new();
        let h = CapabilityHealth::in_memory(m.clock());
        let e = h.epoch("docs");
        h.record("docs", e, Observation::Success);
        assert_eq!(h.writes_started(), 1);
        h.reset("docs");
        assert_eq!(h.snapshot("docs").unwrap().status, Status::Unknown);
        h.record("docs", h.epoch("docs"), Observation::Success);
        assert_eq!(
            h.writes_started(),
            2,
            "throttle bookkeeping was cleared: no stale 'already persisted'"
        );
    }

    #[test]
    fn the_breaker_selects_only_unreachable_and_disabled_never_hides() {
        let h = CapabilityHealth::in_memory(system_clock());
        let e = h.epoch("x");
        assert!(!h.is_unreachable("x"), "unknown is dialled");
        assert!(
            !h.is_unreachable("never-seen"),
            "a capability with no entry is unknown, never hidden"
        );
        h.record("x", e, fail(ErrorClass::Timeout, None));
        assert!(!h.is_unreachable("x"), "degraded is dialled");
        h.record("x", e, fail(ErrorClass::Timeout, None));
        h.record("x", e, fail(ErrorClass::Timeout, None));
        assert!(h.is_unreachable("x"));
        h.record("x", e, Observation::Success);
        assert!(!h.is_unreachable("x"), "healthy is dialled");
        let off = CapabilityHealth::disabled();
        for _ in 0..10 {
            off.record("x", 0, fail(ErrorClass::Timeout, None));
        }
        assert!(
            !off.is_unreachable("x"),
            "disabled records nothing and never opens the breaker"
        );
        assert_eq!(off.epoch("x"), 0);
        assert_eq!(off.snapshot("x"), None);
    }

    #[test]
    fn a_late_observation_of_a_forgotten_registration_leaves_no_ghost_entry() {
        let h = CapabilityHealth::in_memory(system_clock());
        h.reset("docs");
        let old = h.epoch("docs");
        h.forget("docs");
        h.record("docs", old, Observation::Success); // the in-flight probe reports after the delete
        assert_eq!(h.snapshot("docs"), None, "no entry was re-created");
        assert_eq!(h.writes_started(), 0, "and nothing was written");
        // A never-registered name (epoch 0) still starts an entry: the common path is unchanged.
        h.record("fresh", h.epoch("fresh"), Observation::Success);
        assert_eq!(h.snapshot("fresh").unwrap().status, Status::Healthy);
    }

    #[test]
    fn failures_past_the_third_do_not_write() {
        let m = ManualClock::new();
        let h = CapabilityHealth::in_memory(m.clock());
        let e = h.epoch("x");
        for _ in 0..3 {
            h.record("x", e, fail(ErrorClass::Timeout, None));
        }
        assert_eq!(h.writes_started(), 3, "failures 1, 2, 3 each write");
        for _ in 4..200 {
            h.record("x", e, fail(ErrorClass::Timeout, None));
        }
        assert_eq!(
            h.writes_started(),
            3,
            "failures 4..n inside the window write nothing"
        );
        m.advance(61);
        h.record("x", e, fail(ErrorClass::Timeout, None));
        assert_eq!(
            h.writes_started(),
            4,
            "but the row is still refreshed when stale"
        );
    }

    #[test]
    fn concurrent_observations_write_once_per_change() {
        let h = CapabilityHealth::in_memory(system_clock());
        let e = h.epoch("x");
        std::thread::scope(|s| {
            for _ in 0..16 {
                s.spawn(|| {
                    for _ in 0..50 {
                        h.record("x", e, Observation::Success);
                    }
                });
            }
        });
        assert_eq!(h.writes_started(), 1, "800 racing successes: one write");
        std::thread::scope(|s| {
            for _ in 0..16 {
                s.spawn(|| {
                    for _ in 0..50 {
                        h.record("x", e, fail(ErrorClass::Timeout, None));
                    }
                });
            }
        });
        assert_eq!(
            h.writes_started(),
            1 + 3,
            "800 racing failures: exactly the first three write (1, 2, 3)"
        );
        assert_eq!(h.snapshot("x").unwrap().consecutive_failures, 800);
    }

    #[test]
    fn an_unparsable_persisted_status_restores_as_unknown() {
        let t = Utc::now();
        let row = HealthRow {
            name: "x".into(),
            status: "bogus".into(),
            consecutive_failures: 2,
            last_ok_at: None,
            last_checked_at: None,
            last_error: None,
            seq: 1,
            writer: None,
            updated_at: t,
        };
        let e = Entry::from_row(&row);
        assert_eq!(e.state.status, Status::Unknown);
        assert_eq!(e.state.consecutive_failures, 2);
    }

    #[test]
    fn forget_drops_the_entry() {
        let h = CapabilityHealth::in_memory(system_clock());
        let e = h.epoch("x");
        for _ in 0..3 {
            h.record("x", e, fail(ErrorClass::Timeout, None));
        }
        assert!(h.is_unreachable("x"));
        h.forget("x");
        assert!(!h.is_unreachable("x"));
        assert_eq!(h.snapshot("x"), None);
    }

    #[test]
    fn health_view_unknown_is_the_all_null_object() {
        assert_eq!(
            serde_json::to_value(HealthView::unknown()).unwrap(),
            serde_json::json!({"status": "unknown", "consecutive_failures": 0, "last_ok_at": null, "last_checked_at": null, "last_error": null})
        );
    }

    #[test]
    fn health_view_renders_rfc3339_utc_with_milliseconds_and_keeps_the_code() {
        use chrono::TimeZone;
        let t = Utc.with_ymd_and_hms(2026, 10, 8, 14, 2, 11).unwrap();
        let row = HealthRow {
            name: "docs".into(),
            status: "unreachable".into(),
            consecutive_failures: 7,
            last_ok_at: Some(t),
            last_checked_at: Some(t + chrono::Duration::seconds(28)),
            last_error: Some("connect_refused".into()),
            seq: 1,
            writer: None,
            updated_at: t,
        };
        assert_eq!(
            serde_json::to_value(HealthView::from_row(&row)).unwrap(),
            serde_json::json!({"status": "unreachable", "consecutive_failures": 7, "last_ok_at": "2026-10-08T14:02:11.000Z",
                               "last_checked_at": "2026-10-08T14:02:39.000Z", "last_error": "connect_refused"})
        );
    }

    // `sync_deleted` (HA R5), real Postgres.
    async fn put_cap(pool: &PgPool, name: &str) {
        kubeclaw_store::registry::put_capability(
            pool,
            &kubeclaw_store::registry::CapabilityManifest {
                upstream: None,
                tools: None,
                approval_tools: Vec::new(),
                parallel_tools: Vec::new(),
                name: name.to_string(),
                image: format!("registry.example/{name}@sha256:{}", "0".repeat(64)),
                endpoint: format!("http://{name}.acme.svc.cluster.local:8080/mcp"),
                credentials: vec![],
                user_credentials: Vec::new(),
                hooks: vec![],
                hook_config: Default::default(),
                uses: Default::default(),
                identity_claims: None,
                workload: None,
                tool_timeouts: Default::default(),
            },
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn sync_deleted_resets_an_entry_whose_row_vanished_and_bumps_its_epoch() {
        let (pool, _guard) = kubeclaw_test_support::fresh_db().await;
        put_cap(&pool, "docs").await;
        let h = CapabilityHealth::new(pool.clone());
        let e = h.epoch("docs");
        h.record("docs", e, fail(ErrorClass::ConnectRefused, None));
        h.wait_for_writes().await;
        assert_eq!(h.snapshot("docs").unwrap().status, Status::Degraded);
        // Another replica's PUT with a changed manifest deleted the row.
        store::delete(&pool, "docs").await.unwrap();
        let before = h.epoch("docs");
        h.sync_deleted().await.unwrap();
        assert_eq!(h.snapshot("docs").unwrap().status, Status::Unknown);
        assert!(
            h.epoch("docs") > before,
            "the epoch moves, so an old observation and listing key are dead"
        );
    }

    #[tokio::test]
    async fn sync_deleted_leaves_unknown_entries_and_entries_with_rows_alone() {
        let (pool, _guard) = kubeclaw_test_support::fresh_db().await;
        put_cap(&pool, "kept").await;
        put_cap(&pool, "fresh").await;
        let h = CapabilityHealth::new(pool.clone());
        let e = h.epoch("kept");
        h.record("kept", e, fail(ErrorClass::ConnectRefused, None));
        h.wait_for_writes().await;
        h.reset("fresh");
        let (kept_epoch, fresh_epoch) = (h.epoch("kept"), h.epoch("fresh"));
        h.sync_deleted().await.unwrap();
        assert_eq!(h.epoch("kept"), kept_epoch);
        assert_eq!(h.epoch("fresh"), fresh_epoch);
        assert_eq!(h.snapshot("kept").unwrap().status, Status::Degraded);
        // No pool: a no-op.
        CapabilityHealth::in_memory(system_clock())
            .sync_deleted()
            .await
            .unwrap();
    }
}

#[cfg(test)]
mod all_lists_status {
    use super::*;

    /// Exhaustive on purpose: a new variant stops this compiling until `Status::ALL` (and so the OpenAPI enum) is updated.
    fn index(v: Status) -> usize {
        match v {
            Status::Unknown => 0,
            Status::Healthy => 1,
            Status::Degraded => 2,
            Status::Unreachable => 3,
        }
    }

    #[test]
    fn all_lists_every_variant_once_in_order() {
        let indexes: Vec<usize> = Status::ALL.iter().map(|v| index(*v)).collect();
        assert_eq!(indexes, (0..4).collect::<Vec<_>>());
    }
}
