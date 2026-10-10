//! One-time link codes (docs/specs/2026-10-09-v2-device-bound-identity.md section 8). The code is NEVER stored: only
//! `sha256(instance || 0x00 || target || 0x00 || code)`. Every state change below is one row-locked transaction.
use rand::RngCore;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

pub const CODE_TTL_SECS: i64 = 600;
pub const CONSENT_WINDOW_SECS: i64 = 120;
pub const MAX_ATTEMPTS: i16 = 5;
pub const MAX_LIVE_PER_REQUESTER: i64 = 3;
pub const MAX_ISSUED_PER_HOUR: i64 = 5;
pub const RETENTION_SECS: i64 = 86_400;
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// 12 Crockford base32 characters (60 bits) from the OS CSPRNG.
pub fn generate_code() -> String {
    let mut bytes = [0u8; 12];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    bytes
        .iter()
        .map(|b| ALPHABET[(*b & 31) as usize] as char)
        .collect()
}

pub fn display_code(code: &str) -> String {
    format!("LINK-{}-{}-{}", &code[0..4], &code[4..8], &code[8..12])
}

/// The WHOLE (trimmed, case-insensitive) message must be `LINK-XXXX-XXXX-XXXX`: the literal prefix and both hyphens are mandatory, three
/// groups of four characters from the Crockford alphabet (aliases I/L -> 1 and O -> 0 are accepted inside the groups). Ordinary text
/// ("Transmission", "presentation", "123456789012", "LINK 1234", a sentence containing a code) can never be code-shaped.
pub fn normalise_code(raw: &str) -> Option<String> {
    let t = raw.trim().to_ascii_uppercase();
    let rest = t.strip_prefix("LINK-")?;
    let groups: Vec<&str> = rest.split('-').collect();
    if groups.len() != 3 || groups.iter().any(|g| g.len() != 4) {
        return None;
    }
    let cleaned: String = groups
        .concat()
        .chars()
        .map(|c| match c {
            'I' | 'L' => '1',
            'O' => '0',
            c => c,
        })
        .collect();
    cleaned
        .bytes()
        .all(|b| ALPHABET.contains(&b))
        .then_some(cleaned)
}

pub fn code_hash(instance_id: &str, target: &str, code: &str) -> Vec<u8> {
    let mut h = Sha256::new();
    h.update(instance_id.as_bytes());
    h.update([0u8]);
    h.update(target.as_bytes());
    h.update([0u8]);
    h.update(code.as_bytes());
    h.finalize().to_vec()
}

/// First 8 hex characters of `sha256(target)`, for audit rows (never the identity itself).
pub fn target_hash8(target: &str) -> String {
    Sha256::digest(target.as_bytes())
        .iter()
        .take(4)
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
pub enum IssueError {
    TooManyLive,
    RateLimited,
}

async fn cap_exceeded(
    conn: &mut sqlx::PgConnection,
    requester: Uuid,
) -> anyhow::Result<Option<IssueError>> {
    let live: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM link_code WHERE requester_user_id = $1 AND used_at IS NULL AND expires_at > now()",
    )
    .bind(requester)
    .fetch_one(&mut *conn)
    .await?;
    if live >= MAX_LIVE_PER_REQUESTER {
        return Ok(Some(IssueError::TooManyLive));
    }
    let hourly: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM link_code WHERE requester_user_id = $1 AND created_at > now() - interval '1 hour'",
    )
    .bind(requester)
    .fetch_one(&mut *conn)
    .await?;
    Ok((hourly >= MAX_ISSUED_PER_HOUR).then_some(IssueError::RateLimited))
}

/// Read-only: which issuance cap (if any) `requester` has reached. `issue` re-checks atomically; this lets the caller refuse on the caps
/// BEFORE any link-state check so the refusal text cannot tell a linked identity from an unlinked one.
pub async fn caps_exceeded(pool: &PgPool, requester: Uuid) -> anyhow::Result<Option<IssueError>> {
    let mut c = pool.acquire().await?;
    cap_exceeded(&mut c, requester).await
}

/// Issues a code for `target` on `instance_id`; returns the raw code (the only time it exists outside the requester's reply).
pub async fn issue(
    pool: &PgPool,
    instance_id: &str,
    target: &str,
    requester: Uuid,
    requested_via: &str,
) -> anyhow::Result<Result<String, IssueError>> {
    let mut tx = pool.begin().await?;
    // Serialises issuance per requester so the two caps cannot be raced past.
    sqlx::query(r#"SELECT id FROM "user" WHERE id = $1 FOR UPDATE"#)
        .bind(requester)
        .fetch_optional(&mut *tx)
        .await?;
    if let Some(e) = cap_exceeded(&mut tx, requester).await? {
        return Ok(Err(e));
    }
    let code = generate_code();
    sqlx::query(
        "INSERT INTO link_code (instance_id, target_native_identity, requester_user_id, requested_via, code_hash, expires_at) \
         VALUES ($1, $2, $3, $4, $5, now() + make_interval(secs => $6))",
    )
    .bind(instance_id)
    .bind(target)
    .bind(requester)
    .bind(requested_via)
    .bind(code_hash(instance_id, target, &code))
    .bind(CODE_TTL_SECS as f64)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Ok(code))
}

