//! Durable turn records (docs/specs/2026-11-30-v2-durable-turns.md T2-T5, T12; migration `0091_turn.sql`).
//!
//! One `turn` row mirrors a turn from admission to end, so a queued inbound message and a turn cut by a restart are recoverable.
//! The coordinator's `TurnControl` stays the scheduler; rows only mirror it. Ownership follows `agent_run` (migration 0076): a row
//! carries the `owner_instance` of the process that holds it and a `lease_until` that process renews ([`renew_leases`]); another
//! process claims lapsed rows ([`claim_lapsed`]) and a graceful shutdown hands its rows over at once ([`release_leases`]).
//!
//! Transaction ownership. Functions that must be atomic with another write take `&mut PgConnection` and run inside the CALLER's
//! transaction ([`admit_inbound_turn`], [`insert_running`], [`release_inbound_turn`], [`claim_lapsed`]); the caller commits. Single
//! statements take `impl PgExecutor` (a pool or a connection). Functions return the raw `sqlx::Error`; the fenced writes return
//! [`FenceError`](crate::fence::FenceError) (see [`crate::fence`]).

use crate::fence::{guarded, Fence, FenceError};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{postgres::PgRow, PgConnection, PgExecutor, PgPool, Row};
use std::time::Duration;
use uuid::Uuid;

macro_rules! string_enum {
    ($(#[$m:meta])* $name:ident { $($variant:ident => $s:literal),+ $(,)? }) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name { $($variant),+ }
        impl $name {
            /// Every variant, generated from the same list as the enum (it cannot drift).
            pub const ALL: &'static [$name] = &[$($name::$variant),+];
            /// The stored text (the column's CHECK values).
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $s),+ }
            }
            /// The inverse of [`Self::as_str`]; `None` for any other text.
            pub fn parse(s: &str) -> Option<Self> {
                match s { $($s => Some(Self::$variant),)+ _ => None }
            }
        }
    };
}

string_enum! {
    /// Which of the four `run_turn` sources a row belongs to, or `maintenance`: a slot holder with no turn (migration 0114).
    TurnKind { Inbound => "inbound", Scheduled => "scheduled", TaskResult => "task_result", TaskGroupResult => "task_group_result", Maintenance => "maintenance" }
}
string_enum! {
    /// `queued` (admitted, waiting for its slot), `running`, `ended` (always with an [`EndReason`]).
    TurnState { Queued => "queued", Running => "running", Ended => "ended" }
}
string_enum! {
    /// Why a turn ended.
    EndReason {
        Completed => "completed", Failed => "failed", Cancelled => "cancelled",
        Interrupted => "interrupted", Expired => "expired", Released => "released",
    }
}

/// A row to insert. `owner` and `lease` are the admitting process's instance id and lease length.
#[derive(Debug, Clone)]
pub struct NewTurn {
    pub id: Uuid,
    pub kind: TurnKind,
    pub channel_instance_id: String,
    pub conversation_ref: String,
    pub principal_id: Uuid,
    pub conversation_id: Option<Uuid>,
    /// Schedule id, task id or group id (not for inbound).
    pub source_ref: Option<String>,
    /// Inbound data until the user message row exists (T12).
    pub payload: Option<Value>,
    pub owner: Uuid,
    pub lease: Duration,
    /// Written by the insert (docs/specs/2026-12-01-v2-turn-resume.md section 6 item 1: a scheduled fire's `pre_input` record).
    pub resume: Option<ResumeRecord>,
    /// The replica that holds a queued row's waiter (migration 0114); `None` = claimable by any replica.
    pub admitted_by: Option<Uuid>,
    /// The anonymous subject of an inbound row (the payload is nulled once the user message exists).
    pub owner_subject: Option<String>,
}

/// A full `turn` row.
#[derive(Debug, Clone)]
pub struct TurnRow {
    pub id: Uuid,
    pub kind: TurnKind,
    pub channel_instance_id: String,
    pub conversation_ref: String,
    pub principal_id: Uuid,
    pub conversation_id: Option<Uuid>,
    pub source_ref: Option<String>,
    pub payload: Option<Value>,
    pub state: TurnState,
    pub end_reason: Option<EndReason>,
    pub end_routed_at: Option<DateTime<Utc>>,
    pub owner_instance: Uuid,
    pub lease_until: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub ended_at: Option<DateTime<Utc>>,
    /// The raw resume record (`None` until written); [`TurnRow::resume_record`] parses it.
    pub resume: Option<Value>,
    /// Takeovers for resume so far ([`take_over_for_resume`]).
    pub resume_count: i32,
    /// The execution epoch (migration 0098): 0 for the first execution, +1 for every re-execution under this id ([`take_over`],
    /// [`take_over_for_resume`]). A turn-mode delegation token carries it; the gateway refuses a token of an earlier execution.
    pub execution: i32,
    /// When a cancel was requested for this unfinished turn (migration 0113, HA-D10); the first request wins ([`request_cancel`]).
    pub cancel_requested_at: Option<DateTime<Utc>>,
    /// Who requested it (a principal id; no foreign key).
    pub cancel_requested_by: Option<Uuid>,
    /// The only order of queued rows of a key (migration 0114).
    pub queue_seq: i64,
    /// The replica that holds a queued row's waiter; `None` = claimable by any replica.
    pub admitted_by: Option<Uuid>,
    /// The anonymous subject of an inbound row.
    pub owner_subject: Option<String>,
}

const COLUMNS: &str = "id, kind, channel_instance_id, conversation_ref, principal_id, conversation_id, source_ref, payload, state, \
                       end_reason, end_routed_at, owner_instance, lease_until, created_at, started_at, ended_at, resume, resume_count, execution, \
                       cancel_requested_at, cancel_requested_by, queue_seq, admitted_by, owner_subject";

fn decode<T>(col: &str, v: Option<T>) -> Result<T, sqlx::Error> {
    v.ok_or_else(|| sqlx::Error::Decode(format!("turn.{col}: unknown value").into()))
}

