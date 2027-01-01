//! The shared principal erase (docs/specs/2026-12-01-v2-data-governance.md 8.5): the body `POST /admin/users/:username/erase` used to
//! hold inline, now also run by user self-erasure (`self_erase`). It does NOT disable the user and does NOT check guards: each caller
//! owns its own (the admin route: 404, self, anonymous/non-human, dominance, disabled-first 409; self-erasure: its eligibility checks and
//! the disable step). Resumable and idempotent: every step finds nothing on a re-run.

use std::sync::Arc;
use std::time::Duration;

use kubeclaw_store::principal_erase::{
    erase_principal_rows, PrincipalEraseCounts, PrincipalEraseError,
};
use kubeclaw_store::PrincipalId;
use sqlx::PgPool;

use crate::jobs::JobRunner;
use crate::secrets::writer::SecretWriter;
use crate::turn::control::{Canceller, SlotKey, TurnControl};

/// What the erase needs. Built from `AdminState` by the admin route and from `TurnDeps` plus the secret writer by the channel service.
pub struct EraseDeps {
    pub pool: PgPool,
    pub turns: Arc<TurnControl>,
    pub jobs: Option<Arc<dyn JobRunner>>,
    pub secret_writer: Arc<dyn SecretWriter>,
    /// How long to wait for an owned conversation's turn slot before failing with [`EraseError::ConversationBusy`].
    pub busy_wait: Duration,
    /// Self-erase only: the `(instance, conversation_ref)` the request was made in; erased with the direct conversations
    /// (`conversation::erasable_conversation_ids`). `None` for the admin erase.
    pub request_conversation: Option<(String, String)>,
}

/// Who erases: an operator, or the user themself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EraseActor {
    Admin(PrincipalId),
    SelfErase(PrincipalId),
}

impl EraseActor {
    /// The audit `via` of every row this erase writes.
    pub fn via(&self) -> &'static str {
        match self {
            EraseActor::Admin(_) => "admin",
            EraseActor::SelfErase(_) => "self",
        }
    }

    pub fn principal(&self) -> PrincipalId {
        match self {
            EraseActor::Admin(p) | EraseActor::SelfErase(p) => *p,
        }
    }

    fn canceller(&self) -> Canceller {
        match self {
            EraseActor::Admin(p) => Canceller::Admin(*p),
            EraseActor::SelfErase(p) => Canceller::Principal(*p),
        }
    }

    fn erase_by(&self) -> kubeclaw_store::conversation::EraseBy {
        use kubeclaw_store::conversation::EraseBy;
        match self {
            EraseActor::Admin(p) => EraseBy::Admin(p.0),
            EraseActor::SelfErase(p) => EraseBy::SelfErase(p.0),
        }
    }

    /// The task audit text; the admin text is the one the route always wrote.
    fn task_cancel_text(&self) -> String {
        match self {
            EraseActor::Admin(p) => format!("task cancelled by admin {} (principal erase)", p.0),
            EraseActor::SelfErase(p) => format!("task cancelled by user {} (self erase)", p.0),
        }
    }
}

#[derive(Debug)]
pub enum EraseError {
    /// An owned conversation's turn slot stayed busy for `busy_wait`; re-run the erase.
    ConversationBusy,
    /// The user was re-enabled during the erase.
    NotDisabled,
    NotFound,
    /// The anonymous principal or a service principal.
    Protected,
    Internal(anyhow::Error),
}

impl std::fmt::Display for EraseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EraseError::ConversationBusy => f.write_str("an owned conversation is busy"),
            EraseError::NotDisabled => f.write_str("the user was re-enabled during the erase"),
            EraseError::NotFound => f.write_str("no such user"),
            EraseError::Protected => f.write_str("the principal cannot be erased"),
            EraseError::Internal(e) => write!(f, "{e}"),
        }
    }
}

impl From<anyhow::Error> for EraseError {
    fn from(e: anyhow::Error) -> Self {
        EraseError::Internal(e)
    }
}

/// What one erase did (the admin route's JSON and the self-erase INFO line are built from it).
#[derive(Debug, Clone)]
pub struct EraseReport {
    pub conversations_erased: u64,
    pub services_removed: u64,
    pub secrets_removed: u64,
    pub counts: PrincipalEraseCounts,
}

fn internal(e: impl Into<anyhow::Error>) -> EraseError {
    EraseError::Internal(e.into())
}

/// Bound of the principal's flag write (the local cancel stands whatever it does).
const FLAG_BOUND: Duration = Duration::from_secs(2);

