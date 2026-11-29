//! Hook notices (docs/specs/2026-10-30-v2-hook-notices.md): capability text queued for the conversation a hook ran for. This module
//! owns the SQL: enqueue (dedupe, the hourly rate limit under an advisory lock, the audit rows in the same transaction), the worker's
//! queries (`coordinator::hook_notice`) and erasure. Rows are never deleted on send (`sent_at` is set so the rate limit keeps
//! counting) and are pruned 24 hours after `created_at`.
use anyhow::Context;
use crate::Backlog;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

/// At most this many notices per (principal, capability) in a rolling hour (D9). Documented, not configurable.
pub const NOTICE_HOURLY_LIMIT: i64 = 20;
/// Rows older than this are pruned, sent or not (D12). Documented, not configurable.
pub const NOTICE_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 3600);
pub const REASON_QUEUED: &str = "notice_queued";
pub const REASON_RATE_LIMITED: &str = "notice_rate_limited";

/// Whether one more notice fits when `recent_in_hour` rows already exist for the (principal, capability).
pub fn rate_limit_allows(recent_in_hour: i64) -> bool {
    recent_in_hour < NOTICE_HOURLY_LIMIT
}

/// `turn:<turn_id>:<hook>:<cap>`: `<hook>` is the canonical slash spelling, so `on_tool_result` and `on_turn_post` from one
/// capability in one turn are distinct and each is capped at one.
pub fn turn_dedupe_key(turn_id: &str, hook: &str, capability: &str) -> String {
    format!("turn:{turn_id}:{hook}:{capability}")
}

/// `event:<task_event_id>:<cap>` for `on_task_complete`.
pub fn event_dedupe_key(event_id: Uuid, capability: &str) -> String {
    format!("event:{event_id}:{capability}")
}

/// One notice to queue. `text` is the sanitised capability text WITHOUT the `<cap>: ` prefix.
#[derive(Debug, Clone)]
pub struct NewNotice {
    pub principal: Uuid,
    pub capability: String,
    /// Canonical slash spelling (`kubeclaw/on_tool_result`, `kubeclaw/on_turn_post`, `kubeclaw/on_task_complete`).
    pub hook: String,
    pub channel_instance: String,
    pub conversation_ref: String,
    /// The originating turn id as the coordinator knows it, `None` for `on_task_complete`. The `turn_id` column stores it only when it
    /// parses as a UUID; the audit row keeps the raw string.
    pub turn_ref: Option<String>,
    pub text: String,
    pub dedupe_key: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Enqueued {
    /// A row was inserted and a `notice_queued` audit row written.
    Queued,
    /// The `dedupe_key` already existed: nothing inserted, nothing audited, nothing counted.
    Duplicate,
    /// The (principal, capability) already had 20 rows in the hour: nothing inserted, one `notice_rate_limited` audit row.
    RateLimited,
}

/// Queues a batch (the notices of one turn or one event) in ONE transaction, returning the outcomes in input order. Advisory locks
/// are taken per distinct (capability, principal) in sorted order (no lock-order cycle between concurrent batches); the count and the
/// insert then see each other's committed rows.
pub async fn enqueue(pool: &PgPool, notices: &[NewNotice]) -> anyhow::Result<Vec<Enqueued>> {
    if notices.is_empty() {
        return Ok(Vec::new());
    }
    let mut tx = pool.begin().await.context("hook_notice enqueue: begin")?;
    let mut locks: Vec<(&str, Uuid)> = notices.iter().map(|n| (n.capability.as_str(), n.principal)).collect();
    locks.sort();
    locks.dedup();
    for (capability, principal) in locks {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("hook_notice:{principal}:{capability}"))
            .execute(&mut *tx)
            .await
            .context("hook_notice enqueue: advisory lock")?;
    }
    let mut out = Vec::with_capacity(notices.len());
    for n in notices {
        out.push(enqueue_one(&mut *tx, n).await?);
    }
    tx.commit().await.context("hook_notice enqueue: commit")?;
    Ok(out)
}

