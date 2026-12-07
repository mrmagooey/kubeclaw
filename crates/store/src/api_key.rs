//! Admin API keys (forgejo #1): `kcak_` + 32 random bytes (base64url, no padding). Only the SHA-256 hex digest is
//! stored; the plaintext exists once, in the creation response. The key authenticates as its owning user.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{DateTime, Utc};
use rand::RngCore;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

/// Every admin API key starts with this; admin authentication (`authenticated_principal_with_kind`) branches on it.
pub const KEY_PREFIX: &str = "kcak_";
/// Characters of the random part kept for display.
const DISPLAY_PREFIX_LEN: usize = 8;
/// `last_used_at` is written at most this often per key.
const LAST_USED_GRANULARITY_SECS: i64 = 60;

/// A freshly generated key: the plaintext (returned once), its hash and display prefix.
pub struct NewKey {
    pub plaintext: String,
    pub hash: String,
    pub prefix: String,
    /// Whether the key may use `/v1/approvals*` (spec section 4.7). `generate` yields `false`; `create_with_approvals`
    /// stores the caller's choice.
    pub approvals: bool,
}

/// Length of the base64url part of a key (32 bytes, no padding).
const RANDOM_LEN: usize = 43;

/// Cheap shape check done before any DB lookup: `kcak_` + exactly 43 base64url characters.
pub fn is_well_formed(key: &str) -> bool {
    key.strip_prefix(KEY_PREFIX).is_some_and(|r| {
        r.len() == RANDOM_LEN
            && r.bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    })
}

/// 32 bytes from the OS CSPRNG.
pub fn generate() -> NewKey {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let random = URL_SAFE_NO_PAD.encode(bytes);
    let prefix = random.chars().take(DISPLAY_PREFIX_LEN).collect();
    let plaintext = format!("{KEY_PREFIX}{random}");
    NewKey {
        hash: hash_key(&plaintext),
        plaintext,
        prefix,
        approvals: false,
    }
}

/// Lowercase hex SHA-256 of the full key string.
pub fn hash_key(key: &str) -> String {
    Sha256::digest(key.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Comparison that does not short-circuit on the first differing byte.
pub fn hashes_equal(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// A key is usable iff it is neither revoked nor past its expiry.
pub fn is_usable(
    revoked_at: Option<DateTime<Utc>>,
    expires_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> bool {
    revoked_at.is_none() && expires_at.is_none_or(|e| e > now)
}

/// A stored key's metadata. Never carries the plaintext or the hash.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ApiKeyRow {
    pub id: Uuid,
    pub name: String,
    pub prefix: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub approvals: bool,
    /// `Some` = a tool-call key: it authenticates only `/v1/tool-calls`, for these tools (migration 0100). `None` = an ordinary key.
    pub tool_scope: Option<Vec<String>>,
}

const COLUMNS: &str = "id, name, prefix, created_at, expires_at, last_used_at, revoked_at, approvals, tool_scope";

/// The most tool names a key's scope may carry (the column's CHECK).
pub const MAX_TOOL_SCOPE: usize = 64;

/// Outcome of `create`.
pub enum CreateOutcome {
    Created { row: ApiKeyRow, plaintext: String },
    NameTaken,
}

pub async fn create(
    pool: &PgPool,
    user_id: Uuid,
    name: &str,
    expires_in_secs: Option<u64>,
) -> anyhow::Result<CreateOutcome> {
    create_with_approvals(pool, user_id, name, expires_in_secs, false).await
}

/// As `create`, with a tool scope (1 to [`MAX_TOOL_SCOPE`] names; never with `approvals`, which the column's CHECK refuses too).
pub async fn create_scoped(
    pool: &PgPool,
    user_id: Uuid,
    name: &str,
    expires_in_secs: Option<u64>,
    tool_scope: &[String],
) -> anyhow::Result<CreateOutcome> {
    anyhow::ensure!(
        !tool_scope.is_empty() && tool_scope.len() <= MAX_TOOL_SCOPE,
        "a tool scope carries 1 to {MAX_TOOL_SCOPE} names"
    );
    create_inner(pool, user_id, name, expires_in_secs, false, Some(tool_scope)).await
}

/// As `create`, with the `approvals` flag (spec section 4.7) stored on the key.
pub async fn create_with_approvals(
    pool: &PgPool,
    user_id: Uuid,
    name: &str,
    expires_in_secs: Option<u64>,
    approvals: bool,
) -> anyhow::Result<CreateOutcome> {
    create_inner(pool, user_id, name, expires_in_secs, approvals, None).await
}

async fn create_inner(
    pool: &PgPool,
    user_id: Uuid,
    name: &str,
    expires_in_secs: Option<u64>,
    approvals: bool,
    tool_scope: Option<&[String]>,
) -> anyhow::Result<CreateOutcome> {
    let key = generate();
    let secs = expires_in_secs.map(|s| s as f64);
    // The user row is locked FOR SHARE first, which conflicts with `revoke_all_as`'s FOR UPDATE: a key is created before that revoke
    // reads the user's keys (and is revoked by it) or after it committed.
    let mut tx = pool.begin().await?;
    sqlx::query(r#"SELECT 1 FROM "user" WHERE id = $1 FOR SHARE"#).bind(user_id).execute(&mut *tx).await?;
    let res: Result<ApiKeyRow, sqlx::Error> = sqlx::query_as(&format!(
        "INSERT INTO admin_api_key (user_id, name, key_hash, prefix, expires_at, approvals, tool_scope) \
         VALUES ($1, $2, $3, $4, CASE WHEN $5::float8 IS NULL THEN NULL ELSE now() + make_interval(secs => $5::float8) END, $6, $7) \
         RETURNING {COLUMNS}"
    ))
    .bind(user_id)
    .bind(name)
    .bind(&key.hash)
    .bind(&key.prefix)
    .bind(secs)
    .bind(approvals)
    .bind(tool_scope)
    .fetch_one(&mut *tx)
    .await;
    match res {
        Ok(row) => {
            tx.commit().await?;
            Ok(CreateOutcome::Created {
                row,
                plaintext: key.plaintext,
            })
        }
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => Ok(CreateOutcome::NameTaken),
        Err(e) => Err(e.into()),
    }
}

/// How many keys of `user_id` are in force (neither revoked nor expired), how many of those carry `approvals`, and how many are
/// tool-scoped: what an operator's "what can this user do" report says of the user's credentials (never a key, a name or a prefix).
pub async fn usable_counts(pool: &PgPool, user_id: Uuid) -> anyhow::Result<(i64, i64, i64)> {
    Ok(sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE approvals), count(*) FILTER (WHERE tool_scope IS NOT NULL) \
         FROM admin_api_key WHERE user_id = $1 AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > now())",
    )
    .bind(user_id)
    .fetch_one(pool)
    .await?)
}

pub async fn list(pool: &PgPool, user_id: Uuid) -> anyhow::Result<Vec<ApiKeyRow>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM admin_api_key WHERE user_id = $1 ORDER BY created_at, id"
    ))
    .bind(user_id)
    .fetch_all(pool)
    .await?)
}

