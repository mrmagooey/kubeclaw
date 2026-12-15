//! Live approvals decided through the row (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D12, plan R8 task 2): a decision is ONE
//! conditional `UPDATE` of `approval_request` that any replica can run, so exactly one decider, expiry or cancel wins whatever process
//! each runs in. The owner's gate learns of the commit by the `kc_approval` notification (migration 0116) or its poll of [`state_of`].
//!
//! LOCK ORDER. The approval row first (the `UPDATE`), then the deferred event trigger's global lock at COMMIT; the audit insert before
//! the `UPDATE` touches only `authz_audit`. A decision is class X (not fenced): it is not the owner's write.
//!
//! No oracle: [`LiveOutcome::NotFound`] is the one answer for a row that does not exist, is expired, is somebody else's or is not
//! decidable by this decider, so a probe learns nothing. A caller learns more only when it could have decided the row (`Api`, `Admin`).

use anyhow::Context;
use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::approval_notice::CodeMatch;
use crate::approval_request::{
    ApprovalRow, Decider, DelegateDecision, ParkedDecision, COLUMNS, FROM_JOINS,
};

/// What a decision is checked against besides the decider's own rule.
#[derive(Debug, Clone, Copy)]
pub enum Check<'a> {
    /// The owner (or a delegate of the owner) through the API: the row's principal is `principal`.
    Api { principal: Uuid },
    /// An operator through the admin API: any principal.
    Admin,
    /// A decision made in the conversation without a code (the structured controls): exactly this instance and conversation, and for an
    /// anonymous owner exactly this channel-native subject. A linked owner ignores the subject.
    Channel {
        instance: &'a str,
        conversation_ref: &'a str,
        subject: Option<&'a str>,
    },
    /// `/approve CODE` or `/deny CODE`: the channel check plus the stored code hash and the owning principal.
    Code {
        instance: &'a str,
        conversation_ref: &'a str,
        principal: Uuid,
        subject: Option<&'a str>,
        code_hash: &'a str,
    },
}

/// One decision of a live (not parked) approval.
#[derive(Debug, Clone, Copy)]
pub struct LiveDecision<'a> {
    pub id: Uuid,
    pub decision: ParkedDecision,
    pub decider: Decider,
    pub check: Check<'a>,
    /// The digest the decider saw; `None` for `Check::Code` (the stored digest binds: the code names the request).
    pub digest: Option<&'a str>,
    /// The `resolution` CHECK value (`api`, `admin`, `channel`, `delegate`).
    pub resolution: &'a str,
    /// The audit row's `via`.
    pub via: &'a str,
    /// The audit row's `reason` (`approved` or `denied`).
    pub audit_reason: &'a str,
}

/// The outcome of [`decide_live`].
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum LiveOutcome {
    /// The row left `pending`; the committed row, read in the deciding transaction.
    Decided(Box<ApprovalRow>),
    /// No such decidable row for this decider. Nothing was written.
    NotFound,
    /// The row is decidable by this caller but `digest` is not the stored one.
    Mismatch,
    /// The row is not pending any more (or is past its expiry, reported as `expired`); only said to a caller of the `Api` or `Admin`
    /// check that could have decided it. `state` is the row's current state.
    NotPending { state: String },
}

/// The decider's own rule ($3 owner, $4 operator deny, $5 delegate, $6 grant) and the check's ($7 principal, $8 instance, $9
/// conversation, $10 subject, $11 code hash). Unused check parameters are NULL and their term is true.
fn predicates() -> (String, String) {
    let decider = format!(
        "(($3::uuid IS NOT NULL AND a.principal = $3) OR $4::bool OR ($5::uuid IS NOT NULL AND {}))",
        crate::access_grant::decider_grant_sql("$6", "$5", "a.principal"),
    );
    let check = format!(
        "(($7::uuid IS NULL OR a.principal = $7) \
         AND ($8::text IS NULL OR (a.channel_instance = $8 AND a.conversation_ref = $9 \
              AND (a.principal <> '{}'::uuid OR a.owner_subject = $10))) \
         AND ($11::text IS NULL OR a.channel_code_hash = $11))",
        crate::ANONYMOUS_PRINCIPAL
    );
    (decider, check)
}

/// The check's parameters in the order of [`predicates`]: principal, instance, conversation, subject, code hash.
type CheckBinds<'a> = (
    Option<Uuid>,
    Option<&'a str>,
    Option<&'a str>,
    Option<&'a str>,
    Option<&'a str>,
);

