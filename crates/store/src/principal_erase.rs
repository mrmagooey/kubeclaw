//! #52: the non-conversation half of "erase everything held for one principal"
//! (docs/specs/2026-10-15-v2-deferred-adapter-issues.md.4 procedure steps 4, 5, 7, 8, 9). The user row is KEPT as a
//! disabled tombstone (D17) so a re-login resolves to it and is refused rather than re-provisioned.

use crate::{PrincipalId, ANONYMOUS_PRINCIPAL};
use sqlx::PgPool;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrincipalEraseCounts {
    pub native_identity_scrubbed: u64,
    pub schedules_removed: u64,
    pub tasks_scrubbed: u64,
    pub tasks_cancelled: u64,
    /// `agent_run` rows deleted for the principal (their task rows are scrubbed above, never deleted).
    pub agent_runs_removed: u64,
    /// `task_group` rows deleted for the principal.
    pub task_groups_removed: u64,
    /// Undelivered `task_event_outbox` rows deleted for the principal.
    pub task_events_removed: u64,
    /// Rows deleted from `hook_notice` for the principal (sent or not).
    pub hook_notices_removed: u64,
    /// Rows deleted from `notice_grant` for the principal.
    pub notice_grants_removed: u64,
    /// Parked approval notices deleted (A11); never replaced by `resolved` rows.
    pub approval_notices_removed: u64,
    pub role_bindings_removed: u64,
    pub api_keys_removed: u64,
    pub link_codes_removed: u64,
    pub quota_buckets_removed: u64,
    /// `llm_usage` ledger plus `llm_usage_daily` rollup rows deleted for the principal (docs/specs/2026-12-01-v2-usage-budgets.md D24';
    /// the principal's user budgets go too but are not counted).
    pub usage_rows_removed: u64,
    /// `egress_event` and `egress_workload` rows deleted for the principal (docs/specs/2026-12-09-v2-egress-visibility.md V7).
    pub egress_rows_removed: u64,
    /// Parked approvals cancelled by this erase as `(id, run profile, run mode)` (the run row is deleted). The caller announces them.
    pub cancelled_approvals: Vec<(uuid::Uuid, String, String)>,
    pub group_memberships_removed: u64,
    /// `conversation_member` (roster) rows deleted for the principal (docs/specs/2026-11-27-v2-activity.md E13).
    pub conversation_members_removed: u64,
    /// `access_grant` rows deleted where the principal is the delegate or the target (docs/specs/2026-12-05-v2-delegated-access.md D13). Rows
    /// where it is only `granted_by` or `revoked_by` stay: they are history and the user row remains as a tombstone.
    pub access_grants_removed: u64,
    /// `approval_request` rows the principal decided as a delegate whose `decided_by_delegate` / `decided_grant_id` this erase set to NULL
    /// (docs/specs/2026-12-05-v2-delegated-access.md D10; the rows keep `resolution = 'delegate'`).
    pub delegate_decisions_cleared: u64,
    /// `authz_audit` plus `approval_request` rows of the principal whose model rationale this erase set to NULL (only rows that had one,
    /// so a re-run counts 0).
    pub rationale_scrubbed: u64,
    /// Pod names of the principal's warm sandboxes, whose rows this erase moved to `stopping` (docs/specs/2026-11-26-v2-warm-sandboxes.md
    /// W8). The caller deletes the pods after commit (best effort; the sweep retries). A re-run returns the pods of rows still present.
    pub warm_pods: Vec<String>,
    /// PVC names of the principal's managed volumes, whose rows this erase moved to `erasing` (docs/specs/2026-11-26-v2-managed-volumes.md V10;
    /// rows of conversations erased earlier included). Pending until the sweep confirms each PVC gone.
    pub volumes_pending: Vec<String>,
    /// True iff THIS call set `"user".erased_at` (the first complete erase) and therefore enqueued the `erased` lifecycle event.
    /// Counts as "erased something" for `audited`.
    pub newly_erased: bool,
    /// True iff this call wrote the erase audit row (it does when any count above is non-zero or `newly_erased`). The caller writes its own
    /// row iff this is false.
    pub audited: bool,
}

impl PrincipalEraseCounts {
    /// True when any count other than `warm_pods` and `volumes_pending` is set: the pods and PVCs to delete are not "something erased" (a
    /// re-run still lists rows awaiting their deletion and must stay audit-free).
    pub fn erased_something(&self) -> bool {
        let without_pods = PrincipalEraseCounts { warm_pods: Vec::new(), volumes_pending: Vec::new(), ..self.clone() };
        without_pods != PrincipalEraseCounts::default()
    }
}