impl TurnRow {
    fn from_row(r: &PgRow) -> Result<Self, sqlx::Error> {
        let kind: String = r.try_get("kind")?;
        let state: String = r.try_get("state")?;
        let end_reason: Option<String> = r.try_get("end_reason")?;
        Ok(Self {
            id: r.try_get("id")?,
            kind: decode("kind", TurnKind::parse(&kind))?,
            channel_instance_id: r.try_get("channel_instance_id")?,
            conversation_ref: r.try_get("conversation_ref")?,
            principal_id: r.try_get("principal_id")?,
            conversation_id: r.try_get("conversation_id")?,
            source_ref: r.try_get("source_ref")?,
            payload: r.try_get("payload")?,
            state: decode("state", TurnState::parse(&state))?,
            end_reason: match end_reason {
                Some(s) => Some(decode("end_reason", EndReason::parse(&s))?),
                None => None,
            },
            end_routed_at: r.try_get("end_routed_at")?,
            owner_instance: r.try_get("owner_instance")?,
            lease_until: r.try_get("lease_until")?,
            created_at: r.try_get("created_at")?,
            started_at: r.try_get("started_at")?,
            ended_at: r.try_get("ended_at")?,
            resume: r.try_get("resume")?,
            resume_count: r.try_get("resume_count")?,
            execution: r.try_get("execution")?,
            cancel_requested_at: r.try_get("cancel_requested_at")?,
            cancel_requested_by: r.try_get("cancel_requested_by")?,
            queue_seq: r.try_get("queue_seq")?,
            admitted_by: r.try_get("admitted_by")?,
            owner_subject: r.try_get("owner_subject")?,
        })
    }

    /// The parsed resume record; `None` when absent, unparsable or of an unknown `v` (all "not resumable").
    pub fn resume_record(&self) -> Option<ResumeRecord> {
        self.resume.as_ref().and_then(ResumeRecord::from_value)
    }
}

/// The resume record's current schema version.
pub const RESUME_VERSION: u32 = 1;

pub(crate) fn secs(d: Duration) -> f64 {
    d.as_secs_f64()
}

/// Where a turn's input stood when its process died (docs/specs/2026-12-01-v2-turn-resume.md section 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResumePhase {
    /// Nothing committed yet (a scheduled fire's transaction only).
    PreInput,
    /// The turn's input is committed (`input_last_id` names its last row).
    Input,
}

/// `turn.resume`: ids and origin flags only, never message text or hook output (spec 5). `v` is [`RESUME_VERSION`]; a value that does
/// not parse, or has another `v`, is "not resumable" ([`ResumeRecord::from_value`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeRecord {
    pub v: u32,
    pub phase: ResumePhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub task_ids: Vec<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_last_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_message_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_kind: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_anon_subject: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weak_sender: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_via: Option<String>,
}

/// Removes U+0000 from every string (jsonb cannot hold it), as the inbound payload is scrubbed.
fn strip_nul(v: &mut Value) {
    match v {
        Value::String(s) if s.contains('\0') => *s = s.replace('\0', ""),
        Value::Array(a) => a.iter_mut().for_each(strip_nul),
        Value::Object(o) => o.values_mut().for_each(strip_nul),
        _ => {}
    }
}

impl ResumeRecord {
    /// The `pre_input` record of a scheduled fire (written in the fire transaction).
    pub fn pre_input(schedule_id: Uuid) -> Self {
        Self {
            v: RESUME_VERSION,
            phase: ResumePhase::PreInput,
            schedule_id: Some(schedule_id),
            task_ids: Vec::new(),
            group_id: None,
            input_last_id: None,
            user_message_id: None,
            direct: None,
            conversation_kind: None,
            native_identity: None,
            native_message_id: None,
            owner_anon_subject: None,
            weak_sender: None,
            started_via: None,
        }
    }

    /// The stored JSON (strings NUL-scrubbed).
    pub fn to_value(&self) -> Value {
        // A plain data struct always serializes.
        let mut v = serde_json::to_value(self).unwrap_or(Value::Null);
        strip_nul(&mut v);
        v
    }

    /// Parses a stored value; `None` for a parse failure or a `v` other than [`RESUME_VERSION`].
    pub fn from_value(v: &Value) -> Option<Self> {
        serde_json::from_value::<Self>(v.clone())
            .ok()
            .filter(|r| r.v == RESUME_VERSION)
    }
}

/// A partial update merged (`||`) into `turn.resume` by [`merge_resume`]: only the `Some` fields are written.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ResumePatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<ResumePhase>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_ids: Option<Vec<Uuid>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_last_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_message_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub direct: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation_kind: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_identity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_anon_subject: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weak_sender: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_via: Option<String>,
}

/// The turn whose input a store write commits (the `turn` row to record the resume state on). `kind` selects which fields the write
/// records: origin fields are copied from the row's payload only for [`TurnKind::Inbound`].
#[derive(Debug, Clone)]
pub struct TurnLink {
    pub id: Uuid,
    pub kind: TurnKind,
    /// `TurnContext.started_via`, if the turn has one.
    pub started_via: Option<String>,
    /// The owner and execution the turn runs under: its writes carry them as a [`Fence`].
    pub owner: Uuid,
    pub execution: i32,
}

impl TurnLink {
    /// The fence of this turn's writes.
    pub fn fence(&self) -> Fence {
        Fence {
            turn: self.id,
            owner: self.owner,
            execution: self.execution,
        }
    }
}

/// Merges `patch` into `turn.resume` (`COALESCE(resume, '{}') || patch`) of a `running` row the fence still holds, in the caller's
/// transaction when `exec` is a connection in one. `false` when there is no such running row (a turn id with no row, a queued or ended
/// row): nothing changes. `Err(Fenced)` when another owner or execution holds the row. A merge into a NULL record starts it as
/// `{"v": 1}` (the patch must then carry a `phase`, or the record does not parse).
pub async fn merge_resume(
    exec: impl PgExecutor<'_>,
    f: &Fence,
    patch: &ResumePatch,
) -> Result<bool, FenceError> {
    let mut v = serde_json::to_value(patch).unwrap_or(Value::Null);
    strip_nul(&mut v);
    let version = i32::try_from(RESUME_VERSION).unwrap_or(i32::MAX);
    guarded(
        exec,
        f,
        "UPDATE turn SET resume = COALESCE(resume, jsonb_build_object('v', $5::int)) || $4 \
         WHERE id = $1 AND state = 'running' AND owner_instance = $2 AND execution = $3",
        move |q| q.bind(v).bind(version),
    )
    .await
}

/// The start of a [`AdmitOutcome::KeyOnly`] message when the row insert hit the slot index (a `running` row of the key that a
/// not-yet-recovered dead owner left): the in-memory slot is already granted, so the turn runs without a durable record.
pub const SLOT_CONFLICT: &str = "conversation slot conflict";