fn check_binds<'a>(c: &Check<'a>) -> CheckBinds<'a> {
    match *c {
        Check::Api { principal } => (Some(principal), None, None, None, None),
        Check::Admin => (None, None, None, None, None),
        Check::Channel {
            instance,
            conversation_ref,
            subject,
        } => (None, Some(instance), Some(conversation_ref), subject, None),
        Check::Code {
            instance,
            conversation_ref,
            principal,
            subject,
            code_hash,
        } => (
            Some(principal),
            Some(instance),
            Some(conversation_ref),
            subject,
            Some(code_hash),
        ),
    }
}

/// The decider's parameters: owner, operator deny, delegate, grant.
fn decider_binds(d: &LiveDecision<'_>) -> (Option<Uuid>, bool, Option<DelegateDecision>) {
    let owner = match d.decider {
        Decider::Owner(p) => Some(p),
        Decider::Operator | Decider::Delegate { .. } => None,
    };
    let by = match d.decider {
        Decider::Delegate { delegate, grant_id } => Some(DelegateDecision { delegate, grant_id }),
        _ => None,
    };
    let operator_deny = d.decider == Decider::Operator && d.decision == ParkedDecision::Deny;
    (owner, operator_deny, by)
}

/// The head of a request: principal, tool, turn id, rationale and agent run (the audit row's inputs).
type HeadRow = (Uuid, String, String, Option<String>, Option<Uuid>);

/// What [`classify_live`] reads: state, past its deadline, parked, digest differs, decider rule holds, check holds.
type ClassifyRow = (String, bool, bool, bool, bool, bool);

/// Decides a live approval: one transaction holding the audit row and the conditional `UPDATE`. Zero rows roll everything back (the
/// audit row too) and the refusal is classified read-only. A deadlock or serialization failure is retried once; a failed commit (the
/// event lock's 2 s timeout, 55P03) is an error and the row stays pending (fail closed).
pub async fn decide_live(pool: &PgPool, d: &LiveDecision<'_>) -> anyhow::Result<LiveOutcome> {
    // A caller bug, refused in release builds too: a decision without the digest the decider saw would approve whatever is stored.
    if d.digest.is_none() && !matches!(d.check, Check::Code { .. }) {
        anyhow::bail!(
            "a live decision binds to the digest the decider saw; only a code decision may omit it"
        );
    }
    crate::approval_request::retry_once(|| decide_live_once(pool, d)).await
}