#[derive(Debug)]
pub enum PrincipalEraseError {
    NotDisabled,
    NotFound,
    /// The anonymous principal or a service principal.
    Protected,
    Db(anyhow::Error),
}

impl From<sqlx::Error> for PrincipalEraseError {
    fn from(e: sqlx::Error) -> Self {
        Self::Db(e.into())
    }
}

/// Erases the rows held for `user` that are not conversations, in ONE transaction. Idempotent: a re-run finds nothing
/// and returns all-zero counts (and writes no audit row). The caller has already disabled the user and owns the
/// conversation, service and secret steps. `actor` and `via` (`'admin'` for an operator, `'self'` for self-erasure; the audit row's
/// `principal` and `via`) name who erases. Also deletes the principal's pending `self_erase_request` rows (uncounted).
///
/// The whole transaction is retried up to three times on a deadlock or serialization failure (SQLSTATE 40P01 / 40001): it is idempotent.
pub async fn erase_principal_rows(
    pool: &PgPool,
    user: uuid::Uuid,
    actor: PrincipalId,
    via: &str,
) -> Result<PrincipalEraseCounts, PrincipalEraseError> {
    crate::db::retry_tx(
        |e: &PrincipalEraseError| matches!(e, PrincipalEraseError::Db(e) if crate::db::is_retryable_anyhow(e) || is_lock_timeout(e)),
        || erase_principal_rows_once(pool, user, actor, via),
    )
    .await
}

/// Queued notices (docs/specs/2026-10-30-v2-hook-notices.md 4.8) and notice grants (docs/specs/2026-12-27-v2-capability-notices.md) of the
/// principal: the first hold capability text for them, the second name a conversation and a capability.
async fn erase_notice_rows(
    tx: &mut sqlx::PgConnection,
    user: uuid::Uuid,
    c: &mut PrincipalEraseCounts,
) -> Result<(), PrincipalEraseError> {
    c.hook_notices_removed = crate::hook_notice::delete_for_principal(tx, user).await.map_err(PrincipalEraseError::Db)?;
    c.notice_grants_removed = crate::notice_grant::delete_for_principal(tx, user).await.map_err(PrincipalEraseError::Db)?;
    Ok(())
}

/// SQLSTATE 55P03 (`lock_not_available`): the egress write lock was not free within the erase's `lock_timeout`; the whole transaction is
/// idempotent, so it is run again.
fn is_lock_timeout(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<sqlx::Error>().and_then(|e| e.as_database_error()).and_then(|d| d.code()).is_some_and(|c| c == "55P03")
    })
}

/// The erase's marking of the stores whose objects a sweep deletes: managed volumes (the returned PVC names) and run exports
/// (docs/specs/2026-12-30-v2-run-file-export.md 8.10, to `erasing`).
async fn mark_volumes_and_exports(tx: &mut sqlx::PgConnection, user: uuid::Uuid) -> anyhow::Result<Vec<String>> {
    let volumes = crate::volume::erase_principal(tx, user).await?;
    crate::run_export::erase_principal(tx, user).await?;
    Ok(volumes)
}

