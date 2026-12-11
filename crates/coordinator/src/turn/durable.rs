//! Durable turn records on the coordinator side (docs/specs/2026-11-30-v2-durable-turns.md T3-T5, T10-T12).
//!
//! The `turn` table itself lives in `kubeclaw_store::turn`; this module holds what the coordinator adds around it: the serde payload
//! of an admitted inbound ([`InboundTurnPayload`], the data fields of `channel::Accepted` plus the admitting credential's verified
//! hash), the row builders for the four turn sources, the best-effort end writes, the drop guard of `run_turn_inner`
//! ([`TurnRowGuard`]) and the `turn_lease` loop ([`spawn_lease_loop`]). Recovery (T3 of the plan) is added here later.
//!
//! A row write NEVER changes what a turn sends or blocks it: every write here logs a warning on a database error and carries on.

use std::time::Duration;

use kubeclaw_proto::channel::AttachmentRef;
use kubeclaw_store::fence::Fence;
use kubeclaw_store::turn::{self as store, EndReason, NewTurn, TurnKind};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use super::control::Owner;
use super::lease;

/// How long a row's lease runs from each grant or renewal (T5).
pub const LEASE: Duration = Duration::from_secs(60);
/// How often the `turn_lease` loop renews this process's leases (T5): three renewals per lease.
pub const RENEW_EVERY: Duration = Duration::from_secs(20);

/// An attachment reference as stored in the payload (the proto type is not serde).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentPayload {
    pub uri: String,
    pub mime: String,
    pub size: u64,
    pub sha256: String,
    pub name: String,
}

impl From<&AttachmentRef> for AttachmentPayload {
    fn from(a: &AttachmentRef) -> Self {
        Self {
            uri: a.uri.clone(),
            mime: a.mime.clone(),
            size: a.size,
            sha256: a.sha256.clone(),
            name: a.name.clone(),
        }
    }
}

impl From<AttachmentPayload> for AttachmentRef {
    fn from(a: AttachmentPayload) -> Self {
        AttachmentRef {
            uri: a.uri,
            mime: a.mime,
            size: a.size,
            sha256: a.sha256,
            name: a.name,
        }
    }
}

/// T3: everything a recovered inbound turn needs that is data (nothing session-bound): the fields of `channel::Accepted` plus the
/// admitting credential's `verified_hash` (the dequeue gate re-checks it). Stored in `turn.payload` until the user `message` row exists
/// (T12). `Accepted` converts to and from it in `channel/mod.rs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboundTurnPayload {
    /// `Owner`: the principal and, for the anonymous principal only, the channel identity.
    pub owner_principal: Uuid,
    pub owner_anon_subject: Option<String>,
    pub principal: Uuid,
    pub idem: Option<String>,
    pub text: String,
    pub attachments: Vec<AttachmentPayload>,
    pub weak_sender: Option<String>,
    pub direct: bool,
    pub native_identity: String,
    pub conversation_kind: i32,
    pub native_message_id: String,
    pub claim: bool,
    pub verified_hash: String,
}

impl InboundTurnPayload {
    /// The `Owner` this payload was admitted under.
    pub fn owner(&self) -> Owner {
        Owner::from_parts(
            kubeclaw_store::PrincipalId(self.owner_principal),
            self.owner_anon_subject.clone(),
        )
    }
}

/// The row id of a turn id: `None` for a turn id that is not a uuid (a test's `"t1"`), which then has no row.
pub fn turn_uuid(turn_id: &str) -> Option<Uuid> {
    Uuid::parse_str(turn_id).ok()
}

/// The store link of a turn whose input a store write commits (`resume` record): `None` when `kind` is `None` or the turn id is not a
/// uuid (a test's `"t1"`), which has no row. The link carries the row's current owner and execution (R2 Task 5 replaces this with the
/// fence the turn captured at registration).
pub async fn turn_link(
    pool: &PgPool,
    ctx: &super::TurnContext,
    kind: Option<TurnKind>,
) -> Option<kubeclaw_store::turn::TurnLink> {
    let id = turn_uuid(&ctx.turn_id.0)?;
    let f = fence_or_skip(pool, id, "the durable turn link").await?;
    Some(kubeclaw_store::turn::TurnLink {
        id,
        kind: kind?,
        started_via: ctx.started_via.as_deref().map(str::to_string),
        owner: f.owner,
        execution: f.execution,
    })
}