async fn decide_live_once(pool: &PgPool, d: &LiveDecision<'_>) -> anyhow::Result<LiveOutcome> {
    let mut tx = pool.begin().await?;
    // The head is read under the row lock (the approval row is the first lock of this transaction): a conversation erase scrubs the
    // row's rationale and the audit rows that carry it, and an unlocked head could audit a rationale the erase had already scrubbed.
    let head: Option<HeadRow> = sqlx::query_as(
        "SELECT principal, tool, turn_id, rationale, agent_run_id FROM approval_request WHERE id = $1 FOR UPDATE",
    )
    .bind(d.id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((principal, tool, turn_id, rationale, run)) = head else {
        return Ok(LiveOutcome::NotFound);
    };
    // The audit row commits only with the UPDATE below, which pins the decider and the check.
    crate::audit::insert_approval_audit_in(
        &mut *tx,
        principal,
        &tool,
        d.audit_reason,
        Some(&turn_id),
        d.via,
        rationale.as_deref(),
        run,
    )
    .await?;
    let moved = cas(&mut tx, d).await?;
    if !moved {
        tx.rollback().await?;
        return classify_live(pool, d).await;
    }
    let row = get_in(&mut tx, d.id).await?;
    tx.commit().await.context("approval_live decide: commit")?;
    match row {
        Some(row) => Ok(LiveOutcome::Decided(Box::new(row))),
        None => anyhow::bail!("approval_live decide: the decided row vanished"),
    }
}

/// The conditional `UPDATE`. True when this call moved the row.
async fn cas(conn: &mut PgConnection, d: &LiveDecision<'_>) -> anyhow::Result<bool> {
    let state = match d.decision {
        ParkedDecision::Approve => "approved",
        ParkedDecision::Deny => "denied",
    };
    let (owner, operator_deny, by) = decider_binds(d);
    let (decider, check) = predicates();
    let (cp, ci, cc, cs, ch) = check_binds(&d.check);
    let sql = format!(
        "UPDATE approval_request a SET state = $12, resolution = $13, decided_at = now(), channel_code_hash = NULL, owner_subject = NULL, \
                decided_by_delegate = $5, decided_grant_id = $6 \
         WHERE a.id = $1 AND a.state = 'pending' AND NOT a.parked AND a.expires_at > now() \
           AND ($2::text IS NULL OR a.arguments_sha256 = $2) AND {decider} AND {check} \
         RETURNING a.id"
    );
    let moved: Option<Uuid> = sqlx::query_scalar(&sql)
        .bind(d.id)
        .bind(d.digest)
        .bind(owner)
        .bind(operator_deny)
        .bind(by.map(|b| b.delegate))
        .bind(by.map(|b| b.grant_id))
        .bind(cp)
        .bind(ci)
        .bind(cc)
        .bind(cs)
        .bind(ch)
        .bind(state)
        .bind(d.resolution)
        .fetch_optional(&mut *conn)
        .await?;
    Ok(moved.is_some())
}

/// After a rolled-back decision. Read-only and informational: a race here changes the answer's wording, never a state.
async fn classify_live(pool: &PgPool, d: &LiveDecision<'_>) -> anyhow::Result<LiveOutcome> {
    let (owner, operator_deny, by) = decider_binds(d);
    let (decider, check) = predicates();
    let (cp, ci, cc, cs, ch) = check_binds(&d.check);
    let sql = format!(
        "SELECT a.state, a.expires_at <= now(), a.parked, ($2::text IS NOT NULL AND a.arguments_sha256 <> $2), \
                COALESCE({decider}, false), COALESCE({check}, false) \
         FROM approval_request a WHERE a.id = $1"
    );
    let row: Option<ClassifyRow> = sqlx::query_as(&sql)
        .bind(d.id)
        .bind(d.digest)
        .bind(owner)
        .bind(operator_deny)
        .bind(by.map(|b| b.delegate))
        .bind(by.map(|b| b.grant_id))
        .bind(cp)
        .bind(ci)
        .bind(cc)
        .bind(cs)
        .bind(ch)
        .fetch_optional(pool)
        .await?;
    let Some((state, past, parked, other_digest, decider_ok, check_ok)) = row else {
        return Ok(LiveOutcome::NotFound);
    };
    let admin = matches!(d.check, Check::Admin);
    let informed = matches!(d.check, Check::Api { .. } | Check::Admin);
    if parked || !check_ok {
        return Ok(LiveOutcome::NotFound);
    }
    let live = state == "pending" && !past;
    if live {
        return Ok(if decider_ok && other_digest {
            LiveOutcome::Mismatch
        } else {
            LiveOutcome::NotFound
        });
    }
    if informed && (admin || decider_ok) {
        let state = if state == "pending" {
            "expired".to_string()
        } else {
            state
        };
        return Ok(LiveOutcome::NotPending { state });
    }
    Ok(LiveOutcome::NotFound)
}

async fn get_in(conn: &mut PgConnection, id: Uuid) -> anyhow::Result<Option<ApprovalRow>> {
    Ok(
        sqlx::query_as(&format!("SELECT {COLUMNS} {FROM_JOINS} WHERE a.id = $1"))
            .bind(id)
            .fetch_optional(conn)
            .await?,
    )
}

/// The decided facts of a row, for the owner's gate (its poll of the rows it waits on).
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Settled {
    pub state: String,
    pub resolution: Option<String>,
    pub decided_by_delegate: Option<Uuid>,
    pub decided_at: Option<DateTime<Utc>>,
}

/// The row's state, one primary-key read; `None` once the row is gone (pruned or erased). `state` is `pending` while undecided.
pub async fn state_of(pool: &PgPool, id: Uuid) -> anyhow::Result<Option<Settled>> {
    Ok(sqlx::query_as(
        "SELECT state, resolution, decided_by_delegate, decided_at FROM approval_request WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?)
}

/// The oldest pending, unexpired request (live or parked) of exactly this instance, conversation and owner whose stored code hash is
/// `code_hash`. An anonymous owner matches only its own channel-native `subject` (a NULL on either side matches nothing); a linked
/// owner ignores the subject. The hash is never logged.
pub async fn find_pending_by_code(
    pool: &PgPool,
    code_hash: &str,
    channel_instance: &str,
    conversation_ref: &str,
    principal: Uuid,
    subject: Option<&str>,
) -> anyhow::Result<Option<CodeMatch>> {
    sqlx::query_as(&format!(
        "SELECT a.id, a.arguments_sha256, a.channel_approve, a.parked FROM approval_request a \
         WHERE a.state = 'pending' AND a.expires_at > now() AND a.channel_code_hash = $1 \
           AND a.channel_instance = $2 AND a.conversation_ref = $3 AND a.principal = $4 \
           AND (a.principal <> '{}'::uuid OR a.owner_subject = $5) \
         ORDER BY a.created_at, a.id LIMIT 1",
        crate::ANONYMOUS_PRINCIPAL
    ))
    .bind(code_hash)
    .bind(channel_instance)
    .bind(conversation_ref)
    .bind(principal)
    .bind(subject)
    .fetch_optional(pool)
    .await
    .context("approval_live find_pending_by_code")
}

/// One keyset page of PENDING, unexpired requests, live and parked, newest first (`created_at DESC, id DESC`): the rows strictly older
/// than `after`, at most `limit`. `principal` limits them to one owner.
pub async fn pending_page(
    pool: &PgPool,
    principal: Option<Uuid>,
    after: Option<(DateTime<Utc>, Uuid)>,
    limit: i64,
) -> anyhow::Result<Vec<ApprovalRow>> {
    let owners = principal.map(|p| vec![p]);
    pending_page_in(pool, owners.as_deref(), after, limit).await
}

/// [`pending_page`] for a SET of owners (`None` is every owner; an empty set is none): the delegated list's read.
pub async fn pending_page_in(
    pool: &PgPool,
    principals: Option<&[Uuid]>,
    after: Option<(DateTime<Utc>, Uuid)>,
    limit: i64,
) -> anyhow::Result<Vec<ApprovalRow>> {
    let (after_ts, after_id) = after.unzip();
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} {FROM_JOINS} \
         WHERE a.state = 'pending' AND a.expires_at > now() AND ($1::uuid[] IS NULL OR a.principal = ANY($1)) \
           AND ($2::timestamptz IS NULL OR (a.created_at, a.id) < ($2, $3)) \
         ORDER BY a.created_at DESC, a.id DESC LIMIT $4"
    ))
    .bind(principals)
    .bind(after_ts)
    .bind(after_id)
    .bind(limit)
    .fetch_all(pool)
    .await?)
}