async fn erase_principal_rows_once(
    pool: &PgPool,
    user: uuid::Uuid,
    actor: PrincipalId,
    via: &str,
) -> Result<PrincipalEraseCounts, PrincipalEraseError> {
    if user == ANONYMOUS_PRINCIPAL {
        return Err(PrincipalEraseError::Protected);
    }
    let mut tx = pool.begin().await?;
    let row: Option<(String, String, bool)> = sqlx::query_as(
        r#"SELECT status, kind, erased_at IS NOT NULL FROM "user" WHERE id = $1 FOR UPDATE"#,
    )
    .bind(user)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((status, kind, already_erased)) = row else {
        return Err(PrincipalEraseError::NotFound);
    };
    if kind != "human" {
        return Err(PrincipalEraseError::Protected);
    }
    if status != "disabled" {
        return Err(PrincipalEraseError::NotDisabled);
    }
    // Lock order conversation -> task_group -> task, as `inject_group_results` (conversation FOR SHARE, task rows, then the group) and
    // conversation erase take it: lock every conversation the principal's tasks or groups sit in first, in id order, so an in-flight
    // injection serialises against this erase instead of deadlocking with the group/task locks below.
    sqlx::query(
        "SELECT id FROM conversation WHERE id IN (SELECT conversation_id FROM task WHERE principal = $1 \
                                                  UNION SELECT conversation_id FROM task_group WHERE principal = $1 UNION SELECT conversation_id FROM agent_run WHERE subject_principal = $1) \
         ORDER BY id FOR UPDATE",
    )
    .bind(user)
    .fetch_all(&mut *tx)
    .await?;
    // docs/specs/2026-10-30-v2-task-join.md 4.10: the principal's groups (the conversation_ref copy goes with the row). First, before
    // any task-row write: lock order task_group -> task, as `mark_ready_groups` takes it; the FK `ON DELETE SET NULL` clears group_id.
    let task_groups_removed = delete_task_groups(&mut tx, user).await?;
    lock_running_tasks_parents_first(&mut tx, user).await?;
    let tasks_cancelled = sqlx::query(
        "UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:principal_erased', \
                cancel_reason = 'cancelled' WHERE (principal = $1 OR id IN (SELECT task_id FROM agent_run WHERE subject_principal = $1)) AND status = 'running'",
    )
    .bind(user)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let mut c = PrincipalEraseCounts { tasks_cancelled, task_groups_removed, ..Default::default() };
    sqlx::query("DELETE FROM task_output_chunk WHERE task_id IN (SELECT id FROM task WHERE principal = $1)")
        .bind(user)
        .execute(&mut *tx)
        .await?;
    c.tasks_scrubbed = sqlx::query(
        "UPDATE task SET description = '[erased]', \
                result_preview = CASE WHEN result_preview IS NULL THEN NULL ELSE '[erased]' END, \
                result_content = NULL, progress_note = NULL, cancel_note = NULL, output_sha256 = NULL, output_size = NULL, \
                output_staged = 0, conversation_ref = 'erased:principal' \
         WHERE (principal = $1 OR id IN (SELECT task_id FROM agent_run WHERE subject_principal = $1)) AND (description <> '[erased]' OR result_content IS NOT NULL OR progress_note IS NOT NULL OR cancel_note IS NOT NULL OR output_sha256 IS NOT NULL OR output_staged > 0 \
                OR conversation_ref <> 'erased:principal')",
    )
    .bind(user)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    // docs/specs/2026-11-24-v2-agent-run-approvals.md: the FK is ON DELETE SET NULL. Lock order task -> agent_run -> approval_request:
    // the tasks were updated above, so lock the runs (ORDER BY id), cancel their pending parked requests, then delete (see the
    // conversation erase for why a racing park cannot leave an orphan).
    let run_ids: Vec<uuid::Uuid> = sqlx::query_scalar("SELECT id FROM agent_run WHERE principal = $1 OR subject_principal = $1 ORDER BY id FOR UPDATE")
        .bind(user)
        .fetch_all(&mut *tx)
        .await?;
    c.cancelled_approvals = sqlx::query_as(
        "UPDATE approval_request a SET state = 'cancelled', resolution = 'turn_cancelled', decided_at = now(), channel_code_hash = NULL, owner_subject = NULL \
         FROM agent_run r \
         WHERE r.id = a.agent_run_id AND a.parked AND a.state = 'pending' AND a.agent_run_id = ANY($1) \
         RETURNING a.id, r.profile, r.mode",
    )
    .bind(&run_ids)
    .fetch_all(&mut *tx)
    .await?;
    let cancelled_ids: Vec<uuid::Uuid> = c.cancelled_approvals.iter().map(|(id, _, _)| *id).collect();
    crate::approval_request::audit_system_resolution(&mut tx, &cancelled_ids, "cancelled").await.map_err(PrincipalEraseError::Db)?;
    // docs/specs/2026-11-25-v2-parked-approval-notices.md A11: after the requests are locked and cancelled, drop the principal's notices.
    c.approval_notices_removed = crate::approval_notice::delete_for_principal(&mut tx, user)
        .await
        .map_err(PrincipalEraseError::Db)?;
    // docs/specs/2026-11-21-v2-subagents.md 4.7: the principal's subagent runs hold their task text and result preview. The egress rows of
    // the calls bound to its tasks go first (they are found through the run rows; docs/specs/2027-01-01-v2-task-bound-tool-calls.md).
    c.egress_rows_removed = crate::egress::erase_runs_of_subject(&mut tx, user).await?;
    c.agent_runs_removed = sqlx::query("DELETE FROM agent_run WHERE principal = $1 OR subject_principal = $1")
        .bind(user)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    // docs/specs/2026-10-28-v2-task-complete-hook.md T11: tasks are scrubbed in place, never deleted, so the outbox's FK cascade
    // never fires; delete the principal's undelivered events (and with them any snapshotted result text) here.
    c.task_events_removed =
        crate::task_event_outbox::delete_undelivered_for_principal(&mut tx, user)
            .await
            .map_err(PrincipalEraseError::Db)?;
    erase_notice_rows(&mut tx, user, &mut c).await?;
    c.warm_pods = crate::warm_sandbox::erase_principal(&mut tx, user).await.map_err(PrincipalEraseError::Db)?;
    c.volumes_pending = mark_volumes_and_exports(&mut tx, user).await.map_err(PrincipalEraseError::Db)?;
    c.schedules_removed = sqlx::query("DELETE FROM schedule WHERE principal = $1")
        .bind(user)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    c.api_keys_removed = sqlx::query("DELETE FROM admin_api_key WHERE user_id = $1")
        .bind(user)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    c.link_codes_removed = sqlx::query("DELETE FROM link_code WHERE requester_user_id = $1")
        .bind(user)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    // The pending self-erasure confirmation (docs/specs/2026-12-01-v2-data-governance.md 5): no count, not "something erased".
    sqlx::query("DELETE FROM self_erase_request WHERE principal = $1")
        .bind(user)
        .execute(&mut *tx)
        .await?;
    c.quota_buckets_removed = sqlx::query("DELETE FROM quota_bucket WHERE principal = $1")
        .bind(user)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    c.usage_rows_removed = crate::usage::erase_principal(&mut tx, user).await.map_err(PrincipalEraseError::Db)?;
    c.group_memberships_removed = sqlx::query("DELETE FROM group_member WHERE user_id = $1")
        .bind(user)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    c.conversation_members_removed = sqlx::query("DELETE FROM conversation_member WHERE principal = $1")
        .bind(user)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    c.access_grants_removed = sqlx::query("DELETE FROM access_grant WHERE delegate_id = $1 OR target_id = $1")
        .bind(user)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    c.role_bindings_removed = sqlx::query(
        "DELETE FROM role_binding WHERE subject_kind = 'user' AND subject_id = $1::text",
    )
    .bind(user)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    c.native_identity_scrubbed = sqlx::query(
        "UPDATE message m SET native_identity = $2 FROM conversation cv, identity i \
         WHERE m.conversation_id = cv.id AND i.user_id = $1 AND i.provider = 'channel:' || cv.channel_instance_id \
           AND i.subject = m.native_identity",
    )
    .bind(user).bind(crate::ERASED_NATIVE_IDENTITY)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    sqlx::query(r#"UPDATE "user" SET email = NULL, password_hash = NULL WHERE id = $1"#)
        .bind(user)
        .execute(&mut *tx)
        .await?;
    scrub_decisions_and_rationale(&mut tx, user, &mut c).await?;
    // #99: the flag and the `erased` event are the LAST steps of the transaction, so a capability is told only after KubeClaw's
    // own erase has completed; a re-run (already erased) neither moves the flag nor enqueues again.
    if !already_erased {
        let at: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar(
            r#"UPDATE "user" SET erased_at = clock_timestamp() WHERE id = $1 AND erased_at IS NULL RETURNING erased_at"#,
        )
        .bind(user)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(at) = at {
            c.newly_erased = true;
            crate::lifecycle_outbox::enqueue_in_tx(&mut tx, user, "erased", at)
                .await
                .map_err(PrincipalEraseError::Db)?;
        }
    }
    // One audit row; the user's UUID only, never username or email. A no-op re-run writes none.
    // The pods to delete are not "something erased": a re-run still lists rows awaiting their pod's deletion, and stays audit-free.
    if c.erased_something() {
        c.audited = true;
        sqlx::query(
            "INSERT INTO authz_audit (principal, verb, resource, verdict, reason, via, created_at) \
             VALUES ($1, 'admin', $2, 'allow', $3, $4, now())",
        )
        .bind(actor.0)
        .bind(format!("user:{user}"))
        .bind(format!(
            "principal data erased: native_identity_scrubbed={} schedules_removed={} tasks_scrubbed={} tasks_cancelled={} \
             role_bindings_removed={} api_keys_removed={} link_codes_removed={} quota_buckets_removed={} group_memberships_removed={} conversation_members_removed={} access_grants_removed={} delegate_decisions_cleared={} usage_rows_removed={} egress_rows_removed={} rationale_scrubbed={}",
            c.native_identity_scrubbed, c.schedules_removed, c.tasks_scrubbed, c.tasks_cancelled,
            c.role_bindings_removed, c.api_keys_removed, c.link_codes_removed, c.quota_buckets_removed,
            c.group_memberships_removed, c.conversation_members_removed, c.access_grants_removed, c.delegate_decisions_cleared, c.usage_rows_removed, c.egress_rows_removed, c.rationale_scrubbed
        ))
        .bind(via)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(c)
}

/// The verified-sender column of the principal's messages; the rows stay, only the link to the principal goes. The rows keep a sender
/// that is no one in particular: the fixed [`crate::ERASED_NATIVE_IDENTITY`] replaces whatever adapter identity they carried, so the
/// speaker labels still tell an erased sender from the other participants.
async fn scrub_sender_principal(tx: &mut sqlx::PgConnection, user: uuid::Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE message SET sender_principal_id = NULL, native_identity = $2 WHERE sender_principal_id = $1")
        .bind(user)
        .bind(crate::ERASED_NATIVE_IDENTITY)
        .execute(tx)
        .await?;
    Ok(())
}

/// The last scrubs of an erase, with their counts: the delegate columns, the model rationale, then the egress rows (which take the ingest
/// write lock, so no later egress event can be attributed to the user).
async fn scrub_decisions_and_rationale(tx: &mut sqlx::PgConnection, user: uuid::Uuid, c: &mut PrincipalEraseCounts) -> Result<(), sqlx::Error> {
    c.delegate_decisions_cleared = clear_delegate_decisions(tx, user).await?;
    c.rationale_scrubbed = scrub_rationale(tx, user).await?;
    scrub_owner_subjects(tx, user).await?;
    scrub_sender_principal(tx, user).await?;
    c.egress_rows_removed += crate::egress::erase_principal(tx, user).await?;
    Ok(())
}

/// Migration 0103: the delegate's grant rows go with the erase, so the delegate and grant ids stored on the approvals they decided for
/// other users go too; those rows keep `resolution = 'delegate'`. Returns how many rows were cleared (a re-run counts 0).
async fn clear_delegate_decisions(tx: &mut sqlx::PgConnection, user: uuid::Uuid) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query("UPDATE approval_request SET decided_by_delegate = NULL, decided_grant_id = NULL WHERE decided_by_delegate = $1")
        .bind(user)
        .execute(&mut *tx)
        .await?
        .rows_affected())
}

