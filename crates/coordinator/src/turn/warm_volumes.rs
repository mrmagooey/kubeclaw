//! Volumes on task-scoped warm pods (docs/specs/2026-12-23-v2-task-workspaces.md TW14-TW19): the volumes of a starting pod are taken
//! under this call's lease and converted into holds of the pod's row by `start_row_with_holds`; a volume another pod still holds is
//! waited for (a stopping holder is reaped inline, a live holder of another sandbox is refused at once, a live holder of the same key
//! sends the call back to claim); and a row with holds is only deleted once no pod mounts its volumes any more.

use std::time::{Duration, Instant};

use kubeclaw_store::warm_sandbox::{self as store, WarmRow};
use uuid::Uuid;

use super::sandbox::SandboxEntry;
use super::volume::{self, PodVolumeStop, PodVolumes};
use super::warm::{self, COULD_NOT_START, RESET_NOTE};
use super::{failure::FailureCode, TurnContext, TurnDeps};
use crate::jobs::{JobRunner, VolumeMount, WorkSource};

/// W10 with a volume at `/work`: the files survived the replacement.
pub const RESET_NOTE_KEPT: &str =
    "(a new sandbox was started; earlier processes are gone; files in /work are kept)";

/// Poll interval while a holder is waited for.
const HOLDER_POLL: Duration = Duration::from_millis(250);
/// Pause before the volumes are taken again after a holder was released.
const RETAKE_PAUSE: Duration = Duration::from_millis(100);

/// What a holder of a wanted volume turned out to be.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum HolderOutcome {
    /// The holder is gone (or was reaped here): take the volumes again.
    Released,
    /// A live pod of this very key holds it: claim that pod instead.
    SameKey,
    /// A live pod of another sandbox holds it (its name).
    InUse(String),
    /// Still held when the start wait ran out.
    TimedOut,
}

/// Why a start that wanted volumes did not go on.
pub(super) enum Blocked {
    /// A sibling started the pod meanwhile: claim again.
    Claim,
    /// Refused: `(outcome label, failure code, the whole model-visible text)`.
    Refused(&'static str, FailureCode, String),
}

fn refused(code: FailureCode, text: impl Into<String>) -> Blocked {
    Blocked::Refused("refused", code, text.into())
}

/// Whether the live row `row` is the pod this call would have claimed.
fn is_same_key(row: &WarmRow, entry: &SandboxEntry, ctx: &TurnContext) -> bool {
    row.sandbox == entry.name
        && row.principal == ctx.principal.0
        && row.conversation_id == ctx.conversation.0
        && row.task_id == ctx.scope_task()
}

/// Decides what to do about the pod `warm_id` that holds a volume this start wants, until `deadline`.
pub(super) async fn wait_for_holder(
    deps: &TurnDeps,
    ctx: &TurnContext,
    entry: &SandboxEntry,
    warm_id: Uuid,
    deadline: Instant,
) -> HolderOutcome {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match store::get(&deps.pool, warm_id).await {
            Ok(None) => return HolderOutcome::Released,
            Ok(Some(row)) if row.state == "stopping" => {
                if warm::reap_within(
                    deps.jobs.as_ref(),
                    &deps.pool,
                    &row,
                    left.min(warm::INLINE_SETTLE),
                )
                .await
                {
                    return HolderOutcome::Released;
                }
            }
            Ok(Some(row)) if is_same_key(&row, entry, ctx) => return HolderOutcome::SameKey,
            Ok(Some(row)) => return HolderOutcome::InUse(row.sandbox),
            Err(e) => {
                tracing::warn!(warm = %warm_id, error = ?e, "reading the holder of a task volume failed")
            }
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return HolderOutcome::TimedOut;
        }
        tokio::time::sleep(HOLDER_POLL.min(left)).await;
    }
}

/// Takes the volumes of a starting pod (`entry.volumes`, task and deployment classes) under this call's lease, waiting for a stopping
/// holder to finish, until `deadline`.
pub(super) async fn acquire_for_start(
    deps: &TurnDeps,
    ctx: &TurnContext,
    entry: &SandboxEntry,
    deadline: Instant,
) -> Result<PodVolumes, Blocked> {
    loop {
        match volume::prepare_for_pod(deps, ctx, &entry.volumes, deadline).await {
            Ok(volumes) => return Ok(volumes),
            Err(PodVolumeStop::Refused(r)) => {
                return Err(Blocked::Refused("refused", r.code, r.text))
            }
            Err(PodVolumeStop::HeldBy(warm_id, _class)) => {
                match wait_for_holder(deps, ctx, entry, warm_id, deadline).await {
                    HolderOutcome::Released => {}
                    HolderOutcome::SameKey => return Err(Blocked::Claim),
                    HolderOutcome::InUse(name) => {
                        return Err(refused(
                            FailureCode::ToolUnavailable,
                            format!("volume in use by sandbox {name}"),
                        ))
                    }
                    HolderOutcome::TimedOut => {
                        return Err(refused(FailureCode::ToolUnavailable, COULD_NOT_START))
                    }
                }
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(refused(FailureCode::ToolUnavailable, COULD_NOT_START));
                }
                tokio::time::sleep(RETAKE_PAUSE.min(left)).await;
            }
        }
    }
}

/// The work source of a pod with these mounts: any mount at `/work` replaces the emptyDir (the pod builder requires the two to agree,
/// a read-only deployment claim at `/work` included).
pub(super) fn work_source(mounts: &[VolumeMount]) -> WorkSource {
    if mounts.iter().any(|m| m.path == "/work") {
        WorkSource::Pvc
    } else {
        WorkSource::EmptyDir
    }
}

/// The note prefixed to the result of a call that started a replacement pod `row`: the files-kept note only when a task volume (one the
/// row holds) is mounted at `/work`; a read-only deployment claim there keeps nothing.
pub(super) async fn restart_note(
    pool: &sqlx::PgPool,
    entry: &SandboxEntry,
    row: &WarmRow,
) -> &'static str {
    let Some(work) = entry.volumes.iter().find(|v| v.path == "/work") else {
        return RESET_NOTE;
    };
    match kubeclaw_store::volume::held_by(pool, row.id).await {
        Ok(held) if held.iter().any(|v| v.class == work.class) => RESET_NOTE_KEPT,
        _ => RESET_NOTE,
    }
}

/// Whether the pod of `row` may be considered gone for its volumes: a row without holds needs nothing more; a row with holds needs
/// every held volume free of pods on two checks one second apart (the hold is released with the row, right after).
pub(super) async fn holds_clear(jobs: &dyn JobRunner, pool: &sqlx::PgPool, row: &WarmRow) -> bool {
    match kubeclaw_store::volume::held_by(pool, row.id).await {
        Ok(held) if held.is_empty() => true,
        Ok(held) => {
            let ids: Vec<Uuid> = held.iter().map(|v| v.id).collect();
            volume::volumes_clear(jobs, &ids).await
        }
        Err(e) => {
            tracing::warn!(warm = %row.id, error = ?e, "reading the holds of a warm sandbox failed (the sweep retries)");
            false
        }
    }
}