/// The rows of `ids` that exist, newest first (one query for a stream's batch of events).
pub async fn get_many(pool: &PgPool, ids: &[Uuid]) -> anyhow::Result<Vec<ApprovalRow>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} {FROM_JOINS} WHERE a.id = ANY($1) ORDER BY a.created_at DESC, a.id DESC"
    ))
    .bind(ids)
    .fetch_all(pool)
    .await?)
}

/// The instance that owns approval `id`: its turn's `owner_instance` (a `maintenance` row holds a slot and never owns an approval), else
/// its agent run's. The turn is matched on its primary key (`turn_id` is text; a value that is not a canonical uuid, such as a test id,
/// names no turn and cannot make the cast fail). Never the turn's `admitted_by`: a queued turn claimed by a peer is owned by the claimer (R10 forwards by this).
pub async fn owner_of_approval(pool: &PgPool, id: Uuid) -> anyhow::Result<Option<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT COALESCE( \
             (SELECT t.owner_instance FROM turn t WHERE t.id = CASE WHEN a.turn_id ~ '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$' \
                                                                   THEN a.turn_id::uuid END \
                                                    AND t.kind <> 'maintenance'), \
             (SELECT r.owner_instance FROM agent_run r WHERE r.id = a.agent_run_id)) \
         FROM approval_request a WHERE a.id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    .flatten())
}

/// [`owner_of_approval`] for many ids at once: `(approval id, owner instance)` for each id whose owner is known (ids with none, or that do
/// not exist, are absent). Same attribution: the turn's `owner_instance` (never a maintenance row), else the agent run's.
pub async fn owners_of_approvals(pool: &PgPool, ids: &[Uuid]) -> anyhow::Result<Vec<(Uuid, Uuid)>> {
    Ok(sqlx::query_as(
        "SELECT id, owner FROM ( \
             SELECT a.id, COALESCE( \
                 (SELECT t.owner_instance FROM turn t WHERE t.id = CASE WHEN a.turn_id ~ '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$' \
                                                                       THEN a.turn_id::uuid END \
                                                        AND t.kind <> 'maintenance'), \
                 (SELECT r.owner_instance FROM agent_run r WHERE r.id = a.agent_run_id)) AS owner \
             FROM approval_request a WHERE a.id = ANY($1)) o \
         WHERE owner IS NOT NULL ORDER BY id",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?)
}
