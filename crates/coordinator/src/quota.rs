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
    LlmCall,
    EmbeddingCall,
    TaskCreate,
    AttachmentFetch,
    AgentRun,
}

impl QuotaKind {
    /// Kinds charged to the channel instance as well as the principal (turn mode): the
    /// gateway's model-spend kinds. The turn/tool/schedule kinds charge the principal only.
    pub fn charges_channel(self) -> bool {
        matches!(self, QuotaKind::LlmCall | QuotaKind::EmbeddingCall)
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            QuotaKind::LlmTurn => "llm_turn",
            QuotaKind::ToolInvocation => "tool_invocation",
            QuotaKind::ScheduleCreate => "schedule_create",
            QuotaKind::ScheduleFire => "schedule_fire",
            QuotaKind::LlmCall => "llm_call",
            QuotaKind::EmbeddingCall => "embedding_call",
            QuotaKind::TaskCreate => "task_create",
            QuotaKind::AttachmentFetch => "attachment_fetch",
            QuotaKind::AgentRun => "agent_run",
        }
    }

    /// The admin surface's own reverse of `as_str` (S3-T1, quota
    /// administration): every string `quota_bucket.kind`'s CHECK constraint
    /// accepts (`0007_quota_kind_schedule.sql`, widened by
    /// `0025_workload_gateway.sql` and `0028_gateway_embeddings.sql` and `0029_background_tasks.sql` and `0057_quota_kind_attachment_fetch.sql` and `0072_agent.sql`), so an operator can
    /// provision a bucket for any of the five kinds this process actually
    /// consumes (`turn/mod.rs`, `schedule/mod.rs`), not just the two named
    /// in the original M2a spec text. `None` for anything else -- the admin
    /// route maps that to 400, never silently falling back to a default
    /// kind.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "llm_turn" => Some(QuotaKind::LlmTurn),
            "tool_invocation" => Some(QuotaKind::ToolInvocation),
            "schedule_create" => Some(QuotaKind::ScheduleCreate),
            "schedule_fire" => Some(QuotaKind::ScheduleFire),
            "llm_call" => Some(QuotaKind::LlmCall),
            "embedding_call" => Some(QuotaKind::EmbeddingCall),
            "task_create" => Some(QuotaKind::TaskCreate),
            "attachment_fetch" => Some(QuotaKind::AttachmentFetch),
            "agent_run" => Some(QuotaKind::AgentRun),
            _ => None,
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
    evaluate(pool, principal, channel_instance, kind, true).await
}

/// The decision `check_and_consume` WOULD make, without consuming anything (G5b delivery defers on
/// `Exceeded` before it sends a single byte to the channel). A failed read is an `Err`, never `Allow`.
/// Not atomic with a later consume: the turn's own `llm_turn` check still decides (spec risk 187).
pub async fn would_allow(
    pool: &PgPool,
    principal: &PrincipalId,
    channel_instance: Option<&str>,
    kind: QuotaKind,
) -> anyhow::Result<QuotaDecision> {
    evaluate(pool, principal, channel_instance, kind, false).await
}