/// What [`admit_inbound_turn`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmitOutcome {
    /// The key was newly recorded (or there was no key) and the row was inserted.
    Recorded,
    /// The key was newly recorded (or there was no key) but the row insert failed (the message is the database error): the insert was
    /// rolled back alone, so the key write stands and the caller may run the turn without a durable record.
    KeyOnly(String),
    /// The key was already recorded: nothing was written.
    Duplicate,
}

/// Inserts one row in `state` and returns its `queue_seq`.
pub(crate) async fn insert_row(
    conn: &mut PgConnection,
    row: &NewTurn,
    state: TurnState,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO turn (id, kind, channel_instance_id, conversation_ref, principal_id, conversation_id, source_ref, payload, \
                           state, owner_instance, lease_until, started_at, resume, admitted_by, owner_subject) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, now() + make_interval(secs => $11), \
                 CASE WHEN $9 = 'running' THEN now() END, $12, $13, $14) RETURNING queue_seq",
    )
    .bind(row.id)
    .bind(row.kind.as_str())
    .bind(&row.channel_instance_id)
    .bind(&row.conversation_ref)
    .bind(row.principal_id)
    .bind(row.conversation_id)
    .bind(&row.source_ref)
    .bind(&row.payload)
    .bind(state.as_str())
    .bind(row.owner)
    .bind(secs(row.lease))
    .bind(row.resume.as_ref().map(ResumeRecord::to_value))
    .bind(row.admitted_by)
    .bind(&row.owner_subject)
    .fetch_one(conn)
    .await
}

/// T3: records the inbound dedupe key and inserts the turn row, as one unit inside the CALLER's transaction (`conn` must be in one,
/// or the two writes are not atomic). With `dedupe_key` the key is recorded by the statement `mark_inbound_seen` runs
/// (`INSERT INTO inbound_seen .. ON CONFLICT DO NOTHING`) and the row is inserted ONLY if the key was newly recorded (a failing insert is [`AdmitOutcome::KeyOnly`], not an error); without a key
/// the row is inserted unconditionally. `state` of the new row is `queued` unless `running` is true (the immediate path: slot granted,
/// `started_at = now()`).
pub async fn admit_inbound_turn(
    conn: &mut PgConnection,
    instance_id: &str,
    dedupe_key: Option<&str>,
    row: &NewTurn,
    running: bool,
) -> Result<AdmitOutcome, sqlx::Error> {
    if let Some(key) = dedupe_key {
        if !crate::inbound::try_mark_inbound_seen(&mut *conn, instance_id, key).await? {
            return Ok(AdmitOutcome::Duplicate);
        }
    }
    // The insert runs in a savepoint: a failure of it alone must not abort the caller's transaction and lose the recorded key.
    let mut sp = sqlx::Connection::begin(&mut *conn).await?;
    let state = if running {
        TurnState::Running
    } else {
        TurnState::Queued
    };
    match insert_row(&mut sp, row, state).await {
        Ok(_) => {
            sp.commit().await?;
            Ok(AdmitOutcome::Recorded)
        }
        Err(e) => {
            sp.rollback().await?;
            Ok(AdmitOutcome::KeyOnly(if is_slot_violation(&e) {
                format!("{SLOT_CONFLICT}: {e}")
            } else {
                e.to_string()
            }))
        }
    }
}

/// True when a `running` row of any kind and any owner exists for the conversation: the cross-replica half of the one-turn-per-conversation
/// rule that the in-memory slot enforces within a process (HA-D7).
pub async fn running_in_conversation(
    exec: impl PgExecutor<'_>,
    channel_instance: &str,
    conversation_ref: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM turn WHERE channel_instance_id = $1 AND conversation_ref = $2 AND state = 'running')",
    )
    .bind(channel_instance)
    .bind(conversation_ref)
    .fetch_one(exec)
    .await
}

/// What [`insert_running`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InsertRunning {
    Inserted,
    /// Another `running` row holds the conversation key (the unique index `turn_one_running_per_conversation_idx`); nothing was
    /// written and the caller's transaction is still usable.
    SlotBusy,
}

/// The unique index that holds one `running` row per conversation key (migration 0114).
pub(crate) const SLOT_INDEX: &str = "turn_one_running_per_conversation_idx";

/// True when `e` is a unique violation of [`SLOT_INDEX`].
pub fn is_slot_violation(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .is_some_and(|d| d.code().as_deref() == Some("23505") && d.constraint() == Some(SLOT_INDEX))
}

/// Inserts a row already `running` (`started_at = now()`): scheduled and follow-up turns, which hold their slot before they start
/// (T10, T11). Runs in the caller's transaction when `conn` is in one (T10 merges it with the schedule advance). The insert runs in a
/// savepoint: a unique violation of the slot index is [`InsertRunning::SlotBusy`] and leaves the caller's transaction usable; any other
/// error is an `Err`.
pub async fn insert_running(
    conn: &mut PgConnection,
    row: &NewTurn,
) -> Result<InsertRunning, sqlx::Error> {
    let mut sp = sqlx::Connection::begin(&mut *conn).await?;
    match insert_row(&mut sp, row, TurnState::Running).await {
        Ok(_) => {
            sp.commit().await?;
            Ok(InsertRunning::Inserted)
        }
        Err(e) if is_slot_violation(&e) => {
            sp.rollback().await?;
            Ok(InsertRunning::SlotBusy)
        }
        Err(e) => Err(e),
    }
}

/// `queued -> running`: the slot was granted. Sets `started_at` and a fresh lease. `false` when the row is not `queued` (already
/// running, ended or absent). The fence's owner and execution are a predicate (the row names its owner already, from admission or a
/// takeover): a stale owner finds the row taken and gets `Err(Fenced)`.
pub async fn mark_running(
    exec: impl PgExecutor<'_>,
    f: &Fence,
    lease: Duration,
) -> Result<bool, FenceError> {
    let lease = secs(lease);
    guarded(
        exec,
        f,
        "UPDATE turn SET state = 'running', started_at = now(), lease_until = now() + make_interval(secs => $4) \
         WHERE id = $1 AND state = 'queued' AND owner_instance = $2 AND execution = $3",
        move |q| q.bind(lease),
    )
    .await
}