/// Removes U+0000 from a text column value (`conversation_ref`, `source_ref`): Postgres TEXT cannot hold it, the same reason
/// [`scrub_nul`] cleans the payload. The slot key and the row then agree on the scrubbed form.
fn scrub_str(s: &str) -> String {
    s.replace('\0', "")
}

/// A row for an inbound turn (state is chosen by `admit_inbound_turn`).
pub fn inbound_row(
    owner: Uuid,
    turn_id: Uuid,
    channel_instance: &str,
    conversation_ref: &str,
    principal: Uuid,
    payload: &InboundTurnPayload,
) -> NewTurn {
    NewTurn {
        id: turn_id,
        kind: TurnKind::Inbound,
        channel_instance_id: channel_instance.to_string(),
        conversation_ref: scrub_str(conversation_ref),
        principal_id: principal,
        conversation_id: None,
        source_ref: None,
        // A plain data struct always serializes; the fallback only keeps this infallible.
        payload: serde_json::to_value(payload).ok().map(scrub_nul),
        owner,
        lease: LEASE,
        resume: None,
    }
}

/// jsonb cannot hold U+0000, and adapter-supplied strings can carry it. Removes it from every string of `v` (the user message row is
/// NUL-scrubbed the same way when the text is stored). Fields where the NUL changes the outcome (`native_message_id`,
/// `native_identity`) are made storable-or-empty by `Accepted::to_payload` BEFORE this runs.
fn scrub_nul(mut v: serde_json::Value) -> serde_json::Value {
    match &mut v {
        serde_json::Value::String(s) if s.contains('\0') => *s = s.replace('\0', ""),
        serde_json::Value::Array(a) => a.iter_mut().for_each(|x| *x = scrub_nul(x.take())),
        serde_json::Value::Object(o) => o.values_mut().for_each(|x| *x = scrub_nul(x.take())),
        _ => {}
    }
    v
}

/// A row for a turn that holds its slot before it starts (scheduled T10, follow-ups T11): inserted `running`.
#[allow(clippy::too_many_arguments)]
pub fn running_row(
    owner: Uuid,
    kind: TurnKind,
    turn_id: Uuid,
    channel_instance: &str,
    conversation_ref: &str,
    principal: Uuid,
    conversation: Uuid,
    source_ref: String,
) -> NewTurn {
    NewTurn {
        id: turn_id,
        kind,
        channel_instance_id: channel_instance.to_string(),
        conversation_ref: scrub_str(conversation_ref),
        principal_id: principal,
        conversation_id: Some(conversation),
        source_ref: Some(scrub_str(&source_ref)),
        payload: None,
        owner,
        lease: LEASE,
        resume: None,
    }
}

/// The fence of `id`'s row as it stands, or an owner-less fence for a missing row (which then passes: [`kubeclaw_store::fence`]).
/// A read error is returned, never turned into a nil-owner fence: that would be `Fenced` against any real row. The caller skips or
/// propagates. R2 Task 5 replaces this placeholder with the fence the turn captured at registration.
pub async fn placeholder_fence(pool: &PgPool, id: Uuid) -> Result<Fence, sqlx::Error> {
    Ok(match store::get(pool, id).await? {
        Some(row) => Fence::of(&row),
        None => Fence::fresh(id, Uuid::nil()),
    })
}

/// [`placeholder_fence`] for a best-effort write: a read error is logged (naming `what`) and the write is skipped (`None`).
async fn fence_or_skip(pool: &PgPool, id: Uuid, what: &str) -> Option<Fence> {
    match placeholder_fence(pool, id).await {
        Ok(f) => Some(f),
        Err(e) => {
            tracing::warn!(error = %e, turn_id = %id, "reading the turn row's fence failed; skipping {what}");
            None
        }
    }
}

/// Best-effort: ends the row of `turn_id` with `reason`. A turn id that is not a uuid has no row; a database error is logged only.
pub async fn end_row(pool: &PgPool, turn_id: &str, reason: EndReason) {
    let Some(id) = turn_uuid(turn_id) else { return };
    let Some(f) = fence_or_skip(pool, id, "ending the turn row").await else {
        return;
    };
    if let Err(e) = store::end(pool, &f, reason).await {
        tracing::warn!(error = %e, turn_id = %turn_id, reason = reason.as_str(), "ending the turn row failed; recovery will settle it");
    }
}