async fn evaluate(
    pool: &PgPool,
    principal: &PrincipalId,
    channel_instance: Option<&str>,
    kind: QuotaKind,
    consume: bool,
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

    if !consume {
        // A peek (`would_allow`): the decision is made, nothing is written.
        tx.rollback().await?;
        return Ok(QuotaDecision::Allow);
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

/// Which row shape a `quota_bucket` admin call targets (S3-T1): the
/// principal-keyed half or the channel-keyed half of the same table (this
/// file's own doc comment on `check_and_consume` explains why both exist).
/// Owns its data (rather than borrowing, `check_and_consume`'s style)
/// because every admin call site builds this from a request body it does
/// not otherwise keep alive.
#[derive(Debug, Clone)]
pub enum BucketSubject {
    Principal(uuid::Uuid),
    Channel(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PutBucketOutcome {
    Created,
    Updated,
}

/// Insert-if-absent for a principal's bucket: creates it full with the given
/// values, and NEVER touches an existing row (operator-tuned values survive).
/// Race-safe on its own (`ON CONFLICT DO NOTHING` against the partial unique
/// index). Returns whether a row was inserted.
pub async fn ensure_principal_bucket(
    pool: &PgPool,
    principal: uuid::Uuid,
    kind: QuotaKind,
    capacity: f64,
    refill_per_second: f64,
) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) \
         VALUES ($1, $2, $3::float8::numeric, $3::float8::numeric, $4::float8::numeric) \
         ON CONFLICT DO NOTHING",
    )
    .bind(principal)
    .bind(kind.as_str())
    .bind(capacity)
    .bind(refill_per_second)
    .execute(pool)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// Upserts a bucket (S3-T1, PROJECT-STATE risk 50): on insert, `tokens`
/// starts at `capacity` (a freshly provisioned bucket is full, not empty);
/// on update, existing `tokens` is clamped to `min(tokens, capacity)` so
/// shrinking `capacity` below the current balance cannot leave a bucket
/// holding more tokens than it can ever hold again.
///
/// Locked on `quota_bucket:<subject>:<kind>` (same create/update-race
/// reason `put_channel_instance`'s advisory lock exists,
/// `crates/store/src/registry.rs`) BEFORE the `SELECT ... FOR UPDATE`
/// below: `SELECT ... FOR UPDATE` only locks a row it finds, so for a
/// brand-new `(subject, kind)` it locks nothing at all, and two concurrent
/// creates would both see no row, both `INSERT`, and the loser would hit
/// the partial unique index as a raw, unmapped 500 instead of upserting.
/// The advisory lock is keyed BEFORE any row exists, so it closes that gap;
/// once a row exists, the lock plus `FOR UPDATE` together are what make a
/// concurrent `check_and_consume` on the same row either fully precede or
/// fully follow this write, never interleave with it.
pub async fn put_bucket(
    pool: &PgPool,
    subject: &BucketSubject,
    kind: QuotaKind,
    capacity: f64,
    refill_per_second: f64,
) -> anyhow::Result<PutBucketOutcome> {
    let kind_str = kind.as_str();
    let mut tx = pool.begin().await?;
    let lock_key = match subject {
        BucketSubject::Principal(principal) => {
            format!("quota_bucket:principal:{principal}:{kind_str}")
        }
        BucketSubject::Channel(channel_instance) => {
            format!("quota_bucket:channel:{channel_instance}:{kind_str}")
        }
    };
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(lock_key)
        .execute(&mut *tx)
        .await?;
    let outcome = match subject {
        BucketSubject::Principal(principal) => {
            let existing: Option<f64> = sqlx::query_scalar(
                "SELECT tokens::float8 FROM quota_bucket \
                 WHERE principal = $1 AND kind = $2 AND channel_instance_id IS NULL FOR UPDATE",
            )
            .bind(principal)
            .bind(kind_str)
            .fetch_optional(&mut *tx)
            .await?;
            match existing {
                Some(tokens) => {
                    sqlx::query(
                        "UPDATE quota_bucket SET capacity = $1::float8::numeric, \
                         refill_per_second = $2::float8::numeric, \
                         tokens = $3::float8::numeric, updated_at = now() \
                         WHERE principal = $4 AND kind = $5 AND channel_instance_id IS NULL",
                    )
                    .bind(capacity)
                    .bind(refill_per_second)
                    .bind(tokens.min(capacity))
                    .bind(principal)
                    .bind(kind_str)
                    .execute(&mut *tx)
                    .await?;
                    PutBucketOutcome::Updated
                }
                None => {
                    sqlx::query(
                        "INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) \
                         VALUES ($1, $2, $3::float8::numeric, $4::float8::numeric, $5::float8::numeric)",
                    )
                    .bind(principal)
                    .bind(kind_str)
                    .bind(capacity)
                    .bind(capacity)
                    .bind(refill_per_second)
                    .execute(&mut *tx)
                    .await?;
                    PutBucketOutcome::Created
                }
            }
        }
        BucketSubject::Channel(channel_instance) => {
            let existing: Option<f64> = sqlx::query_scalar(
                "SELECT tokens::float8 FROM quota_bucket \
                 WHERE channel_instance_id = $1 AND kind = $2 AND principal IS NULL FOR UPDATE",
            )
            .bind(channel_instance)
            .bind(kind_str)
            .fetch_optional(&mut *tx)
            .await?;
            match existing {
                Some(tokens) => {
                    sqlx::query(
                        "UPDATE quota_bucket SET capacity = $1::float8::numeric, \
                         refill_per_second = $2::float8::numeric, \
                         tokens = $3::float8::numeric, updated_at = now() \
                         WHERE channel_instance_id = $4 AND kind = $5 AND principal IS NULL",
                    )
                    .bind(capacity)
                    .bind(refill_per_second)
                    .bind(tokens.min(capacity))
                    .bind(channel_instance)
                    .bind(kind_str)
                    .execute(&mut *tx)
                    .await?;
                    PutBucketOutcome::Updated
                }
                None => {
                    sqlx::query(
                        "INSERT INTO quota_bucket (channel_instance_id, kind, tokens, capacity, refill_per_second) \
                         VALUES ($1, $2, $3::float8::numeric, $4::float8::numeric, $5::float8::numeric)",
                    )
                    .bind(channel_instance)
                    .bind(kind_str)
                    .bind(capacity)
                    .bind(capacity)
                    .bind(refill_per_second)
                    .execute(&mut *tx)
                    .await?;
                    PutBucketOutcome::Created
                }
            }
        }
    };
    tx.commit().await?;
    Ok(outcome)
}

/// Deletes a bucket. `true` iff a row was actually removed. (S3-T1's own
/// doc comment on the admin route explains the two very different real-world
/// effects this has depending on the subject: unrestricted for a named
/// principal, denied for the anonymous one.)
pub async fn delete_bucket(
    pool: &PgPool,
    subject: &BucketSubject,
    kind: QuotaKind,
) -> anyhow::Result<bool> {
    let kind_str = kind.as_str();
    let rows_affected = match subject {
        BucketSubject::Principal(principal) => sqlx::query(
            "DELETE FROM quota_bucket \
                 WHERE principal = $1 AND kind = $2 AND channel_instance_id IS NULL",
        )
        .bind(principal)
        .bind(kind_str)
        .execute(pool)
        .await?
        .rows_affected(),
        BucketSubject::Channel(channel_instance) => sqlx::query(
            "DELETE FROM quota_bucket \
                 WHERE channel_instance_id = $1 AND kind = $2 AND principal IS NULL",
        )
        .bind(channel_instance)
        .bind(kind_str)
        .execute(pool)
        .await?
        .rows_affected(),
    };
    Ok(rows_affected > 0)
}

/// One row of `GET /admin/quota` (S3-T1). `principal_username` is a LEFT
/// JOIN against `"user"` done in `list_buckets` below purely so the admin
/// route can render a human-readable subject instead of a bare UUID -- it
/// is `None` for a channel-keyed row (whose own `channel_instance_id` is the
/// human-readable id already).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct QuotaBucketRow {
    pub principal_username: Option<String>,
    pub channel_instance_id: Option<String>,
    pub kind: String,
    pub tokens: f64,
    pub capacity: f64,
    pub refill_per_second: f64,
}

/// Every bucket, principal- and channel-keyed alike, ordered for a stable
/// listing (kind, then subject).
pub async fn list_buckets(pool: &PgPool) -> anyhow::Result<Vec<QuotaBucketRow>> {
    let rows = sqlx::query_as(
        r#"SELECT u.username AS principal_username, qb.channel_instance_id,
                  qb.kind, qb.tokens::float8, qb.capacity::float8,
                  qb.refill_per_second::float8
           FROM quota_bucket qb
           LEFT JOIN "user" u ON u.id = qb.principal
           ORDER BY qb.kind, u.username NULLS LAST, qb.channel_instance_id NULLS LAST"#,
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_create_round_trips_and_is_charged_to_the_principal_only() {
        assert_eq!(QuotaKind::TaskCreate.as_str(), "task_create");
        assert_eq!(QuotaKind::parse("task_create"), Some(QuotaKind::TaskCreate));
        assert!(!QuotaKind::TaskCreate.charges_channel());
    }

    #[test]
    fn llm_call_round_trips_through_as_str_and_parse() {
        assert_eq!(QuotaKind::LlmCall.as_str(), "llm_call");
        assert_eq!(QuotaKind::parse("llm_call"), Some(QuotaKind::LlmCall));
        // positive control: the pre-existing kinds still round-trip
        assert_eq!(QuotaKind::parse("llm_turn"), Some(QuotaKind::LlmTurn));
        assert_eq!(QuotaKind::parse("nope"), None);
    }

    #[test]
    fn attachment_fetch_round_trips_and_charges_the_principal_only() {
        assert_eq!(QuotaKind::AttachmentFetch.as_str(), "attachment_fetch");
        assert_eq!(QuotaKind::parse("attachment_fetch"), Some(QuotaKind::AttachmentFetch));
        assert!(!QuotaKind::AttachmentFetch.charges_channel());
    }

    #[test]
    fn agent_run_round_trips_and_charges_the_principal_only() {
        assert_eq!(QuotaKind::AgentRun.as_str(), "agent_run");
        assert_eq!(QuotaKind::parse("agent_run"), Some(QuotaKind::AgentRun));
        assert!(!QuotaKind::AgentRun.charges_channel());
    }

    #[test]
    fn quota_kind_parse_round_trips_every_variant_and_rejects_unknown_strings() {
        // Positive control: every variant's as_str parses back to itself.
        for kind in [
            QuotaKind::LlmTurn,
            QuotaKind::ToolInvocation,
            QuotaKind::ScheduleCreate,
            QuotaKind::ScheduleFire,
            QuotaKind::LlmCall,
            QuotaKind::EmbeddingCall,
            QuotaKind::AttachmentFetch,
            QuotaKind::AgentRun,
        ] {
            assert_eq!(QuotaKind::parse(kind.as_str()), Some(kind));
        }
        // Mutation that must make this fail: return `Some` unconditionally
        // instead of matching against the known set.
        assert_eq!(QuotaKind::parse("not_a_real_kind"), None);
        assert_eq!(QuotaKind::parse(""), None);
    }

    #[test]
    fn embedding_call_round_trips_and_is_charged_to_the_channel_like_llm_call() {
        assert_eq!(QuotaKind::EmbeddingCall.as_str(), "embedding_call");
        assert_eq!(
            QuotaKind::parse("embedding_call"),
            Some(QuotaKind::EmbeddingCall)
        );
        for (kind, charges) in [
            (QuotaKind::LlmTurn, false),
            (QuotaKind::ToolInvocation, false),
            (QuotaKind::ScheduleCreate, false),
            (QuotaKind::ScheduleFire, false),
            (QuotaKind::LlmCall, true),
            (QuotaKind::EmbeddingCall, true),
        ] {
            assert_eq!(kind.charges_channel(), charges, "{kind:?}");
        }
    }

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