/// Ends an unfinished row the fence holds with `reason` (and nulls its payload: T12). `false` when the row was already ended (by this
/// owner and execution) or is absent, so the first end wins and a repeat is a no-op. `Err(Fenced)` when another owner or execution
/// holds the row: a stale turn must not settle a row recovery took over.
pub async fn end(
    exec: impl PgExecutor<'_>,
    f: &Fence,
    reason: EndReason,
) -> Result<bool, FenceError> {
    let reason = reason.as_str();
    guarded(
        exec,
        f,
        "UPDATE turn SET state = 'ended', end_reason = $4, ended_at = now(), payload = NULL \
         WHERE id = $1 AND state <> 'ended' AND owner_instance = $2 AND execution = $3",
        move |q| q.bind(reason),
    )
    .await
}

/// [`end`] for a row after its turn left the live set, where the execution is no longer known: an owner-only predicate. `false` when
/// the row is ended or absent; `Err(Fenced)` when another owner holds it. Two executions of one id cannot coexist in one process, so
/// the owner alone protects a peer's row.
pub async fn end_if_owned(
    exec: impl PgExecutor<'_>,
    id: Uuid,
    owner: Uuid,
    reason: EndReason,
) -> Result<bool, FenceError> {
    let reason = reason.as_str();
    let row = sqlx::query(
        "WITH cur AS (SELECT owner_instance FROM turn WHERE id = $1 FOR NO KEY UPDATE), \
         upd AS (UPDATE turn SET state = 'ended', end_reason = $3, ended_at = now(), payload = NULL \
                 WHERE id = $1 AND state <> 'ended' AND owner_instance = $2 RETURNING 1) \
         SELECT (SELECT count(*) FROM upd) AS n, (SELECT owner_instance FROM cur) AS o",
    )
    .bind(id)
    .bind(owner)
    .bind(reason)
    .fetch_one(exec)
    .await?;
    if row.try_get::<i64, _>("n")? == 1 {
        return Ok(true);
    }
    match row.try_get::<Option<Uuid>, _>("o")? {
        Some(holder) if holder != owner => Err(FenceError::Fenced),
        _ => Ok(false),
    }
}

/// [`end`] with `released`: for a row whose key is not (or no longer) recorded.
pub async fn release(exec: impl PgExecutor<'_>, f: &Fence) -> Result<bool, FenceError> {
    end(exec, f, EndReason::Released).await
}

/// T3: ends the row `released` AND deletes its inbound dedupe key (`release_inbound_seen`'s statement), so a released key can never be
/// recovered and run twice. Both in the caller's transaction. The row is ended FIRST: [`end`] takes the row lock `FOR NO KEY UPDATE`
/// and is `Err(Fenced)` (releasing nothing) when another owner or execution holds the row, including one that ended it; a row this
/// fence's own owner and execution already ended is not fenced, and its key is released as before. There is deliberately no
/// `FOR SHARE` [`fence`](crate::fence::fence) before it: two concurrent releases of one row would each hold SHARE and then wait to
/// upgrade, a 40P01 deadlock (no such path exists today; keep it that way if a fence is ever added here).
/// The key is released even when the row is already ended or absent (a row from before the table existed); the return value is whether
/// this call ended the row.
pub async fn release_inbound_turn(
    conn: &mut PgConnection,
    instance_id: &str,
    dedupe_key: &str,
    f: &Fence,
) -> Result<bool, FenceError> {
    let ended = end(&mut *conn, f, EndReason::Released).await?;
    crate::inbound::try_release_inbound_seen(&mut *conn, instance_id, dedupe_key).await?;
    Ok(ended)
}

/// T12: clears the payload of an unfinished row the fence holds (called with the user `message` insert). Idempotent; `false` when
/// nothing changed.
pub async fn null_payload(exec: impl PgExecutor<'_>, f: &Fence) -> Result<bool, FenceError> {
    guarded(
        exec,
        f,
        "UPDATE turn SET payload = NULL WHERE id = $1 AND payload IS NOT NULL AND owner_instance = $2 AND execution = $3",
        |q| q,
    )
    .await
}

/// T5: extends the lease of this owner's unfinished rows. Returns the `(id, execution)` of every renewed row, so the caller can tell
/// which of its live turns the table still holds for it (a taken-over row is not renewed and not returned).
pub async fn renew_leases(
    exec: impl PgExecutor<'_>,
    owner: Uuid,
    lease: Duration,
) -> Result<Vec<(Uuid, i32)>, sqlx::Error> {
    sqlx::query_as(
        "UPDATE turn SET lease_until = now() + make_interval(secs => $2) WHERE owner_instance = $1 AND state <> 'ended' RETURNING id, execution",
    )
    .bind(owner)
    .bind(secs(lease))
    .fetch_all(exec)
    .await
}

/// T9: graceful shutdown hands the owner's unfinished rows over at once (`lease_until = now()`), so the next process's recovery claims
/// them without waiting a lease. Returns how many rows were released.
pub async fn release_leases(exec: impl PgExecutor<'_>, owner: Uuid) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE turn SET lease_until = now() WHERE owner_instance = $1 AND state <> 'ended'",
    )
    .bind(owner)
    .execute(exec)
    .await?
    .rows_affected())
}

/// T5: selects up to `limit` unfinished rows whose lease lapsed and whose owner is NOT `self_owner` (a live process never reclaims its
/// own rows), oldest `created_at` first, `FOR UPDATE SKIP LOCKED`: concurrent claimers get disjoint rows. Returns the full rows,
/// payload included. The row locks last until the CALLER's transaction ends, and the rows still belong to their old owner: the caller
/// does its work and then calls [`take_over`] (to run the row) or [`end`] (to finish it) in the same transaction. Claiming is a
/// separate step from taking over so a caller that decides to leave a row (a gate, a cap) changes nothing.
pub async fn claim_lapsed(
    conn: &mut PgConnection,
    self_owner: Uuid,
    limit: i64,
) -> Result<Vec<TurnRow>, sqlx::Error> {
    claim_lapsed_excluding(conn, self_owner, limit, &[]).await
}

/// [`claim_lapsed`] that leaves out the rows in `exclude` (a batching caller's rows that failed in an earlier batch and must not be
/// returned again within the same pass). A thin wrapper of [`claim_recoverable_excluding`] with no dead owners and no version hold.
pub async fn claim_lapsed_excluding(
    conn: &mut PgConnection,
    self_owner: Uuid,
    limit: i64,
    exclude: &[Uuid],
) -> Result<Vec<TurnRow>, sqlx::Error> {
    let scope = ClaimScope {
        me: self_owner,
        dead_owners: &[],
        hold_resumable: false,
        claimable_queued: None,
    };
    claim_recoverable_excluding(conn, &scope, limit, exclude).await
}