/// The anonymous owner's channel-native id (`approval_request.owner_subject`, a phone number for Signal) on the principal's rows that left
/// `pending`. A pending row keeps it: a decision needs it (the erase leaves live pending requests to their owner, as it does for the
/// conversation's).
async fn scrub_owner_subjects(tx: &mut sqlx::PgConnection, user: uuid::Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE approval_request SET owner_subject = NULL WHERE principal = $1 AND owner_subject IS NOT NULL AND state <> 'pending'")
        .bind(user)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

/// docs/specs/2026-12-02-v2-governance-docs-tests.md 2: the model's free-text rationale can paraphrase the user; the audit facts stay.
/// Returns how many `approval_request` and `authz_audit` rows had one.
async fn scrub_rationale(tx: &mut sqlx::PgConnection, user: uuid::Uuid) -> Result<u64, sqlx::Error> {
    let approvals = sqlx::query("UPDATE approval_request SET rationale = NULL WHERE principal = $1 AND rationale IS NOT NULL")
        .bind(user)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    let audit = sqlx::query("UPDATE authz_audit SET rationale = NULL WHERE principal = $1 AND rationale IS NOT NULL")
        .bind(user)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    Ok(approvals + audit)
}

/// Lock order parent -> child: the parent-ended trigger (0120) locks a parent's children while it holds the parent, so the one UPDATE
/// that cancels the principal's running tasks must not take a child first and then wait for its parent. Locks them parents-first.
async fn lock_running_tasks_parents_first(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user: uuid::Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "SELECT id FROM task WHERE principal = $1 AND status = 'running' ORDER BY (parent_task_id IS NOT NULL), id FOR NO KEY UPDATE",
    )
    .bind(user)
    .fetch_all(&mut **tx)
    .await?;
    Ok(())
}

/// Deletes the principal's task groups; first of the task-row writes (lock order task_group -> task).
async fn delete_task_groups(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user: uuid::Uuid,
) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query("DELETE FROM task_group WHERE principal = $1")
        .bind(user)
        .execute(&mut **tx)
        .await?
        .rows_affected())
}