/// Flags every unfinished turn of `target` on every replica as cancel-requested by the actor (HA-D10), one transaction bounded at
/// [`FLAG_BOUND`]; the owners cancel on their notify or poll. Written in single mode too (one code path). A failed or timed-out write
/// is logged: the local cancel stands, and each conversation's own flag-and-wait pass follows.
async fn flag_principal_turns(pool: &sqlx::PgPool, target: PrincipalId, actor: PrincipalId) {
    let flagged = async {
        let mut tx = pool.begin().await?;
        let scope = kubeclaw_store::turn_slot::CancelScope::Principal(target.0);
        kubeclaw_store::turn_slot::request_cancel_scope(&mut tx, scope, Some(actor.0)).await?;
        tx.commit().await
    };
    match tokio::time::timeout(FLAG_BOUND, flagged).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "flagging the principal's turns failed; the local cancel stands")
        }
        Err(_) => {
            tracing::warn!("flagging the principal's turns timed out; the local cancel stands")
        }
    }
}

/// `egress::erase_runs_of_subject` in its own transaction: the egress rows of the direct tool calls bound to `subject`'s tasks.
async fn erase_bound_egress(pool: &sqlx::PgPool, subject: uuid::Uuid) -> Result<u64, EraseError> {
    let mut tx = pool.begin().await.map_err(internal)?;
    let removed = kubeclaw_store::egress::erase_runs_of_subject(&mut tx, subject)
        .await
        .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(removed)
}