#[derive(Debug, PartialEq, Eq)]
pub enum RefuseReason {
    AlreadyLinked,
    RequesterIneligible,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Step1 {
    NoMatch,
    BurnedNotDirect(Uuid),
    Refused(Uuid, RefuseReason),
    Prompt(Uuid),
}

/// An UNLOCKED read of the requester of a live, unmatched code (so the caller can evaluate the async grant check before
/// `start_redemption`). Nothing is changed.
pub async fn peek_requester(
    pool: &PgPool,
    instance_id: &str,
    target: &str,
    hash: &[u8],
) -> anyhow::Result<Option<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT requester_user_id FROM link_code WHERE instance_id = $1 AND target_native_identity = $2 AND code_hash = $3 \
         AND used_at IS NULL AND matched_at IS NULL AND expires_at > now() AND attempts < $4",
    )
    .bind(instance_id)
    .bind(target)
    .bind(hash)
    .bind(MAX_ATTEMPTS)
    .fetch_optional(pool)
    .await?)
}

/// Step 1 of redemption: atomic under a row lock. Only a hash match (which binds the declared target) has any effect; a non-matching
/// message changes nothing, so the function is no oracle.
pub async fn start_redemption(
    pool: &PgPool,
    instance_id: &str,
    target: &str,
    hash: &[u8],
    conversation_ref: &str,
    direct: bool,
    requester_ok: bool,
) -> anyhow::Result<Step1> {
    let mut tx = pool.begin().await?;
    let row: Option<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT id, requester_user_id FROM link_code WHERE instance_id = $1 AND target_native_identity = $2 AND code_hash = $3 \
         AND used_at IS NULL AND matched_at IS NULL AND expires_at > now() AND attempts < $4 FOR UPDATE",
    )
    .bind(instance_id)
    .bind(target)
    .bind(hash)
    .bind(MAX_ATTEMPTS)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((id, requester)) = row else {
        return Ok(Step1::NoMatch);
    };
    if !direct {
        burn(&mut tx, id).await?;
        tx.commit().await?;
        return Ok(Step1::BurnedNotDirect(requester));
    }
    let existing: Option<(Uuid, bool)> = sqlx::query_as(
        "SELECT user_id, needs_relink FROM identity WHERE provider = $1 AND subject = $2",
    )
    .bind(format!("channel:{instance_id}"))
    .bind(target)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some((owner, needs_relink)) = existing {
        if !(needs_relink && owner == requester) {
            burn(&mut tx, id).await?;
            tx.commit().await?;
            return Ok(Step1::Refused(requester, RefuseReason::AlreadyLinked));
        }
    }
    if !requester_ok {
        sqlx::query("UPDATE link_code SET attempts = attempts + 1 WHERE id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Ok(Step1::Refused(requester, RefuseReason::RequesterIneligible));
    }
    sqlx::query(
        "UPDATE link_code SET matched_at = now(), pending_conversation_ref = $2 WHERE id = $1",
    )
    .bind(id)
    .bind(conversation_ref)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Step1::Prompt(requester))
}

async fn burn(tx: &mut sqlx::PgConnection, id: Uuid) -> anyhow::Result<()> {
    sqlx::query("UPDATE link_code SET used_at = now() WHERE id = $1")
        .bind(id)
        .execute(tx)
        .await?;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub enum Step2 {
    NoPending,
    Linked { requester: Uuid, refresh: bool },
    Refused(Uuid),
}

/// The requester of a prompted, unused code awaiting YES from `target` in `conversation_ref` within the consent window.
pub async fn pending_requester(
    pool: &PgPool,
    instance_id: &str,
    target: &str,
    conversation_ref: &str,
) -> anyhow::Result<Option<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT requester_user_id FROM link_code WHERE instance_id = $1 AND target_native_identity = $2 \
         AND matched_at IS NOT NULL AND used_at IS NULL AND matched_at > now() - make_interval(secs => $4) \
         AND pending_conversation_ref = $3",
    )
    .bind(instance_id)
    .bind(target)
    .bind(conversation_ref)
    .bind(CONSENT_WINDOW_SECS as f64)
    .fetch_optional(pool)
    .await?)
}