async fn enqueue_one(conn: &mut PgConnection, n: &NewNotice) -> anyhow::Result<Enqueued> {
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM hook_notice WHERE dedupe_key = $1)")
        .bind(&n.dedupe_key)
        .fetch_one(&mut *conn)
        .await
        .context("hook_notice enqueue: dedupe check")?;
    if exists {
        return Ok(Enqueued::Duplicate);
    }
    let recent: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM hook_notice WHERE principal = $1 AND capability = $2 AND created_at > now() - interval '1 hour'",
    )
    .bind(n.principal)
    .bind(&n.capability)
    .fetch_one(&mut *conn)
    .await
    .context("hook_notice enqueue: rate count")?;
    if !rate_limit_allows(recent) {
        crate::audit::insert_notice_audit(
            &mut *conn,
            n.principal,
            &n.capability,
            REASON_RATE_LIMITED,
            n.turn_ref.as_deref(),
            &n.channel_instance,
        )
        .await
        .context("hook_notice enqueue: audit refusal")?;
        return Ok(Enqueued::RateLimited);
    }
    let turn_id = n.turn_ref.as_deref().and_then(|t| Uuid::parse_str(t).ok());
    let inserted = sqlx::query(
        "INSERT INTO hook_notice (principal, capability, hook, channel_instance, conversation_ref, turn_id, text, dedupe_key) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) ON CONFLICT (dedupe_key) DO NOTHING",
    )
    .bind(n.principal)
    .bind(&n.capability)
    .bind(&n.hook)
    .bind(&n.channel_instance)
    .bind(&n.conversation_ref)
    .bind(turn_id)
    .bind(&n.text)
    .bind(&n.dedupe_key)
    .execute(&mut *conn)
    .await
    .context("hook_notice enqueue: insert")?
    .rows_affected()
        == 1;
    if !inserted {
        return Ok(Enqueued::Duplicate);
    }
    crate::audit::insert_notice_audit(
        &mut *conn,
        n.principal,
        &n.capability,
        REASON_QUEUED,
        n.turn_ref.as_deref(),
        &n.channel_instance,
    )
    .await
    .context("hook_notice enqueue: audit queued")?;
    Ok(Enqueued::Queued)
}

/// A row the worker may send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DueNotice {
    pub id: Uuid,
    pub principal: Uuid,
    pub capability: String,
    pub channel_instance: String,
    pub conversation_ref: String,
    pub text: String,
}

type DueRow = (Uuid, Uuid, String, String, String, String);

impl From<DueRow> for DueNotice {
    fn from((id, principal, capability, channel_instance, conversation_ref, text): DueRow) -> Self {
        DueNotice { id, principal, capability, channel_instance, conversation_ref, text }
    }
}

const DUE_COLS: &str = "id, principal, capability, channel_instance, conversation_ref, text";

/// Deletes rows older than 24 hours by the DATABASE clock, sent or not. Returns how many.
pub async fn prune(pool: &PgPool) -> anyhow::Result<u64> {
    Ok(sqlx::query("DELETE FROM hook_notice WHERE created_at < now() - make_interval(secs => $1)")
        .bind(NOTICE_MAX_AGE.as_secs() as f64)
        .execute(pool)
        .await
        .context("hook_notice prune")?
        .rows_affected())
}

/// The channel instances that have at least one unsent row (the worker filters these by live session).
pub async fn pending_instances(pool: &PgPool) -> anyhow::Result<Vec<String>> {
    sqlx::query_scalar("SELECT DISTINCT channel_instance FROM hook_notice WHERE sent_at IS NULL ORDER BY 1")
        .fetch_all(pool)
        .await
        .context("hook_notice pending_instances")
}

/// Unsent rows of the `live` instances only, oldest first: an offline instance's backlog is never even selected, so it cannot crowd a
/// healthy one out of the batch.
pub async fn due_live(pool: &PgPool, live: &[String], limit: i64) -> anyhow::Result<Vec<DueNotice>> {
    let rows: Vec<DueRow> = sqlx::query_as(&format!(
        "SELECT {DUE_COLS} FROM hook_notice WHERE sent_at IS NULL AND channel_instance = ANY($1) ORDER BY created_at, id LIMIT $2"
    ))
    .bind(live)
    .bind(limit)
    .fetch_all(pool)
    .await
    .context("hook_notice due_live")?;
    Ok(rows.into_iter().map(DueNotice::from).collect())
}