/// How long a `running` row's lease must have been lapsed before a version-held replica claims it anyway (HA-D6 escape).
pub const HOLD_ESCAPE_LAPSED: Duration = Duration::from_secs(60);

/// One unfinished-row owner other than the caller, with whether its `coordinator_instance` row passes the liveness predicate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignOwner {
    pub owner: Uuid,
    pub row_alive: bool,
    /// The row exists, is not stopped, and its heartbeat is older than the alive window (a frozen or stalled process, or one that died
    /// less than the window ago): the caller may probe its lock to tell which.
    pub heartbeat_aged: bool,
}

/// The distinct owners of unfinished turn rows and of `pending` or `running` agent runs, other than `me`, each with its instance-row
/// liveness (no row counts as not alive; the caller decides whether a lock probe says otherwise). Agent-run owners are listed so a dead
/// owner's agent-run approvals are cancelled even when it owns no turn row.
pub async fn foreign_owners(
    exec: impl PgExecutor<'_>,
    me: Uuid,
) -> Result<Vec<ForeignOwner>, sqlx::Error> {
    let rows: Vec<(Uuid, bool, bool)> = sqlx::query_as(&format!(
        "SELECT o.owner, EXISTS(SELECT 1 FROM coordinator_instance c WHERE c.id = o.owner AND {0}), \
                EXISTS(SELECT 1 FROM coordinator_instance c WHERE c.id = o.owner AND c.stopped_at IS NULL AND NOT ({0})) FROM ( \
           SELECT owner_instance AS owner FROM turn WHERE state <> 'ended' AND owner_instance <> $1 \
           UNION \
           SELECT owner_instance FROM agent_run WHERE status IN ('pending', 'running') AND owner_instance <> $1 \
         ) o ORDER BY 1",
        crate::coordinator_instance::ALIVE_SQL
    ))
    .bind(me)
    .fetch_all(exec)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(owner, row_alive, heartbeat_aged)| ForeignOwner {
            owner,
            row_alive,
            heartbeat_aged,
        })
        .collect())
}

/// What [`claim_recoverable_excluding`] may take: rows of `dead_owners` whatever their lease, and lapsed rows whatever their owner
/// (`NIL_OWNER` rows are lapsed by construction). With `hold_resumable`, a `running` row is left unless its lease lapsed more than
/// [`HOLD_ESCAPE_LAPSED`] ago; queued rows are never held.
#[derive(Debug, Clone, Copy)]
pub struct ClaimScope<'a> {
    pub me: Uuid,
    pub dead_owners: &'a [Uuid],
    pub hold_resumable: bool,
    /// Also take `queued` rows of live replicas that are claimable: `admitted_by IS NULL`, or the head of its key when the slot has
    /// been free for [`STALE_HEAD`] without a promotion and nobody has claimed the row yet (`execution = 0`; never own rows).
    /// `Some(max_age)` also takes such rows, but only those created within `max_age` (the recovery age bound: an older queued row is
    /// never run, so claiming it would only end it expired; a zero `max_age` claims none).
    pub claimable_queued: Option<Duration>,
}

/// How long a queued head may wait for its promotion after the slot became free before another replica may claim it.
pub const STALE_HEAD: Duration = Duration::from_secs(5);

/// The extra predicate of a claim with `claimable_queued` (a queued row of a live owner): nobody holds its waiter, or it is the head
/// of its key, no row of the key runs and no row of the key ended within [`STALE_HEAD`] ($8 seconds; read through the
/// `turn_ended_retention` index, whose leading column is `ended_at`). The stale-head branch also needs `execution = 0`: every claim
/// bumps `execution` (and records the claimant as owner and admitter), so a row a replica has just claimed is not claimable again by
/// a third one while its claimant's waiter is still starting (`FOR UPDATE SKIP LOCKED` follows the update chain, so without it the
/// claimants would take the row from each other every pass). A claimant that dies or freezes is covered by the dead-owner and lapsed
/// lease branches of the claim.
const CLAIMABLE_QUEUED: &str = "admitted_by IS NULL OR ( execution = 0 AND \
    queue_seq = (SELECT min(q.queue_seq) FROM turn q WHERE q.channel_instance_id = turn.channel_instance_id \
                 AND q.conversation_ref = turn.conversation_ref AND q.state = 'queued') \
    AND NOT EXISTS (SELECT 1 FROM turn r WHERE r.channel_instance_id = turn.channel_instance_id \
                    AND r.conversation_ref = turn.conversation_ref AND r.state = 'running') \
    AND NOT EXISTS (SELECT 1 FROM turn e WHERE e.state = 'ended' AND e.ended_at > now() - make_interval(secs => $8) \
                    AND e.channel_instance_id = turn.channel_instance_id AND e.conversation_ref = turn.conversation_ref))";

/// Selects up to `limit` unfinished rows not owned by `scope.me` that are recoverable under `scope`, oldest `created_at` first,
/// `FOR UPDATE SKIP LOCKED`, leaving out `exclude`. Same locking and caller contract as [`claim_lapsed`].
pub async fn claim_recoverable_excluding(
    conn: &mut PgConnection,
    scope: &ClaimScope<'_>,
    limit: i64,
    exclude: &[Uuid],
) -> Result<Vec<TurnRow>, sqlx::Error> {
    let rows = sqlx::query(&format!(
        "SELECT {COLUMNS} FROM turn WHERE state <> 'ended' AND owner_instance <> $1 AND id <> ALL($3) \
         AND (lease_until < now() OR owner_instance = ANY($4) OR ($7 AND state = 'queued' AND created_at > now() - make_interval(secs => $9) AND ({CLAIMABLE_QUEUED}))) \
         AND NOT ($5 AND state = 'running' AND lease_until >= now() - make_interval(secs => $6)) \
         ORDER BY created_at, id LIMIT $2 FOR UPDATE SKIP LOCKED"
    ))
    .bind(scope.me)
    .bind(limit)
    .bind(exclude)
    .bind(scope.dead_owners)
    .bind(scope.hold_resumable)
    .bind(secs(HOLD_ESCAPE_LAPSED))
    .bind(scope.claimable_queued.is_some())
    .bind(secs(STALE_HEAD))
    .bind(secs(scope.claimable_queued.unwrap_or_default()))
    .fetch_all(conn)
    .await?;
    rows.iter().map(TurnRow::from_row).collect()
}

