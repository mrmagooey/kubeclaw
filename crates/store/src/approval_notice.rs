//! Parked approval notices (docs/specs/2026-11-25-v2-parked-approval-notices.md A1, A2, A4, A11): the outbox of channel text for
//! parked background approvals. This module owns the SQL of the outbox: the park-time insert, the resolution paths' bookkeeping, the
//! worker's queries, the prune and the erase deletes. The coordinator renders the `created` text; the `resolved` text is a fixed
//! template rendered here so every resolution path (all in this crate) can write it in its own transaction.
//!
//! LOCK ORDER. Resolvers (decide, expiry, task end, erase) lock task -> agent_run -> approval_request -> approval_notice. The worker
//! locks the `approval_request` row `FOR UPDATE SKIP LOCKED` FIRST, then its notice row, and holds both while it sends, so a resolver
//! waits for an in-flight send (bounded by the worker's timeout) instead of racing it. The request lock is what makes "delivered, then
//! exactly one `resolved`" or "never delivered" the only outcomes: the worker re-checks `pending` and `expires_at` under the lock and
//! sets `announced_at` in the same commit that deletes the notice, and a resolver reads `announced_at` under the same lock.
use anyhow::Context;
use crate::Backlog;
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

/// Undelivered `resolved` rows older than this are pruned (A2). Documented, not configurable.
pub const RESOLVED_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// How many queue heads `claim_next` examines per call (the ones behind a locked request are skipped).
const CLAIM_WINDOW: i64 = 50;

/// What a parked request carries into [`crate::agent_run::park_run`]: the `created` notice text (which contains the plaintext code),
/// the SHA-256 hex of that code and whether `/approve` may decide from the channel (the notice showed the full arguments, A5).
#[derive(Clone, PartialEq, Eq)]
pub struct ParkNotice {
    pub text: String,
    pub code_hash: String,
    pub channel_approve: bool,
}

/// Hand-written so the code (inside `text`) never reaches a log line.
impl std::fmt::Debug for ParkNotice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParkNotice")
            .field("text", &"<redacted>")
            .field("code_hash", &"<redacted>")
            .field("channel_approve", &self.channel_approve)
            .finish()
    }
}

/// Where a request was resolved, as the `resolved` notice says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    /// The owner decided through the API (the approval UI).
    ApprovalUi,
    /// A decision in the conversation. Resolutions through the channel write NO notice (the decider already got a reply), so the
    /// store never uses this; it exists so the template is complete for the renderer.
    Conversation,
    Operator,
    /// A delegate of the owner decided (docs/specs/2026-12-05-v2-delegated-access.md D10); the stored text never names the delegate (the notice may sit in a shared conversation and outlives the
    /// delegate's erasure); the owner learns who decided from `decided_by` on the approval object.
    Delegate,
    Expiry,
    TaskEnded,
}

impl Surface {
    fn phrase(self) -> &'static str {
        match self {
            Surface::ApprovalUi => "in the approval UI",
            Surface::Conversation => "in this conversation",
            Surface::Operator => "by an operator",
            Surface::Delegate => "by an approver",
            Surface::Expiry => "on expiry",
            Surface::TaskEnded => "because the task ended",
        }
    }
}

/// The input of the `resolved` template.
#[derive(Debug, Clone, Copy)]
pub struct ResolvedNotice<'a> {
    pub tool: &'a str,
    /// `approved`, `denied`, `expired` or `cancelled` (the request's `state`).
    pub outcome: &'a str,
    pub surface: Surface,
}

impl ResolvedNotice<'_> {
    /// `kubeclaw: The request to call `<tool>` was <outcome> (<surface>).` The SQL paths build the same text from the request row.
    pub fn render(&self) -> String {
        format!(
            "kubeclaw: The request to call `{}` was {} ({}).",
            self.tool,
            self.outcome,
            self.surface.phrase()
        )
    }
}

/// Inserts the `created` notice of a request that was just inserted in the caller's transaction.
pub(crate) async fn insert_created(
    conn: &mut PgConnection,
    approval_id: Uuid,
    n: &ParkNotice,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE approval_request SET channel_code_hash = $2, channel_approve = $3 WHERE id = $1",
    )
    .bind(approval_id)
    .bind(&n.code_hash)
    .bind(n.channel_approve)
    .execute(&mut *conn)
    .await
    .context("approval_notice: store the code hash")?;
    sqlx::query(
        "INSERT INTO approval_notice (approval_id, kind, principal, channel_instance, conversation_ref, text) \
         SELECT id, 'created', principal, channel_instance, conversation_ref, $2 FROM approval_request WHERE id = $1",
    )
    .bind(approval_id)
    .bind(&n.text)
    .execute(&mut *conn)
    .await
    .context("approval_notice: insert the created notice")?;
    Ok(())
}

