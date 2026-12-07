//! Token-bucket quota enforcement (architecture spec §4.4, M2a spec §7).
//!
//! Checked *alongside* `kubeclaw-policy`'s `authorize()`, not inside it: an
//! authz decision and a quota decision are orthogonal (spec §4.3 vs §4.4),
//! and only authz writes an audit row.
use kubeclaw_store::{PrincipalId, ANONYMOUS_PRINCIPAL};
use kubeclaw_store::quota::{BucketRow, BucketWrites};
pub use kubeclaw_store::quota::{BucketSubject, PutBucketOutcome, QuotaBucketRow};
use sqlx::PgPool;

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
    /// Every variant (a unit test ties it to an exhaustive `match`, so a new variant cannot be forgotten).
    pub const ALL: &'static [Self] = &[Self::LlmTurn, Self::ToolInvocation, Self::ScheduleCreate, Self::ScheduleFire, Self::LlmCall, Self::EmbeddingCall, Self::TaskCreate, Self::AttachmentFetch, Self::AgentRun];

    /// Kinds the GATEWAY path charges to the channel instance's bucket as well as the principal's: its model-spend kinds. Only the gateway
    /// consults this; a turn-mode `check_and_consume` charges whatever channel it is handed, whatever the kind (the turn, tool,
    /// schedule, `task_create` and `agent_run` calls of the turn and API paths pass their channel instance).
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

/// The refusal text of an exhausted bucket of `kind`: the one wording every call site renders, and the one [`retry_after_hint`] reads
/// back (the admin REST surface turns it into the `Retry-After` header).
pub fn exceeded_message(kind: &str, retry_after_secs: u64) -> String {
    format!("quota exceeded for {kind}; retry after {retry_after_secs}s")
}

/// The longest `Retry-After` the REST surface sends for a quota (a bucket that never refills reports `u64::MAX`).
const MAX_RETRY_AFTER_SECS: u64 = 86_400;

/// The seconds of a text made by [`exceeded_message`], clamped to `1..=86400`; `None` for any other text.
pub fn retry_after_hint(text: &str) -> Option<u32> {
    let rest = text.split("; retry after ").nth(1)?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if !rest[digits.len()..].starts_with('s') {
        return None;
    }
    let secs: u64 = digits.parse().ok()?;
    Some(secs.clamp(1, MAX_RETRY_AFTER_SECS) as u32)
}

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
    kubeclaw_store::quota::check_and_consume(
        pool,
        principal.0,
        channel_instance,
        kind.as_str(),
        |principal_bucket, channel_bucket| decide(principal, principal_bucket, channel_bucket, consume),
    )
    .await
}

/// The decision over the two locked rows, and the writes it implies (`None`: roll back, write nothing).
fn decide(
    principal: &PrincipalId,
    principal_bucket: Option<BucketRow>,
    channel_bucket: Option<BucketRow>,
    consume: bool,
) -> (QuotaDecision, Option<BucketWrites>) {
    if principal.0 == ANONYMOUS_PRINCIPAL && principal_bucket.is_none() && channel_bucket.is_none()
    {
        return (QuotaDecision::AnonymousDenied, None);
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
        return (
            QuotaDecision::Exceeded {
                retry_after_secs: secs,
            },
            None,
        );
    }

    if !consume {
        // A peek (`would_allow`): the decision is made, nothing is written.
        return (QuotaDecision::Allow, None);
    }

    (
        QuotaDecision::Allow,
        Some(BucketWrites {
            principal: principal_new,
            channel: channel_new,
        }),
    )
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
    kubeclaw_store::quota::ensure_principal_bucket(pool, principal, kind.as_str(), capacity, refill_per_second)
        .await
}

/// Upserts a bucket (S3-T1, PROJECT-STATE risk 50): on insert, `tokens`
/// starts at `capacity` (a freshly provisioned bucket is full, not empty);
/// on update, existing `tokens` is clamped to `min(tokens, capacity)` so
/// shrinking `capacity` below the current balance cannot leave a bucket
/// holding more tokens than it can ever hold again.
///
/// The advisory-lock and row-lock protocol lives with the SQL: see `kubeclaw_store::quota::put_bucket`.
pub async fn put_bucket(
    pool: &PgPool,
    subject: &BucketSubject,
    kind: QuotaKind,
    capacity: f64,
    refill_per_second: f64,
) -> anyhow::Result<PutBucketOutcome> {
    kubeclaw_store::quota::put_bucket(pool, subject, kind.as_str(), capacity, refill_per_second).await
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
    kubeclaw_store::quota::delete_bucket(pool, subject, kind.as_str()).await
}

/// Every bucket, principal- and channel-keyed alike, ordered for a stable
/// listing (kind, then subject).
pub async fn list_buckets(pool: &PgPool) -> anyhow::Result<Vec<QuotaBucketRow>> {
    kubeclaw_store::quota::list_buckets(pool).await
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_exceeded_message_round_trips_its_retry_after() {
        assert_eq!(retry_after_hint(&exceeded_message("agent_run", 37)), Some(37));
        assert_eq!(retry_after_hint(&exceeded_message("task_create", 0)), Some(1));
        assert_eq!(retry_after_hint(&exceeded_message("agent_run", u64::MAX)), Some(86_400));
        assert_eq!(retry_after_hint("not permitted: this identity has no access on this channel"), None);
        assert_eq!(retry_after_hint("quota exceeded; retry after soon"), None);
    }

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
    fn agent_run_round_trips_and_is_not_a_gateway_channel_kind() {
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

#[cfg(test)]
mod all_lists_quotakind {
    use super::*;

    /// Exhaustive on purpose: a new variant stops this compiling until `QuotaKind::ALL` (and so the OpenAPI enum) is updated.
    fn index(v: QuotaKind) -> usize {
        match v {
            QuotaKind::LlmTurn => 0,
            QuotaKind::ToolInvocation => 1,
            QuotaKind::ScheduleCreate => 2,
            QuotaKind::ScheduleFire => 3,
            QuotaKind::LlmCall => 4,
            QuotaKind::EmbeddingCall => 5,
            QuotaKind::TaskCreate => 6,
            QuotaKind::AttachmentFetch => 7,
            QuotaKind::AgentRun => 8,
        }
    }

    #[test]
    fn all_lists_every_variant_once_in_order() {
        let indexes: Vec<usize> = QuotaKind::ALL.iter().map(|v| index(*v)).collect();
        assert_eq!(indexes, (0..9).collect::<Vec<_>>());
    }
}
