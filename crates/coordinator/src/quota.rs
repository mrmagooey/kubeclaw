//! Token-bucket quota enforcement (architecture spec §4.4, M2a spec §7).
//!
//! Checked *alongside* `kubeclaw-policy`'s `authorize()`, not inside it: an
//! authz decision and a quota decision are orthogonal (spec §4.3 vs §4.4),
//! and only authz writes an audit row.
use kubeclaw_store::{PrincipalId, ANONYMOUS_PRINCIPAL};
use sqlx::{PgPool, Postgres, Transaction};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaKind {
    LlmTurn,
    ToolInvocation,
    ScheduleCreate,
    ScheduleFire,
}

impl QuotaKind {
    fn as_str(self) -> &'static str {
        match self {
            QuotaKind::LlmTurn => "llm_turn",
            QuotaKind::ToolInvocation => "tool_invocation",
            QuotaKind::ScheduleCreate => "schedule_create",
            QuotaKind::ScheduleFire => "schedule_fire",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum QuotaDecision {
    Allow,
    Exceeded {
        retry_after_secs: u64,
    },
    /// (fu-11, review follow-up) The anonymous-fail-closed carve-out below
    /// -- distinct from `Exceeded`, which always means "a real bucket ran
    /// dry, retry after this many seconds". This principal was never going
    /// to be allowed regardless of how long it waited (nothing has ever
    /// provisioned it a bucket), so there is no retry-after to report: a
    /// caller that rendered this as `Exceeded { retry_after_secs: u64::MAX
    /// }` (the previous shape) put a nonsense multi-billion-second wait on
    /// the wire instead of the real reason.
    AnonymousDenied,
}

/// The message every quota-consuming call site renders for
/// `QuotaDecision::AnonymousDenied` -- one shared string so a caller can
/// never accidentally invent a different (or numeric) wording for the same
/// case.
pub const ANONYMOUS_DENIED_MESSAGE: &str =
    "not permitted: this identity has no access on this channel";

/// Pure token-bucket refill math, isolated from the DB round trip so it has
/// its own fast unit test below. Capped at `capacity`: a bucket that has
/// sat idle for a long time does not accumulate an unbounded credit.
fn refill(tokens: f64, capacity: f64, refill_per_second: f64, elapsed_secs: f64) -> f64 {
    (tokens + elapsed_secs * refill_per_second).min(capacity)
}

fn retry_after_secs(deficit: f64, refill_per_second: f64) -> u64 {
    if refill_per_second <= 0.0 {
        return u64::MAX;
    }
    (deficit / refill_per_second).ceil() as u64
}

type BucketRow = (f64, f64, f64, f64); // (tokens, capacity, refill_per_second, elapsed_secs)

async fn load_and_lock_principal_bucket(
    tx: &mut Transaction<'_, Postgres>,
    principal: uuid::Uuid,
    kind: &str,
) -> anyhow::Result<Option<BucketRow>> {
    let row: Option<BucketRow> = sqlx::query_as(
        r#"SELECT tokens::float8, capacity::float8, refill_per_second::float8,
                  extract(epoch from (now() - updated_at))::float8
           FROM quota_bucket
           WHERE principal = $1 AND kind = $2 AND channel_instance_id IS NULL
           FOR UPDATE"#,
    )
    .bind(principal)
    .bind(kind)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row)
}

async fn load_and_lock_channel_bucket(
    tx: &mut Transaction<'_, Postgres>,
    channel_instance: &str,
    kind: &str,
) -> anyhow::Result<Option<BucketRow>> {
    let row: Option<BucketRow> = sqlx::query_as(
        r#"SELECT tokens::float8, capacity::float8, refill_per_second::float8,
                  extract(epoch from (now() - updated_at))::float8
           FROM quota_bucket
           WHERE channel_instance_id = $1 AND kind = $2 AND principal IS NULL
           FOR UPDATE"#,
    )
    .bind(channel_instance)
    .bind(kind)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row)
}

async fn consume_principal_bucket(
    tx: &mut Transaction<'_, Postgres>,
    principal: uuid::Uuid,
    kind: &str,
    new_tokens: f64,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE quota_bucket SET tokens = $1::float8::numeric, updated_at = now() \
         WHERE principal = $2 AND kind = $3 AND channel_instance_id IS NULL",
    )
    .bind(new_tokens)
    .bind(principal)
    .bind(kind)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn consume_channel_bucket(
    tx: &mut Transaction<'_, Postgres>,
    channel_instance: &str,
    kind: &str,
    new_tokens: f64,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE quota_bucket SET tokens = $1::float8::numeric, updated_at = now() \
         WHERE channel_instance_id = $2 AND kind = $3 AND principal IS NULL",
    )
    .bind(new_tokens)
    .bind(channel_instance)
    .bind(kind)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Checks and, if allowed, consumes one token from the principal's bucket