/// The advisory-lock key text of one conversation: the instance is length-prefixed so `("a:b", "c")` and `("a", "b:c")` differ.
fn code_lock_key(instance: &str, conversation_ref: &str) -> String {
    format!(
        "approval_notice_code:{}:{instance}:{conversation_ref}",
        instance.len()
    )
}

/// True when another PENDING parked request of the same (instance, conversation) already has `code_hash` (A12: the caller regenerates).
/// Serialised per conversation with an advisory lock so two parks cannot both pass the check; only parks take this lock.
pub(crate) async fn code_collides(
    conn: &mut PgConnection,
    instance: &str,
    conversation_ref: &str,
    code_hash: &str,
) -> anyhow::Result<bool> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(code_lock_key(instance, conversation_ref))
        .execute(&mut *conn)
        .await
        .context("approval_notice: code lock")?;
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM approval_request WHERE parked AND state = 'pending' \
            AND channel_instance = $1 AND conversation_ref = $2 AND channel_code_hash = $3)",
    )
    .bind(instance)
    .bind(conversation_ref)
    .bind(code_hash)
    .fetch_one(&mut *conn)
    .await
    .context("approval_notice: code collision check")
}

/// The outbox bookkeeping of a resolution (A2), for requests the caller JUST moved out of `pending` in this transaction (it holds their
/// row locks, so `announced_at` cannot change under it). Set-based. Deletes each request's undelivered `created` notice (nobody saw the
/// prompt, so no follow-up) and, for the requests whose prompt WAS delivered (`announced_at` set), inserts one `resolved` notice from the
/// fixed template, unless `surface` is `None` (a channel resolution: the decider already got a reply). Idempotent per request
/// (`UNIQUE (approval_id, kind)`).
pub(crate) async fn settle_resolved(
    conn: &mut PgConnection,
    ids: &[Uuid],
    surface: Option<Surface>,
) -> anyhow::Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    // The code is only needed while the request is pending: drop the hash at rest on every path out of `pending`.
    sqlx::query("UPDATE approval_request SET channel_code_hash = NULL WHERE id = ANY($1)")
        .bind(ids)
        .execute(&mut *conn)
        .await
        .context("approval_notice: clear the code hash")?;
    sqlx::query("DELETE FROM approval_notice WHERE approval_id = ANY($1) AND kind = 'created'")
        .bind(ids)
        .execute(&mut *conn)
        .await
        .context("approval_notice: delete undelivered created notices")?;
    let Some(surface) = surface else {
        return Ok(());
    };
    sqlx::query(
        "INSERT INTO approval_notice (approval_id, kind, principal, channel_instance, conversation_ref, text) \
         SELECT id, 'resolved', principal, channel_instance, conversation_ref, \
                'kubeclaw: The request to call `' || tool || '` was ' || state || ' (' || \
                $2 || ').' \
         FROM approval_request WHERE id = ANY($1) AND announced_at IS NOT NULL \
         ON CONFLICT (approval_id, kind) DO NOTHING",
    )
    .bind(ids)
    .bind(surface.phrase())
    .execute(&mut *conn)
    .await
    .context("approval_notice: insert resolved notices")?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Created,
    Resolved,
}

/// A claimed notice. `Debug` redacts the text: a `created` notice carries the code.
#[derive(Clone, PartialEq, Eq)]
pub struct Notice {
    pub id: i64,
    pub approval_id: Uuid,
    pub kind: Kind,
    pub principal: Uuid,
    pub channel_instance: String,
    pub conversation_ref: String,
    pub text: String,
}

impl std::fmt::Debug for Notice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Notice")
            .field("id", &self.id)
            .field("approval_id", &self.approval_id)
            .field("kind", &self.kind)
            .field("channel_instance", &self.channel_instance)
            .field("text", &"<redacted>")
            .finish()
    }
}

type NoticeRow = (i64, Uuid, String, Uuid, String, String, String);

fn notice_of(
    (id, approval_id, kind, principal, channel_instance, conversation_ref, text): NoticeRow,
) -> Notice {
    Notice {
        id,
        approval_id,
        kind: if kind == "created" {
            Kind::Created
        } else {
            Kind::Resolved
        },
        principal,
        channel_instance,
        conversation_ref,
        text,
    }
}

/// The channel instances with a queued notice (the worker intersects them with its live sessions).
pub async fn pending_instances(pool: &PgPool) -> anyhow::Result<Vec<String>> {
    sqlx::query_scalar("SELECT DISTINCT channel_instance FROM approval_notice ORDER BY 1")
        .fetch_all(pool)
        .await
        .context("approval_notice pending_instances")
}