/// T11: inserts a follow-up's row (`running`: its slot and lease are already held). Best-effort: a database error is logged and the
/// follow-up runs without a durable record, exactly as it ran before the table existed.
pub async fn insert_followup_row(pool: &PgPool, row: NewTurn) {
    let id = row.id;
    let inserted = async {
        let mut conn = pool.acquire().await?;
        store::insert_running(&mut conn, &row).await
    }
    .await;
    if let Err(e) = inserted {
        tracing::warn!(error = %e, turn_id = %id, "recording a follow-up turn row failed; it runs without a durable record");
    }
}

/// Best-effort: `queued -> running` for the queued inbound path (T4).
pub async fn mark_running(pool: &PgPool, _owner: Uuid, turn_id: &str) {
    let Some(id) = turn_uuid(turn_id) else { return };
    let Some(f) = fence_or_skip(pool, id, "marking the turn row running").await else {
        return;
    };
    if let Err(e) = store::mark_running(pool, &f, LEASE).await {
        tracing::warn!(error = %e, turn_id = %turn_id, "marking the turn row running failed");
    }
}

/// Best-effort: records the conversation of a turn once known.
pub async fn set_conversation(pool: &PgPool, turn_id: &str, conversation: Uuid) {
    let Some(id) = turn_uuid(turn_id) else { return };
    let Some(f) = fence_or_skip(pool, id, "recording the turn row's conversation").await else {
        return;
    };
    if let Err(e) = store::set_conversation_id(pool, &f, conversation).await {
        tracing::warn!(error = %e, turn_id = %turn_id, "recording the turn row's conversation failed");
    }
}

/// T4: held by `run_turn_inner` for the life of the turn. [`Self::end`] writes the row's end with an explicit reason (and disarms the
/// guard). A guard dropped without it (a panic, or a dropped future) SPAWNS a best-effort `failed` write: `Drop` never awaits
/// I/O. If the process is exiting the write may be lost; the row then stays `running` and recovery ends it `interrupted`, which is the
/// right outcome for a cut turn.
///
/// Shutdown flag (docs/specs/2026-12-01-v2-turn-resume.md section 11): once `TurnControl::shutdown` ran, the drop write is skipped, so a turn
/// cut by the drain keeps its row `running` and the next process resumes it.
pub struct TurnRowGuard {
    pool: PgPool,
    id: Option<Uuid>,
    turn_id: String,
    control: std::sync::Arc<super::control::TurnControl>,
}

impl TurnRowGuard {
    pub fn new(
        pool: &PgPool,
        turn_id: &str,
        control: &std::sync::Arc<super::control::TurnControl>,
    ) -> Self {
        Self {
            pool: pool.clone(),
            id: turn_uuid(turn_id),
            turn_id: turn_id.to_string(),
            control: control.clone(),
        }
    }

    /// Disarms the guard without writing: the row stays `running` (the shutdown flag's gate for a failing turn, spec 11 item 2).
    pub fn leave_running(&mut self) {
        self.id = None;
    }

    /// Ends the row with `reason` and disarms the drop guard.
    pub async fn end(&mut self, reason: EndReason) {
        if self.id.take().is_some() {
            end_row(&self.pool, &self.turn_id, reason).await;
        }
    }
}

impl Drop for TurnRowGuard {
    fn drop(&mut self) {
        let Some(id) = self.id.take() else { return };
        // Spec 11 item 1: during the drain a cut turn keeps its row `running` for the next process to resume.
        if self.control.is_shut_down() {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let pool = self.pool.clone();
        rt.spawn(async move {
            let Some(f) = fence_or_skip(&pool, id, "ending the turn row after an abnormal exit").await else { return };
            if let Err(e) = store::end(&pool, &f, EndReason::Failed).await {
                tracing::warn!(error = %e, turn_id = %id, "ending the turn row after an abnormal exit failed; recovery will settle it");
            }
        });
    }
}

/// The startup recovery's phase-1 gate (docs/specs/2026-12-01-v2-turn-resume.md section 7): cloneable, fires once and stays fired. The
/// scheduler (and with it `task_tick`) waits on it; [`Phase1Signal`] fires it on EVERY exit of phase 1.
#[derive(Clone)]
pub struct Phase1Gate {
    tx: std::sync::Arc<tokio::sync::watch::Sender<bool>>,
}

impl Default for Phase1Gate {
    fn default() -> Self {
        Self::new()
    }
}

impl Phase1Gate {
    pub fn new() -> Self {
        Self {
            tx: std::sync::Arc::new(tokio::sync::watch::channel(false).0),
        }
    }