/// Makes `self_owner` the owner of an unfinished row with a fresh lease (the former owner's renewals then touch nothing) and bumps its
/// execution epoch (every caller re-runs the row). `false` when the row is ended or absent.
pub async fn take_over(
    exec: impl PgExecutor<'_>,
    id: Uuid,
    self_owner: Uuid,
    lease: Duration,
) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE turn SET owner_instance = $2, lease_until = now() + make_interval(secs => $3), execution = execution + 1 \
         WHERE id = $1 AND state <> 'ended'",
    )
    .bind(id)
    .bind(self_owner)
    .bind(secs(lease))
    .execute(exec)
    .await?
    .rows_affected()
        == 1)
}

/// [`take_over`] for a `running` row that will be resumed: also increments `resume_count`, only while it is below `max_resumes`.
/// `false` when the row is not `running`, is absent, or has no resume left.
pub async fn take_over_for_resume(
    exec: impl PgExecutor<'_>,
    id: Uuid,
    self_owner: Uuid,
    lease: Duration,
    max_resumes: i32,
) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE turn SET owner_instance = $2, lease_until = now() + make_interval(secs => $3), resume_count = resume_count + 1, \
         execution = execution + 1 WHERE id = $1 AND state = 'running' AND resume_count < $4",
    )
    .bind(id)
    .bind(self_owner)
    .bind(secs(lease))
    .bind(max_resumes)
    .execute(exec)
    .await?
    .rows_affected()
        == 1)
}

/// The longest a takeover waits for a row lock inside a recovery transaction (HA-D2: a frozen writer may hold `FOR SHARE` from
/// [`crate::fence::fence`] for as long as it is frozen).
pub const TAKE_OVER_LOCK_TIMEOUT: Duration = Duration::from_secs(2);

/// First statement of a recovery transaction that calls [`take_over`] or [`take_over_for_resume`]: `SET LOCAL lock_timeout` to
/// [`TAKE_OVER_LOCK_TIMEOUT`], so a takeover behind a writer's open row lock fails (SQLSTATE `55P03`) instead of waiting for it. It
/// lasts to the end of the transaction; the per-row savepoint rollback leaves the row for the next pass.
pub async fn set_take_over_lock_timeout(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    sqlx::query(&format!(
        "SET LOCAL lock_timeout = '{}ms'",
        TAKE_OVER_LOCK_TIMEOUT.as_millis()
    ))
    .execute(conn)
    .await?;
    Ok(())
}

/// The owner a row is parked under by [`release_for_reclaim`]: no process has the nil instance id, so only a claimer takes the row.
pub const NIL_OWNER: Uuid = Uuid::nil();

/// Best-effort repair for a row this process took over but could not settle or start: gives it to [`NIL_OWNER`] with a lapsed lease, so the
/// periodic pass's `claim_lapsed` finds it (renewals of `owner` no longer touch it) and settles it. Only a row `owner` still holds
/// and that is unfinished; `false` otherwise.
pub async fn release_for_reclaim(
    exec: impl PgExecutor<'_>,
    id: Uuid,
    owner: Uuid,
) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE turn SET owner_instance = $3, lease_until = now() WHERE id = $1 AND owner_instance = $2 AND state <> 'ended'",
    )
    .bind(id)
    .bind(owner)
    .bind(NIL_OWNER)
    .execute(exec)
    .await?
    .rows_affected()
        == 1)
}

/// The `running` rows `owner` holds that started more than `older_than` ago, oldest first (the orphan sweep's candidates: the caller
/// drops the ones a live turn still holds). `exclude` (the live turns' ids) is filtered in SQL, before the `limit`, so a crowd of live
/// old rows cannot hide an orphan behind it.
pub async fn list_running_owned_older_than(
    exec: impl PgExecutor<'_>,
    owner: Uuid,
    older_than: Duration,
    exclude: &[Uuid],
    limit: i64,
) -> Result<Vec<TurnRow>, sqlx::Error> {
    let rows = sqlx::query(&format!(
        "SELECT {COLUMNS} FROM turn WHERE state = 'running' AND owner_instance = $1 \
         AND started_at < now() - make_interval(secs => $2) AND id <> ALL($3) \
         ORDER BY created_at, id LIMIT $4"
    ))
    .bind(owner)
    .bind(secs(older_than))
    .bind(exclude)
    .bind(limit)
    .fetch_all(exec)
    .await?;
    rows.iter().map(TurnRow::from_row).collect()
}

/// The `queued` rows `owner` holds that were created more than `older_than` ago, oldest first (the orphan sweep's candidates for rows
/// whose waiter is gone: the caller drops the ones a live waiter still holds). `exclude` is filtered in SQL, before the `limit`.
pub async fn list_queued_owned_older_than(
    exec: impl PgExecutor<'_>,
    owner: Uuid,
    older_than: Duration,
    exclude: &[Uuid],
    limit: i64,
) -> Result<Vec<TurnRow>, sqlx::Error> {
    let rows = sqlx::query(&format!(
        "SELECT {COLUMNS} FROM turn WHERE state = 'queued' AND owner_instance = $1 \
         AND created_at < now() - make_interval(secs => $2) AND id <> ALL($3) \
         ORDER BY created_at, id LIMIT $4"
    ))
    .bind(owner)
    .bind(secs(older_than))
    .bind(exclude)
    .bind(limit)
    .fetch_all(exec)
    .await?;
    rows.iter().map(TurnRow::from_row).collect()
}

/// Marks the End of a recovered or drained row as handed to the End path. `false` when already marked or absent; `Err(Fenced)` when
/// another owner or execution holds the row.
pub async fn set_end_routed(exec: impl PgExecutor<'_>, f: &Fence) -> Result<bool, FenceError> {
    guarded(
        exec,
        f,
        "UPDATE turn SET end_routed_at = now() WHERE id = $1 AND end_routed_at IS NULL AND owner_instance = $2 AND execution = $3",
        |q| q,
    )
    .await
}

/// Sets the conversation once known. `false` when the row is absent; `Err(Fenced)` when another owner or execution holds it.
pub async fn set_conversation_id(
    exec: impl PgExecutor<'_>,
    f: &Fence,
    conversation_id: Uuid,
) -> Result<bool, FenceError> {
    guarded(
        exec,
        f,
        "UPDATE turn SET conversation_id = $4 WHERE id = $1 AND owner_instance = $2 AND execution = $3",
        move |q| q.bind(conversation_id),
    )
    .await
}