/// Claims the oldest deliverable notice of `instances_with_session`, inside the caller's transaction. Lock order (module comment): the
/// candidate heads are read without a lock, then for each in order the `approval_request` row is locked `FOR UPDATE SKIP LOCKED` FIRST
/// (a request a resolver holds is skipped), then the notice row. For a `created` notice the request must still be `pending` and unexpired
/// under that lock, else the notice is left for its resolver or the expiry sweep to delete. Both locks last until the caller commits
/// ([`commit_delivered`]) or rolls back; the caller bounds the send itself.
pub async fn claim_next(
    conn: &mut PgConnection,
    instances_with_session: &[String],
) -> anyhow::Result<Option<Notice>> {
    // Heads exclude `created` notices whose request is no longer deliverable (not pending, or expired): the sweep resolves and deletes
    // them later, and they must not starve live notices out of the window.
    let heads: Vec<(i64, Uuid, String)> = sqlx::query_as(
        "SELECT n.id, n.approval_id, n.kind FROM approval_notice n JOIN approval_request r ON r.id = n.approval_id \
         WHERE n.channel_instance = ANY($1) \
           AND (n.kind <> 'created' OR (r.state = 'pending' AND r.expires_at > now())) \
         ORDER BY n.created_at, n.id LIMIT $2",
    )
    .bind(instances_with_session)
    .bind(CLAIM_WINDOW)
    .fetch_all(&mut *conn)
    .await
    .context("approval_notice claim: heads")?;
    for (id, approval_id, kind) in heads {
        if kind == "created" {
            // The request lock first, with the liveness predicate IN the lock query so a non-qualifying row is never locked. A row a
            // resolver or another worker holds yields nothing and is skipped.
            let locked: Option<Uuid> = sqlx::query_scalar(
                "SELECT id FROM approval_request WHERE id = $1 AND state = 'pending' AND expires_at > now() FOR UPDATE SKIP LOCKED",
            )
            .bind(approval_id)
            .fetch_optional(&mut *conn)
            .await
            .context("approval_notice claim: lock the request")?;
            if locked.is_none() {
                continue;
            }
        }
        // A `resolved` notice needs no request lock: its notice row lock is enough.
        let row: Option<NoticeRow> = sqlx::query_as(
            "SELECT id, approval_id, kind, principal, channel_instance, conversation_ref, text FROM approval_notice WHERE id = $1 FOR UPDATE SKIP LOCKED",
        )
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
        .context("approval_notice claim: lock the notice")?;
        if let Some(row) = row {
            return Ok(Some(notice_of(row)));
        }
        // Gone or held: any request lock taken above is a qualifying (pending, unexpired) request, the same lock a delivery would take.
    }
    Ok(None)
}

/// The delivery commit: deletes the notice and, for `created`, sets the request's `announced_at`, in ONE commit that also releases the
/// locks [`claim_next`] took.
pub async fn commit_delivered(
    mut tx: Transaction<'_, Postgres>,
    notice: &Notice,
) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM approval_notice WHERE id = $1")
        .bind(notice.id)
        .execute(&mut *tx)
        .await
        .context("approval_notice delivered: delete")?;
    if notice.kind == Kind::Created {
        sqlx::query("UPDATE approval_request SET announced_at = now() WHERE id = $1")
            .bind(notice.approval_id)
            .execute(&mut *tx)
            .await
            .context("approval_notice delivered: announce")?;
    }
    tx.commit()
        .await
        .context("approval_notice delivered: commit")
}

/// Drops one undeliverable notice (channel instance or conversation gone, A9) inside the claim's transaction.
pub async fn delete(conn: &mut PgConnection, id: i64) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM approval_notice WHERE id = $1")
        .bind(id)
        .execute(conn)
        .await
        .context("approval_notice delete")?;
    Ok(())
}

/// Deletes undelivered `resolved` rows older than 24 hours by the database clock, and `created` rows whose request is no longer pending
/// (left by an older binary after a rollback). Returns how many.
pub async fn prune(pool: &PgPool) -> anyhow::Result<u64> {
    Ok(sqlx::query(
        "DELETE FROM approval_notice n WHERE (n.kind = 'resolved' AND n.created_at < now() - make_interval(secs => $1)) \
         OR (n.kind = 'created' AND NOT EXISTS (SELECT 1 FROM approval_request r WHERE r.id = n.approval_id AND r.state = 'pending'))",
    )
        .bind(RESOLVED_MAX_AGE.as_secs() as f64)
        .execute(pool)
        .await
        .context("approval_notice prune")?
        .rows_affected())
}