/// Erases the data held for `target` (a disabled human user): cancels the user's turns and running tasks, erases each owned
/// conversation behind its turn slot, removes per-user services and secret values through the secret lifecycle, runs the transactional
/// rest (`erase_principal_rows`, audited with the actor's `via`), then the post-commit announcements and warm-pod and PVC deletes.
/// The one audit row per call: the store writes it when it erased something, otherwise this function does.
pub async fn erase_principal(
    deps: &EraseDeps,
    target: PrincipalId,
    actor: EraseActor,
) -> Result<EraseReport, EraseError> {
    let pool = &deps.pool;
    let target_uuid = target.0;
    let actor_id = actor.principal();

    // Before any destructive pre-step (cancelling turns, erasing conversations): the account must still be disabled. The store re-checks under
    // the row lock for the final transaction, but by then the conversations would be gone; a user re-enabled since the caller decided to
    // erase (the startup resume of a self-erase, an operator racing an admin erase) must keep their data.
    if let Some(status) = kubeclaw_store::rbac::user_status_by_id(pool, target_uuid)
        .await
        .map_err(internal)?
    {
        if status != "disabled" {
            return Err(EraseError::NotDisabled);
        }
    }

    // Stop in-flight work: running and queued turns on every slot; running tasks through the task-cancel path
    // (the row flip; the background-Job reaper then deletes the Kubernetes Job of every cancelled job row).
    let by = actor.canceller();
    deps.turns.cancel_principal(target, by.clone());
    flag_principal_turns(pool, target, actor_id).await;
    let mut running: Vec<uuid::Uuid> =
        kubeclaw_store::task::running_task_ids_of_principal(pool, target_uuid)
            .await
            .map_err(internal)?;
    // The direct tool calls bound to the target's tasks (docs/specs/2027-01-01-v2-task-bound-tool-calls.md D6): their own tasks are the
    // key user's, and they are stopped the same way; their runs stop through their watchers.
    running.extend(
        kubeclaw_store::agent_run::running_bound_task_ids_of_subject(pool, target_uuid)
            .await
            .map_err(internal)?,
    );
    for id in running {
        let id = kubeclaw_store::task::TaskId(id);
        // The user's data is being erased: close the capability notice BEFORE the cancel, so the leader never finds a
        // cancelled row with an intact conversation ref and mints an identity token for this user (the scrub comes later).
        if kubeclaw_store::task::close_capability_notice_for_erase(pool, id)
            .await
            .map_err(internal)?
        {
            crate::task::cap_notice::count(crate::task::cap_notice::Outcome::Skipped, 1);
        }
        let outcome = kubeclaw_store::task::cancel_task_for_erase(pool, id, actor_id, actor.via())
            .await
            .map_err(internal)?;
        if matches!(outcome, kubeclaw_store::task::CancelTaskOutcome::Cancelled) {
            if let Ok(Some(task_row)) = kubeclaw_store::task::get_task(pool, id).await {
                crate::task::audit_task(pool, &task_row, "allow", &actor.task_cancel_text()).await;
            }
        }
    }

    // The egress rows of the calls bound to the target's tasks, while their run rows still name them (the conversation erase below removes
    // the runs).
    let bound_egress_removed = erase_bound_egress(pool, target_uuid).await?;

    // Owned conversations and the principal's own direct conversations (and the conversations of the calls bound to the target's tasks):
    // the #50 erase, one transaction each, behind the slot-acquire loop.
    let mut conversations_erased = 0u64;
    let also = deps
        .request_conversation
        .as_ref()
        .map(|(i, r)| (i.as_str(), r.as_str()));
    for id in kubeclaw_store::conversation::erasable_conversation_ids(pool, target_uuid, also)
        .await
        .map_err(internal)?
    {
        let Some((instance, conv_ref)) = kubeclaw_store::conversation::conversation_slot(pool, id)
            .await
            .map_err(internal)?
        else {
            continue;
        };
        let key = SlotKey::new(&instance, &conv_ref);
        let Some(_slot) = crate::channel::delete::acquire_slot(
            &deps.turns,
            pool,
            &key,
            by.clone(),
            "erase",
            deps.busy_wait,
            crate::channel::delete::BUSY_POLL,
        )
        .await
        else {
            return Err(EraseError::ConversationBusy);
        };
        // The list was computed before the slot wait: re-check under the slot (errata E12).
        if !kubeclaw_store::conversation::still_erasable(pool, target_uuid, id, also)
            .await
            .map_err(internal)?
        {
            tracing::warn!(conversation = %id, "principal erase: conversation no longer erasable after the slot wait; skipped");
            continue;
        }
        if let Some(c) = kubeclaw_store::conversation::erase_by_id_as(pool, id, actor.erase_by())
            .await
            .map_err(internal)?
        {
            crate::turn::approval_row::announce_erased_approvals(
                pool,
                &deps.turns,
                &c.cancelled_approvals,
            )
            .await;
            if let Some(jobs) = &deps.jobs {
                crate::turn::warm::delete_pods(jobs.as_ref(), &c.warm_pods).await;
                crate::turn::volume::delete_pvcs(jobs.as_ref(), &c.volumes_pending).await;
            }
            conversations_erased += 1;
        }
    }

    // Per-user services and secret values (no FK): through the lifecycle, backend value first, then the rows.
    let lifecycle = crate::secrets::lifecycle::LifecycleDeps {
        pool: pool.clone(),
        writer: deps.secret_writer.clone(),
    };
    let services: Vec<uuid::Uuid> =
        kubeclaw_store::service::service_ids_owned_by(pool, target_uuid)
            .await
            .map_err(internal)?;
    let mut services_removed = 0u64;
    for sid in services {
        match crate::secrets::lifecycle::delete_service(&lifecycle, sid).await {
            Ok(()) => services_removed += 1,
            Err(crate::secrets::lifecycle::LifecycleError::NotFound) => {}
            Err(e) => return Err(internal(anyhow::anyhow!("{e:?}"))),
        }
    }
    // Any remaining per-user key (a template's per-user value, an orphan): backend value first, metadata after, so a
    // backend failure keeps the metadata row and a re-run finds the key again.
    let strays: Vec<String> = kubeclaw_store::secret_meta::keys_owned_by(pool, target_uuid)
        .await
        .map_err(internal)?;
    let mut secrets_removed = 0u64;
    for key in strays {
        match deps.secret_writer.delete(Some(target_uuid), &key).await {
            Ok(()) | Err(crate::secrets::writer::SecretWriteError::ReadOnlyBackend) => {}
            Err(e) => return Err(internal(anyhow::anyhow!("{e:?}"))),
        }
        kubeclaw_store::secret_meta::delete_secret_meta(pool, Some(target_uuid), &key)
            .await
            .map_err(internal)?;
        secrets_removed += 1;
    }

    // The transactional rest (tasks, schedules, keys, quota, memberships, bindings, labels).
    let mut c = match erase_principal_rows(pool, target_uuid, actor_id, actor.via()).await {
        Ok(c) => c,
        Err(PrincipalEraseError::NotDisabled) => return Err(EraseError::NotDisabled),
        Err(PrincipalEraseError::NotFound) => return Err(EraseError::NotFound),
        Err(PrincipalEraseError::Protected) => return Err(EraseError::Protected),
        Err(PrincipalEraseError::Db(e)) => return Err(EraseError::Internal(e)),
    };
    c.egress_rows_removed += bound_egress_removed;
    crate::turn::approval_row::announce_erased_approvals(pool, &deps.turns, &c.cancelled_approvals)
        .await;
    if let Some(jobs) = &deps.jobs {
        crate::turn::warm::delete_pods(jobs.as_ref(), &c.warm_pods).await;
        crate::turn::volume::delete_pvcs(jobs.as_ref(), &c.volumes_pending).await;
    }
    // One audit row per accepted request: the store reports `audited` when it wrote one.
    if !c.audited {
        kubeclaw_store::audit::insert_audit(
            pool,
            actor_id.0,
            "admin",
            &format!("user:{target_uuid}"),
            "allow",
            &format!(
                "principal erase requested: nothing left in the store (conversations_erased={conversations_erased} \
                 services_removed={services_removed} secrets_removed={secrets_removed})"
            ),
            Some(actor.via()),
        )
        .await
        .map_err(internal)?;
    }
    Ok(EraseReport {
        conversations_erased,
        services_removed,
        secrets_removed,
        counts: c,
    })
}