/// Step 2: the single `UPDATE .. RETURNING` consumes the pending code exactly once (a concurrent YES gets `NoPending`); the identity is
/// then created, or a flagged row owned by the requester refreshed, in the same transaction. The fingerprint (the confirming
/// Inbound's) is pinned here.
pub async fn confirm(
    pool: &PgPool,
    instance_id: &str,
    target: &str,
    conversation_ref: &str,
    fingerprint: Option<&str>,
) -> anyhow::Result<Step2> {
    let mut tx = pool.begin().await?;
    let requester: Option<Uuid> = sqlx::query_scalar(
        r#"UPDATE link_code SET used_at = now()
           WHERE instance_id = $1 AND target_native_identity = $2 AND matched_at IS NOT NULL AND used_at IS NULL
             AND matched_at > now() - make_interval(secs => $4) AND pending_conversation_ref = $3
             AND EXISTS (SELECT 1 FROM "user" WHERE id = requester_user_id AND status = 'active' AND kind = 'human')
           RETURNING requester_user_id"#,
    )
    .bind(instance_id)
    .bind(target)
    .bind(conversation_ref)
    .bind(CONSENT_WINDOW_SECS as f64)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(requester) = requester else {
        return Ok(Step2::NoPending);
    };
    let provider = format!("channel:{instance_id}");
    let inserted = sqlx::query(
        "INSERT INTO identity (provider, subject, user_id, fingerprint) VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
    )
    .bind(&provider)
    .bind(target)
    .bind(requester)
    .bind(fingerprint)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if inserted == 1 {
        tx.commit().await?;
        return Ok(Step2::Linked {
            requester,
            refresh: false,
        });
    }
    let refreshed = sqlx::query(
        "UPDATE identity SET needs_relink = false, fingerprint = $4 WHERE provider = $1 AND subject = $2 AND user_id = $3 AND needs_relink",
    )
    .bind(&provider)
    .bind(target)
    .bind(requester)
    .bind(fingerprint)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if refreshed == 1 {
        tx.commit().await?;
        return Ok(Step2::Linked {
            requester,
            refresh: true,
        });
    }
    // The code is already spent (`used_at` set above): commit, so a refused redemption leaves no lingering matched code.
    tx.commit().await?;
    Ok(Step2::Refused(requester))
}

/// Deletes codes expired or used more than 24 hours ago (rows younger than that still count toward the hourly issuance cap).
pub async fn prune(pool: &PgPool) -> anyhow::Result<u64> {
    Ok(sqlx::query(
        "DELETE FROM link_code WHERE expires_at < now() - make_interval(secs => $1) OR used_at < now() - make_interval(secs => $1)",
    )
    .bind(RETENTION_SECS as f64)
    .execute(pool)
    .await?
    .rows_affected())
}

/// A prompted code whose consent window has lapsed is burned and its requester returned EXACTLY ONCE (a redelivered or concurrent YES
/// finds nothing), so the caller audits the lapse once per code.
pub async fn take_lapsed(
    pool: &PgPool,
    instance_id: &str,
    target: &str,
    conversation_ref: &str,
) -> anyhow::Result<Option<Uuid>> {
    Ok(sqlx::query_scalar(
        "UPDATE link_code SET used_at = now() WHERE instance_id = $1 AND target_native_identity = $2 AND pending_conversation_ref = $3 \
         AND matched_at IS NOT NULL AND used_at IS NULL AND matched_at <= now() - make_interval(secs => $4) RETURNING requester_user_id",
    )
    .bind(instance_id)
    .bind(target)
    .bind(conversation_ref)
    .bind(CONSENT_WINDOW_SECS as f64)
    .fetch_optional(pool)
    .await?)
}

/// Burns the pending (prompted, unused) code for this sender and conversation; returns whether one was burned.
pub async fn burn_pending(
    pool: &PgPool,
    instance_id: &str,
    target: &str,
    conversation_ref: &str,
) -> anyhow::Result<bool> {
    Ok(sqlx::query(
        "UPDATE link_code SET used_at = now() WHERE instance_id = $1 AND target_native_identity = $2 AND pending_conversation_ref = $3 \
         AND matched_at IS NOT NULL AND used_at IS NULL",
    )
    .bind(instance_id)
    .bind(target)
    .bind(conversation_ref)
    .execute(pool)
    .await?
    .rows_affected()
        > 0)
}

/// Burns every prompted code whose consent window lapsed with no YES, returning `(requester, instance)` for each exactly once (the
/// pruner audits them; `take_lapsed` shares the same burn so neither path reports a code twice).
pub async fn take_all_lapsed(pool: &PgPool) -> anyhow::Result<Vec<(Uuid, String)>> {
    Ok(sqlx::query_as(
        "UPDATE link_code SET used_at = now() WHERE matched_at IS NOT NULL AND used_at IS NULL \
         AND matched_at <= now() - make_interval(secs => $1) RETURNING requester_user_id, instance_id",
    )
    .bind(CONSENT_WINDOW_SECS as f64)
    .fetch_all(pool)
    .await?)
}