/// One row by id (recovery and tests).
pub async fn get(exec: impl PgExecutor<'_>, id: Uuid) -> Result<Option<TurnRow>, sqlx::Error> {
    sqlx::query(&format!("SELECT {COLUMNS} FROM turn WHERE id = $1"))
        .bind(id)
        .fetch_optional(exec)
        .await?
        .as_ref()
        .map(TurnRow::from_row)
        .transpose()
}

/// The most rows [`live_rows`] returns whatever `limit` is asked for.
pub const LIVE_ROWS_MAX: i64 = 10_000;

/// The unfinished rows (`running` and `queued`, every kind and owner) in `queue_seq` order (admission order, and within a conversation
/// the queue order), optionally of one principal: the cluster-wide live-turn list of active mode (`GET /admin/turns`, HA R11). `limit`
/// is capped at [`LIVE_ROWS_MAX`]. Served by the partial index `turn_unfinished_lease`, so it never reads the retained ended rows.
pub async fn live_rows(
    exec: impl PgExecutor<'_>,
    principal: Option<Uuid>,
    limit: i64,
) -> Result<Vec<TurnRow>, sqlx::Error> {
    sqlx::query(&format!(
        "SELECT {COLUMNS} FROM turn WHERE state <> 'ended' AND ($1::uuid IS NULL OR principal_id = $1) \
         ORDER BY queue_seq LIMIT $2"
    ))
    .bind(principal)
    .bind(limit.clamp(0, LIVE_ROWS_MAX))
    .fetch_all(exec)
    .await?
    .iter()
    .map(TurnRow::from_row)
    .collect()
}

/// T13: the number of unfinished rows, for the gauge. Served by the partial index `turn_unfinished_lease`, so it never counts the
/// retained ended rows.
pub async fn count_unfinished(exec: impl PgExecutor<'_>) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT count(*) FROM turn WHERE state <> 'ended'")
        .fetch_one(exec)
        .await
}

/// The statement of [`delete_for_conversation`] (public so the plan test can EXPLAIN it).
#[doc(hidden)]
pub const DELETE_FOR_CONVERSATION_SQL: &str = "DELETE FROM turn WHERE (conversation_id = $3 OR (channel_instance_id = $1 AND conversation_ref = $2)) \
           AND NOT (state = 'queued' AND EXISTS (SELECT 1 FROM turn m WHERE m.channel_instance_id = $1 AND m.conversation_ref = $2 \
                                                 AND m.kind = 'maintenance' AND m.state = 'running'))";

/// T12: deletes every turn row of a conversation, inside the conversation erase's transaction. Matches by id and by
/// `(instance, ref)` (a row whose `conversation_id` was never set). Returns the number deleted.
///
/// Active mode (HA R7): the erase runs under the holder's `maintenance` `running` row of the key, and every `queued` row of the key was
/// admitted AFTER it (the holder's slot needs the key empty, so earlier ones were flagged and ended first). Those are messages for the
/// fresh conversation: they are kept and run once the maintenance row is gone. Without a maintenance row (single mode, or an erase
/// that holds no slot) every row goes, as before.
pub async fn delete_for_conversation(
    conn: &mut PgConnection,
    channel_instance_id: &str,
    conversation_ref: &str,
    conversation_id: Uuid,
) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(DELETE_FOR_CONVERSATION_SQL)
        .bind(channel_instance_id)
        .bind(conversation_ref)
        .bind(conversation_id)
        .execute(conn)
        .await?
        .rows_affected())
}

/// The outcome of [`request_cancel`].
#[derive(Debug, Clone)]
pub enum CancelRequest {
    /// This call set the flag (and sent `NOTIFY kc_cancel`).
    Requested(TurnRow),
    /// An earlier request already set it; the first requester stays and nothing was sent.
    AlreadyRequested(TurnRow),
    /// No such turn, or it has ended.
    NotLive,
}

/// [`request_cancel_on`] in its own transaction, for a requester that is a principal.
pub async fn request_cancel(
    pool: &PgPool,
    id: Uuid,
    by: Uuid,
) -> Result<CancelRequest, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let out = request_cancel_on(&mut tx, id, Some(by)).await?;
    tx.commit().await?;
    Ok(out)
}

/// Flags an unfinished turn as cancel-requested by `by` (HA-D10; `None` = no requester, a system cancel) and notifies `kc_cancel`
/// with the turn id, on the caller's connection: inside the caller's transaction the notify is delivered on its commit. Not fenced: any
/// replica writes it to a row it does not own, so it carries only `state <> 'ended'`. The first writer wins.
pub async fn request_cancel_on(
    conn: &mut PgConnection,
    id: Uuid,
    by: Option<Uuid>,
) -> Result<CancelRequest, sqlx::Error> {
    // The row lock serialises concurrent requesters: exactly one sees the flag unset and notifies.
    let found = sqlx::query(&format!(
        "SELECT {COLUMNS} FROM turn WHERE id = $1 AND state <> 'ended' FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(found) = found else {
        return Ok(CancelRequest::NotLive);
    };
    let row = TurnRow::from_row(&found)?;
    if row.cancel_requested_at.is_some() {
        return Ok(CancelRequest::AlreadyRequested(row));
    }
    let row = sqlx::query(&format!(
        "UPDATE turn SET cancel_requested_at = now(), cancel_requested_by = $2 WHERE id = $1 RETURNING {COLUMNS}"
    ))
    .bind(id)
    .bind(by)
    .fetch_one(&mut *conn)
    .await?;
    let row = TurnRow::from_row(&row)?;
    crate::signal::notify(conn, crate::signal::Channel::Cancel, &id.to_string()).await?;
    Ok(CancelRequest::Requested(row))
}

/// What the owner's cancel poll needs of a flagged turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelFlag {
    pub id: Uuid,
    pub state: TurnState,
    pub principal_id: Uuid,
    pub channel_instance_id: String,
    pub cancel_requested_by: Option<Uuid>,
    pub cancel_requested_at: DateTime<Utc>,
}