/// One keyset page of `user_id`'s keys ordered by `(created_at, id)`: the rows strictly after `after` (when given),
/// at most `limit` of them (callers ask for one extra row to learn whether more remain).
pub async fn list_page(
    pool: &PgPool,
    user_id: Uuid,
    after: Option<(DateTime<Utc>, Uuid)>,
    limit: i64,
) -> anyhow::Result<Vec<ApiKeyRow>> {
    let (after_ts, after_id) = after.unzip();
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM admin_api_key WHERE user_id = $1 \
         AND ($2::timestamptz IS NULL OR (created_at, id) > ($2, $3)) \
         ORDER BY created_at, id LIMIT $4"
    ))
    .bind(user_id)
    .bind(after_ts)
    .bind(after_id)
    .bind(limit)
    .fetch_all(pool)
    .await?)
}

pub async fn get(pool: &PgPool, user_id: Uuid, id: Uuid) -> anyhow::Result<Option<ApiKeyRow>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM admin_api_key WHERE user_id = $1 AND id = $2"
    ))
    .bind(user_id)
    .bind(id)
    .fetch_optional(pool)
    .await?)
}

/// Sets `revoked_at` (kept if already set). Returns whether the key exists for this user.
pub async fn revoke(pool: &PgPool, user_id: Uuid, id: Uuid) -> anyhow::Result<bool> {
    let r = sqlx::query(
        "UPDATE admin_api_key SET revoked_at = COALESCE(revoked_at, now()) WHERE user_id = $1 AND id = $2",
    )
    .bind(user_id)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(r.rows_affected() > 0)
}