    /// Opens the gate (idempotent).
    pub fn fire(&self) {
        self.tx.send_replace(true);
    }

    pub fn is_fired(&self) -> bool {
        *self.tx.borrow()
    }

    /// Resolves once the gate has fired (at once if it already has).
    pub async fn wait(&self) {
        let mut rx = self.tx.subscribe();
        // The sender lives in `self`, so the channel cannot close while this future exists.
        let _ = rx.wait_for(|fired| *fired).await;
    }

    /// The signal phase 1 holds: dropping it fires the gate.
    pub fn signal(&self) -> Phase1Signal {
        Phase1Signal(self.clone())
    }
}

/// A clone of the gate whose `Drop` fires it: held by the phase-1 task, so a success, an error return and a panic (unwinding drops it)
/// all open the gate.
pub struct Phase1Signal(Phase1Gate);

impl Phase1Signal {
    pub fn fire(&self) {
        self.0.fire();
    }
}

impl Drop for Phase1Signal {
    fn drop(&mut self) {
        self.0.fire();
    }
}

/// Waits for `gate` at most `cap`; on the cap fires it itself and returns `false` (`true` when phase 1 fired it in time).
pub async fn wait_gate_or_fire(gate: &Phase1Gate, cap: Duration) -> bool {
    if tokio::time::timeout(cap, gate.wait()).await.is_ok() {
        return true;
    }
    gate.fire();
    false
}

/// T5: the `turn_lease` loop. Every [`RENEW_EVERY`] it extends the lease of this process's unfinished rows (the first pass runs at
/// once). STOP DESIGN: it ends on the shutdown signal, between renewals (a renewal in flight is completed first), and the returned
/// handle resolves only after its last renewal, so a caller that awaits the handle can call `release_leases` knowing no later
/// renewal re-extends a released lease (T9 does this at the end of `serve`).
///
/// R2 (HA-D2): a renewal that succeeds confirms `live`'s lease clock by the instant taken before the statement; one that times out
/// ([`lease::RENEW_TIMEOUT`]) or fails confirms nothing, so the turns' own timers stop them before the lease lapses. A live turn the
/// statement did not renew whose row is held elsewhere is fenced (stopped locally).
pub fn spawn_lease_loop(
    pool: PgPool,
    owner: Uuid,
    shutdown: kubeclaw_broker::shutdown::Shutdown,
    live: std::sync::Arc<super::live::LiveTurns>,
) -> tokio::task::JoinHandle<()> {
    spawn_lease_loop_with(pool, owner, shutdown, live, lease::LeaseTiming::default())
}

/// [`spawn_lease_loop`] with its own tick and renewal timeout (tests).
#[doc(hidden)]
pub fn spawn_lease_loop_with(
    pool: PgPool,
    owner: Uuid,
    shutdown: kubeclaw_broker::shutdown::Shutdown,
    live: std::sync::Arc<super::live::LiveTurns>,
    timing: lease::LeaseTiming,
) -> tokio::task::JoinHandle<()> {
    use crate::supervise::{self, FailureEpisode, PassResult, Transition};
    supervise::spawn_loop("turn_lease", move |handle| async move {
        let mut interval = tokio::time::interval(timing.every);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let stop = shutdown.wait();
        tokio::pin!(stop);
        let mut episode = FailureEpisode::default();
        loop {
            tokio::select! {
                biased;
                () = &mut stop => {
                    handle.finish(); // the shutdown signal: a normal end
                    return;
                }
                _ = interval.tick() => {}
            }
            // The turns registered before the statement are judged by it; a later registration is not.
            let before = live.snapshot();
            let started = tokio::time::Instant::now();
            let result = match tokio::time::timeout(
                timing.timeout,
                store::renew_leases(&pool, owner, LEASE),
            )
            .await
            {
                Ok(r) => r.map_err(anyhow::Error::from),
                Err(_) => Err(anyhow::anyhow!(
                    "the renewal timed out after {:?}",
                    timing.timeout
                )),
            };
            if let Ok(renewed) = &result {
                live.lease_clock().confirm(started);
                fence_lost_turns(&pool, owner, &live, before, renewed).await;
            }
            match episode.observe(result.is_err()) {
                Transition::Failed => {
                    tracing::warn!(error = ?result.as_ref().err(), "renewing the turn row leases failed; retrying at the next tick")
                }
                Transition::Recovered => tracing::info!("renewing the turn row leases recovered"),
                Transition::Unchanged => {}
            }
            handle.pass(if result.is_ok() {
                PassResult::Ok
            } else {
                PassResult::Failed
            });
        }
    })
}

/// Stops every live turn of `before` that `renewed` does not list and whose row is held elsewhere (`FenceState::Lost`). An absent row
/// (a turn without a durable record) or a row still ours changes nothing.
async fn fence_lost_turns(
    pool: &PgPool,
    owner: Uuid,
    live: &super::live::LiveTurns,
    before: Vec<(String, i32)>,
    renewed: &[(Uuid, i32)],
) {
    use kubeclaw_store::fence::{self, FenceState};
    for (turn_id, execution) in before {
        let Some(id) = turn_uuid(&turn_id) else {
            continue;
        };
        if renewed.contains(&(id, execution)) {
            continue;
        }
        match fence::state(
            pool,
            &Fence {
                turn: id,
                owner,
                execution,
            },
        )
        .await
        {
            Ok(FenceState::Lost) => {
                if live.fence_turn(&turn_id) {
                    tracing::warn!(turn_id = %turn_id, "a turn is no longer owned by this process (recovered elsewhere): stopping it");
                }
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(error = %e, turn_id = %turn_id, "reading a turn row's fence state failed; the turn is not judged this tick")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_gate_stays_closed_until_fired_and_a_signal_fires_it_on_drop() {
        let gate = Phase1Gate::new();
        assert!(!gate.is_fired());
        assert!(tokio::time::timeout(Duration::from_millis(30), gate.wait())
            .await
            .is_err());
        drop(gate.signal());
        assert!(gate.is_fired());
        gate.wait().await;
        // A clone sees it too, and firing again is harmless.
        gate.clone().wait().await;
        gate.fire();
    }

    #[tokio::test]
    async fn the_gate_fires_on_success_error_and_panic_of_the_phase_1_task() {
        for how in ["success", "error", "panic"] {
            let gate = Phase1Gate::new();
            let signal = gate.signal();
            let task = tokio::spawn(async move {
                let _signal = signal;
                match how {
                    "panic" => panic!("phase 1 panicked"),
                    "error" => Err::<(), _>(anyhow::anyhow!("boom")),
                    _ => Ok(()),
                }
            });
            let _ = task.await;
            tokio::time::timeout(Duration::from_secs(2), gate.wait())
                .await
                .unwrap_or_else(|_| panic!("{how}: gate did not fire"));
        }
    }

    #[tokio::test]
    async fn the_cap_fires_the_gate_itself() {
        let gate = Phase1Gate::new();
        assert!(!wait_gate_or_fire(&gate, Duration::from_millis(20)).await);
        assert!(gate.is_fired());
        let fired = Phase1Gate::new();
        fired.fire();
        assert!(wait_gate_or_fire(&fired, Duration::from_millis(20)).await);
    }

    #[test]
    fn a_non_uuid_turn_id_has_no_row() {
        assert!(turn_uuid("t1").is_none());
        assert!(turn_uuid(&Uuid::new_v4().to_string()).is_some());
    }

    #[test]
    fn nul_is_scrubbed_from_every_string_of_a_payload() {
        let v =
            scrub_nul(serde_json::json!({"a": "x\u{0}y", "b": ["\u{0}z", 1], "c": {"d": "ok"}}));
        assert_eq!(
            v,
            serde_json::json!({"a": "xy", "b": ["z", 1], "c": {"d": "ok"}})
        );
    }

    #[test]
    fn nul_is_scrubbed_from_the_ref_columns() {
        let row = running_row(
            Uuid::new_v4(),
            TurnKind::Scheduled,
            Uuid::new_v4(),
            "chan",
            "ro\u{0}om",
            Uuid::new_v4(),
            Uuid::new_v4(),
            "s\u{0}1".into(),
        );
        assert_eq!(row.conversation_ref, "room");
        assert_eq!(row.source_ref.as_deref(), Some("s1"));
    }

    #[test]
    fn attachment_payload_round_trips() {
        let a = AttachmentRef {
            uri: "u".into(),
            mime: "m".into(),
            size: 7,
            sha256: "s".into(),
            name: "n".into(),
        };
        let back: AttachmentRef = AttachmentPayload::from(&a).into();
        assert_eq!(back, a);
    }
}