/// Conversation erasure (A11): every notice of `(channel_instance, conversation_ref)`, never a `resolved` row in exchange.
pub async fn delete_for_conversation(
    conn: &mut PgConnection,
    channel_instance: &str,
    conversation_ref: &str,
) -> anyhow::Result<u64> {
    Ok(sqlx::query(
        "DELETE FROM approval_notice WHERE channel_instance = $1 AND conversation_ref = $2",
    )
    .bind(channel_instance)
    .bind(conversation_ref)
    .execute(conn)
    .await
    .context("approval_notice delete_for_conversation")?
    .rows_affected())
}

/// Principal erasure (A11): every notice of `principal`.
pub async fn delete_for_principal(conn: &mut PgConnection, principal: Uuid) -> anyhow::Result<u64> {
    Ok(
        sqlx::query("DELETE FROM approval_notice WHERE principal = $1")
            .bind(principal)
            .execute(conn)
            .await
            .context("approval_notice delete_for_principal")?
            .rows_affected(),
    )
}

/// A pending, unexpired parked request found by its code (A5).
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct CodeMatch {
    pub id: Uuid,
    pub arguments_sha256: String,
    pub channel_approve: bool,
    /// Whether the match is a parked request (decided with `decide_parked`) rather than a live one (`decide_live`).
    pub parked: bool,
}

/// The first (oldest) pending, unexpired parked request whose `channel_code_hash` is `code_hash`, in exactly this instance and
/// conversation and owned by exactly this principal. The hash is never logged by this function.
pub async fn find_parked_by_code(
    pool: &PgPool,
    code_hash: &str,
    channel_instance: &str,
    conversation_ref: &str,
    principal: Uuid,
) -> anyhow::Result<Option<CodeMatch>> {
    sqlx::query_as(
        "SELECT id, arguments_sha256, channel_approve, parked FROM approval_request \
         WHERE parked AND state = 'pending' AND expires_at > now() AND channel_code_hash = $1 \
           AND channel_instance = $2 AND conversation_ref = $3 AND principal = $4 \
         ORDER BY created_at, id LIMIT 1",
    )
    .bind(code_hash)
    .bind(channel_instance)
    .bind(conversation_ref)
    .bind(principal)
    .fetch_optional(pool)
    .await
    .context("approval_notice find_parked_by_code")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_resolved_template_has_the_specified_shape() {
        let n = |outcome, surface| {
            ResolvedNotice {
                tool: "mail__send",
                outcome,
                surface,
            }
            .render()
        };
        assert_eq!(
            n("approved", Surface::ApprovalUi),
            "kubeclaw: The request to call `mail__send` was approved (in the approval UI)."
        );
        assert_eq!(
            n("denied", Surface::Operator),
            "kubeclaw: The request to call `mail__send` was denied (by an operator)."
        );
        assert_eq!(
            n("expired", Surface::Expiry),
            "kubeclaw: The request to call `mail__send` was expired (on expiry)."
        );
        assert_eq!(
            n("cancelled", Surface::TaskEnded),
            "kubeclaw: The request to call `mail__send` was cancelled (because the task ended)."
        );
        assert!(n("approved", Surface::Conversation).ends_with("(in this conversation)."));
        assert_eq!(
            n("approved", Surface::Delegate),
            "kubeclaw: The request to call `mail__send` was approved (by an approver)."
        );
    }

    #[test]
    fn the_code_lock_key_cannot_collide_across_instance_conversation_pairs() {
        assert_ne!(code_lock_key("a:b", "c"), code_lock_key("a", "b:c"));
        assert_ne!(code_lock_key("a", "1:b"), code_lock_key("a:1", "b"));
    }

    #[test]
    fn debug_never_prints_the_code() {
        let p = ParkNotice {
            text: "code ABC123".into(),
            code_hash: "ff".into(),
            channel_approve: false,
        };
        assert!(!format!("{p:?}").contains("ABC123"));
    }
}

/// Backlog gauges' read. A delivered notice is DELETED by `commit_delivered`, so a row present is undelivered, but only one `claim_next`
/// could take counts: the same eligibility predicate (a `created` notice needs its request pending and unexpired), without any
/// lease/backoff/due condition. Oldest age from `created_at`. No give-up state (`gave_up` is `None`): `resolved` rows are pruned by age, `created` rows when their request is no
/// longer pending. Rows are bounded by those prunes, so the unindexed scan is small.
pub async fn backlog(pool: &PgPool) -> anyhow::Result<Backlog> {
    let (pending, oldest): (i64, Option<f64>) = sqlx::query_as(
        "SELECT count(*), EXTRACT(EPOCH FROM now() - min(n.created_at))::float8 \
         FROM approval_notice n JOIN approval_request r ON r.id = n.approval_id \
         WHERE (n.kind <> 'created' OR (r.state = 'pending' AND r.expires_at > now()))",
    )
    .fetch_one(pool)
    .await?;
    Ok(Backlog { pending, oldest_age_secs: oldest, gave_up: None })
}