/// A page of the unfinished turns owned by `owner` that carry a cancel request, oldest request first, strictly after `after`
/// (the `(cancel_requested_at, id)` of the last row of the previous page; `None` for the first page).
pub async fn list_cancel_requested(
    pool: &PgPool,
    owner: Uuid,
    after: Option<(DateTime<Utc>, Uuid)>,
    limit: i64,
) -> Result<Vec<CancelFlag>, sqlx::Error> {
    let (after_at, after_id) = after.unzip();
    let rows = sqlx::query(
        "SELECT id, state, principal_id, channel_instance_id, cancel_requested_by, cancel_requested_at FROM turn \
         WHERE owner_instance = $1 AND cancel_requested_at IS NOT NULL AND state <> 'ended' \
           AND ($2::timestamptz IS NULL OR (cancel_requested_at, id) > ($2, $3)) \
         ORDER BY cancel_requested_at, id LIMIT $4",
    )
    .bind(owner)
    .bind(after_at)
    .bind(after_id)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(|r| {
            let state: String = r.try_get("state")?;
            Ok(CancelFlag {
                id: r.try_get("id")?,
                state: decode("state", TurnState::parse(&state))?,
                principal_id: r.try_get("principal_id")?,
                channel_instance_id: r.try_get("channel_instance_id")?,
                cancel_requested_by: r.try_get("cancel_requested_by")?,
                cancel_requested_at: r.try_get("cancel_requested_at")?,
            })
        })
        .collect()
}

/// The most rows [`activity_rows`] returns whatever `limit` is asked for.
pub const ACTIVITY_ROWS_MAX: i64 = 512;

/// One turn as the activity list shows it when no replica's hub holds it (HA R10 decision 11).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ActivityRow {
    pub turn_id: Uuid,
    pub kind: String,
    pub principal_id: Uuid,
    pub owner_name: Option<String>,
    pub owner_integration: bool,
    pub conversation_id: Uuid,
    pub channel_instance: String,
    pub conversation_ref: String,
    pub conversation_kind: Option<i16>,
    pub state: String,
    pub end_reason: Option<String>,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    /// The channel instance's stored output settings (`channel_instance.output`).
    pub output: Option<Value>,
}

/// Which rows an activity read may see.
#[derive(Debug, Clone, Copy)]
pub enum ActivityFilter<'a> {
    /// Every principal's rows.
    Operator,
    /// `principal`'s own turns, plus turns of a conversation in `members` (roster membership) on a channel instance whose stored output has
    /// `activity_members` true (default false: without it the members branch matches nothing).
    Reader {
        principal: Uuid,
        members: &'a [Uuid],
    },
    /// Only turns of these principals (a delegate's visible owners).
    Delegate { owners: &'a [Uuid] },
}

/// The position of the last row of a page: the next page starts after it in the list order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityKey {
    /// `state = 'ended'` of that row.
    pub ended: bool,
    /// `COALESCE(ended_at, started_at, created_at)` of that row.
    pub at: DateTime<Utc>,
    /// The turn id (canonical uuid text).
    pub id: String,
}

/// Unfinished turns plus ended ones with `ended_at >= since`, never `maintenance`, one statement, ordered unfinished first, then newest
/// first (`(state = 'ended'), COALESCE(ended_at, started_at, created_at) DESC, id DESC`). `conversation` limits the rows to one
/// conversation, `exclude` leaves out turn ids (a caller's hub already holds them), `filter` limits what the reader may see, `after` is the
/// keyset position of the last row of the previous page (rows strictly after it), and `limit` is capped at [`ACTIVITY_ROWS_MAX`]. A row
/// without a conversation id is not listed (it has no activity key: the hub opens an entry only once the turn's conversation is known).
///
/// The limit is applied after the filter and the ordering, so neither other principals' rows nor a burst of recently ended turns push an
/// unfinished turn out of the page.
pub async fn activity_rows(
    pool: &PgPool,
    since: DateTime<Utc>,
    conversation: Option<Uuid>,
    exclude: &[String],
    filter: ActivityFilter<'_>,
    after: Option<&ActivityKey>,
    limit: i64,
) -> Result<Vec<ActivityRow>, sqlx::Error> {
    let (mode, principal, members, owners): (&str, Option<Uuid>, &[Uuid], &[Uuid]) = match filter {
        ActivityFilter::Operator => ("operator", None, &[], &[]),
        ActivityFilter::Reader { principal, members } => ("reader", Some(principal), members, &[]),
        ActivityFilter::Delegate { owners } => ("delegate", None, &[], owners),
    };
    sqlx::query_as(
        r#"SELECT t.id AS turn_id, t.kind, t.principal_id, u.username AS owner_name, COALESCE(u.integration, false) AS owner_integration,
                  t.conversation_id, t.channel_instance_id AS channel_instance, t.conversation_ref, c.kind AS conversation_kind,
                  t.state, t.end_reason, COALESCE(t.started_at, t.created_at) AS started_at, t.ended_at, ci.output
           FROM turn t
           JOIN conversation c ON c.id = t.conversation_id
           LEFT JOIN "user" u ON u.id = t.principal_id
           LEFT JOIN channel_instance ci ON ci.id = t.channel_instance_id
           WHERE t.kind <> 'maintenance'
             AND (t.state <> 'ended' OR t.ended_at >= $1)
             AND ($2::uuid IS NULL OR t.conversation_id = $2)
             AND NOT (t.id::text = ANY($3))
             AND ($5 = 'operator'
                  OR ($5 = 'reader' AND (t.principal_id = $6
                        OR (t.conversation_id = ANY($7) AND COALESCE(ci.output @> '{"activity_members": true}'::jsonb, false))))
                  OR ($5 = 'delegate' AND t.principal_id = ANY($8)))
             AND ($9::bool IS NULL
                  OR (t.state = 'ended') > $9
                  OR ((t.state = 'ended') = $9
                      AND (COALESCE(t.ended_at, t.started_at, t.created_at), t.id) < ($10, $11::uuid)))
           ORDER BY (t.state = 'ended'), COALESCE(t.ended_at, t.started_at, t.created_at) DESC, t.id DESC
           LIMIT $4"#,
    )
    .bind(since)
    .bind(conversation)
    .bind(exclude)
    .bind(limit.clamp(0, ACTIVITY_ROWS_MAX))
    .bind(mode)
    .bind(principal)
    .bind(members)
    .bind(owners)
    .bind(after.map(|k| k.ended))
    .bind(after.map(|k| k.at))
    .bind(after.map(|k| k.id.as_str()))
    .fetch_all(pool)
    .await
}