/// Locks one unsent row for the caller's transaction. `None` when another transaction holds it (`SKIP LOCKED`), when it was already
/// sent, or when it is gone. The lock lasts until the caller commits or rolls back.
pub async fn claim(conn: &mut PgConnection, id: Uuid) -> anyhow::Result<Option<DueNotice>> {
    let row: Option<DueRow> = sqlx::query_as(&format!(
        "SELECT {DUE_COLS} FROM hook_notice WHERE id = $1 AND sent_at IS NULL FOR UPDATE SKIP LOCKED"
    ))
    .bind(id)
    .fetch_optional(conn)
    .await
    .context("hook_notice claim")?;
    Ok(row.map(DueNotice::from))
}

/// Sets `sent_at`; the row stays for the rate limit until it is pruned.
pub async fn mark_sent(conn: &mut PgConnection, id: Uuid) -> anyhow::Result<()> {
    sqlx::query("UPDATE hook_notice SET sent_at = now() WHERE id = $1")
        .bind(id)
        .execute(conn)
        .await
        .context("hook_notice mark_sent")?;
    Ok(())
}

/// Drops one row (channel, conversation or principal gone).
pub async fn delete(conn: &mut PgConnection, id: Uuid) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM hook_notice WHERE id = $1")
        .bind(id)
        .execute(conn)
        .await
        .context("hook_notice delete")?;
    Ok(())
}

/// Conversation erasure (spec 4.8): every row for `(channel_instance, conversation_ref)`.
pub async fn delete_for_conversation(
    conn: &mut PgConnection,
    channel_instance: &str,
    conversation_ref: &str,
) -> anyhow::Result<u64> {
    Ok(sqlx::query("DELETE FROM hook_notice WHERE channel_instance = $1 AND conversation_ref = $2")
        .bind(channel_instance)
        .bind(conversation_ref)
        .execute(conn)
        .await
        .context("hook_notice delete_for_conversation")?
        .rows_affected())
}

/// Principal erasure (spec 4.8): every row for `principal`.
pub async fn delete_for_principal(conn: &mut PgConnection, principal: Uuid) -> anyhow::Result<u64> {
    Ok(sqlx::query("DELETE FROM hook_notice WHERE principal = $1")
        .bind(principal)
        .execute(conn)
        .await
        .context("hook_notice delete_for_principal")?
        .rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_constants_are_the_specified_values() {
        assert_eq!((NOTICE_HOURLY_LIMIT, NOTICE_MAX_AGE.as_secs() as i64), (20, 86_400));
        assert_eq!((REASON_QUEUED, REASON_RATE_LIMITED), ("notice_queued", "notice_rate_limited"));
    }

    #[test]
    fn nineteen_in_the_hour_allows_twenty_refuses() {
        assert!(rate_limit_allows(0) && rate_limit_allows(19));
        assert!(!rate_limit_allows(20) && !rate_limit_allows(21));
    }

    #[test]
    fn dedupe_keys_have_the_documented_shapes_and_the_two_turn_hooks_differ() {
        let t = turn_dedupe_key("t-1", "kubeclaw/on_tool_result", "echo");
        assert_eq!(t, "turn:t-1:kubeclaw/on_tool_result:echo");
        assert_ne!(t, turn_dedupe_key("t-1", "kubeclaw/on_turn_post", "echo"));
        let e = Uuid::parse_str("6f1d2c3b-4a5d-4e52-8a3e-0b9a1f9e1c5e").unwrap();
        assert_eq!(event_dedupe_key(e, "notifier"), "event:6f1d2c3b-4a5d-4e52-8a3e-0b9a1f9e1c5e:notifier");
    }
}

/// Backlog gauges' read: pending = `sent_at IS NULL` (what `due_live`/`claim` select), oldest age from `created_at`. There is no
/// give-up state (an unsent row is retried until the 24 h prune deletes it), so `gave_up` is `None`. Served by `hook_notice_due_idx`.
pub async fn backlog(pool: &PgPool) -> anyhow::Result<Backlog> {
    let (pending, oldest): (i64, Option<f64>) = sqlx::query_as(
        "SELECT count(*), EXTRACT(EPOCH FROM now() - min(created_at))::float8 FROM hook_notice WHERE sent_at IS NULL",
    )
    .fetch_one(pool)
    .await?;
    Ok(Backlog { pending, oldest_age_secs: oldest, gave_up: None })
}