/// and (if `channel_instance` is given) the channel's own bucket for
/// `kind`, atomically: either both are consumed or neither is (architecture
/// spec §4.4 -- a spammy channel instance must not exhaust the whole
/// install's budget, independent of how well-funded any one principal on
/// it is).
///
/// ponytail: a `(principal|channel, kind)` pair with no bucket row at all is
/// treated as unrestricted, not as implicit zero-capacity deny. There is no
/// bucket-provisioning flow in M2a (no user-creation hook to attach it to),
/// so quota is opt-in per principal/channel rather than fail-closed by
/// default. Upgrade path: add bucket auto-provisioning at whatever creates
/// a `user`/`channel_instance` row, then flip the "missing row" behavior to
/// deny once every principal is guaranteed to have one.
///
/// EXCEPTION: `ANONYMOUS_PRINCIPAL` (spec §4.2). The "opt-in, unrestricted
/// by default" reasoning above holds for a named principal an operator
/// deliberately created -- an operator who wanted it quota-limited would
/// have provisioned a bucket. It does not hold for the single shared
/// identity representing every unauthenticated stranger on every channel:
/// nobody "opts in" a stranger, so a missing bucket there is not a
/// deliberate choice to leave it unrestricted, it is simply the fact that
/// nothing has ever provisioned one. Below, if the principal is anonymous
/// and NEITHER its principal bucket nor the channel bucket for this `kind`
/// exists, this fails closed rather than falling through to "unrestricted".
/// Named principals are completely unaffected -- see the two rows already
/// loaded below; this adds no extra query.
pub async fn check_and_consume(
    pool: &PgPool,
    principal: &PrincipalId,
    channel_instance: Option<&str>,
    kind: QuotaKind,
) -> anyhow::Result<QuotaDecision> {
    let kind_str = kind.as_str();
    let mut tx = pool.begin().await?;

    let principal_bucket = load_and_lock_principal_bucket(&mut tx, principal.0, kind_str).await?;
    let channel_bucket = match channel_instance {
        Some(ci) => load_and_lock_channel_bucket(&mut tx, ci, kind_str).await?,
        None => None,
    };

    if principal.0 == ANONYMOUS_PRINCIPAL && principal_bucket.is_none() && channel_bucket.is_none()
    {
        tx.rollback().await?;
        return Ok(QuotaDecision::AnonymousDenied);
    }

    let mut retry_after: Option<u64> = None;
    let mut principal_new = None;
    let mut channel_new = None;

    if let Some((tokens, capacity, refill_per_second, elapsed)) = principal_bucket {
        let new_tokens = refill(tokens, capacity, refill_per_second, elapsed);
        if new_tokens < 1.0 {
            let secs = retry_after_secs(1.0 - new_tokens, refill_per_second);
            retry_after = Some(retry_after.map_or(secs, |r| r.max(secs)));
        } else {
            principal_new = Some(new_tokens - 1.0);
        }
    }
    if let Some((tokens, capacity, refill_per_second, elapsed)) = channel_bucket {
        let new_tokens = refill(tokens, capacity, refill_per_second, elapsed);
        if new_tokens < 1.0 {
            let secs = retry_after_secs(1.0 - new_tokens, refill_per_second);
            retry_after = Some(retry_after.map_or(secs, |r| r.max(secs)));
        } else {
            channel_new = Some(new_tokens - 1.0);
        }
    }

    if let Some(secs) = retry_after {
        tx.rollback().await?;
        return Ok(QuotaDecision::Exceeded {
            retry_after_secs: secs,
        });
    }

    if let Some(nt) = principal_new {
        consume_principal_bucket(&mut tx, principal.0, kind_str, nt).await?;
    }
    if let Some(nt) = channel_new {
        consume_channel_bucket(
            &mut tx,
            channel_instance.expect("channel_new implies channel_instance was Some"),
            kind_str,
            nt,
        )
        .await?;
    }
    tx.commit().await?;
    Ok(QuotaDecision::Allow)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refill_accumulates_but_never_exceeds_capacity() {
        assert_eq!(refill(0.0, 10.0, 1.0, 3.0), 3.0);
        assert_eq!(
            refill(9.0, 10.0, 1.0, 5.0),
            10.0,
            "must cap at capacity, not accrue unbounded credit"
        );
    }

    #[test]
    fn zero_refill_rate_never_recovers_on_its_own() {
        assert_eq!(refill(0.0, 10.0, 0.0, 1_000_000.0), 0.0);
    }

    #[test]
    fn retry_after_is_the_ceiling_of_deficit_over_rate() {
        assert_eq!(retry_after_secs(0.5, 1.0), 1);
        assert_eq!(retry_after_secs(2.0, 1.0), 2);
        assert_eq!(
            retry_after_secs(1.0, 0.0),
            u64::MAX,
            "a bucket that never refills never has a finite retry-after"
        );
    }
}