/// Revokes every unrevoked key of `user_id` in one transaction (O2) and writes the detail audit row (`user:<username>`, the number of
/// keys revoked) in the same transaction. Returns the number revoked; revoking a user with none is `0`. The user row is locked FOR UPDATE
/// first, so a key being created concurrently is either committed before the revoke reads the keys (and revoked) or created after it.
pub async fn revoke_all_as(pool: &PgPool, user_id: Uuid, username: &str, actor: Uuid) -> anyhow::Result<u64> {
    let mut tx = pool.begin().await?;
    sqlx::query(r#"SELECT 1 FROM "user" WHERE id = $1 FOR UPDATE"#).bind(user_id).execute(&mut *tx).await?;
    let n = sqlx::query("UPDATE admin_api_key SET revoked_at = now() WHERE user_id = $1 AND revoked_at IS NULL")
        .bind(user_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    crate::audit::insert_admin_detail(&mut *tx, actor, &format!("user:{username}"), &format!("revoked {n} api keys of {username:?}")).await?;
    tx.commit().await?;
    Ok(n)
}

/// What a valid key authenticates as: its owning user and whether it carries the `approvals` flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyAuth {
    pub user_id: Uuid,
    pub approvals: bool,
    /// The key's own id.
    pub key_id: Uuid,
    /// Whether the key carries a tool scope (a tool-call key); the names are read with [`tool_scope`].
    pub scoped: bool,
}

/// The tool scope of a key: `None` for an ordinary key or an unknown id.
pub async fn tool_scope(pool: &PgPool, key_id: Uuid) -> anyhow::Result<Option<Vec<String>>> {
    Ok(sqlx::query_scalar("SELECT tool_scope FROM admin_api_key WHERE id = $1")
        .bind(key_id)
        .fetch_optional(pool)
        .await?
        .flatten())
}

/// Resolves a presented `kcak_` key to its owning user. `None` for an unknown, revoked or expired key or a
/// non-active owner (all indistinguishable to the caller). Updates `last_used_at` at most once a minute per key.
pub async fn authenticate(pool: &PgPool, presented: &str) -> anyhow::Result<Option<Uuid>> {
    Ok(authenticate_key(pool, presented).await?.map(|k| k.user_id))
}

/// As `authenticate`, also reporting the key's `approvals` flag.
pub async fn authenticate_key(pool: &PgPool, presented: &str) -> anyhow::Result<Option<KeyAuth>> {
    if !is_well_formed(presented) {
        return Ok(None);
    }
    let hash = hash_key(presented);
    #[allow(clippy::type_complexity)]
    let row: Option<(
        Uuid,
        Uuid,
        String,
        Option<DateTime<Utc>>,
        Option<DateTime<Utc>>,
        bool,
        bool,
        bool,
        DateTime<Utc>,
        bool,
    )> = sqlx::query_as(
        r#"SELECT k.id, k.user_id, k.key_hash, k.expires_at, k.revoked_at, u.status = 'active', k.approvals,
                  (k.last_used_at IS NULL OR k.last_used_at < now() - make_interval(secs => $2::float8)),
                  now(), k.tool_scope IS NOT NULL
             FROM admin_api_key k JOIN "user" u ON u.id = k.user_id
            WHERE k.key_hash = $1"#,
    )
    .bind(&hash)
    .bind(LAST_USED_GRANULARITY_SECS as f64)
    .fetch_optional(pool)
    .await?;
    let Some((id, user_id, stored, expires_at, revoked_at, active, approvals, needs_touch, now, scoped)) = row else {
        return Ok(None);
    };
    if !hashes_equal(&stored, &hash) || !active || !is_usable(revoked_at, expires_at, now) {
        return Ok(None);
    }
    if needs_touch {
        // Best effort: a failed bookkeeping write must not refuse a valid key.
        if let Err(e) = sqlx::query("UPDATE admin_api_key SET last_used_at = now() WHERE id = $1")
            .bind(id)
            .execute(pool)
            .await
        {
            tracing::warn!(error = %e, "updating admin api key last_used_at failed");
        }
    }
    Ok(Some(KeyAuth { user_id, approvals, key_id: id, scoped }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    #[test]
    fn generated_key_has_the_documented_shape() {
        let k = generate();
        let random = k.plaintext.strip_prefix(KEY_PREFIX).expect("kcak_ prefix");
        // 32 bytes, base64url without padding = 43 chars.
        assert_eq!(random.len(), 43);
        assert!(random
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        assert_eq!(k.prefix, &random[..8]);
        assert_eq!(k.hash, hash_key(&k.plaintext));
        assert_eq!(k.hash.len(), 64);
        assert_ne!(generate().plaintext, k.plaintext);
    }

    #[test]
    fn well_formed_requires_exact_length_and_charset() {
        assert!(is_well_formed(&generate().plaintext));
        let good = generate().plaintext;
        assert!(!is_well_formed(&good[..good.len() - 1]));
        assert!(!is_well_formed(&format!("{good}A")));
        assert!(!is_well_formed(&format!("{}+", &good[..good.len() - 1])));
        assert!(!is_well_formed(&format!("{}=", &good[..good.len() - 1])));
        assert!(!is_well_formed("kcak_"));
        assert!(!is_well_formed(&good[KEY_PREFIX.len()..]));
    }

    #[test]
    fn hash_is_sha256_hex() {
        assert_eq!(
            hash_key("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn hashes_equal_compares_the_whole_string() {
        let h = hash_key("x");
        assert!(hashes_equal(&h, &h));
        let mut flipped_last = h.clone();
        flipped_last.pop();
        flipped_last.push(if h.ends_with('0') { '1' } else { '0' });
        assert!(!hashes_equal(&h, &flipped_last));
        assert!(!hashes_equal(&h, &h[..63]));
        assert!(!hashes_equal("", &h));
    }

    #[test]
    fn usability_checks_revocation_and_expiry() {
        let now = Utc::now();
        let past = now - Duration::seconds(1);
        let future = now + Duration::seconds(60);
        assert!(is_usable(None, None, now));
        assert!(is_usable(None, Some(future), now));
        assert!(!is_usable(None, Some(past), now));
        assert!(!is_usable(None, Some(now), now));
        assert!(!is_usable(Some(past), None, now));
        assert!(!is_usable(Some(past), Some(future), now));
    }
}
