//! Attachment handles (docs/specs/2026-10-28-v2-attachment-handles.md A1, 4.1). A handle is `att_` + the first 12 hex
//! characters of a blob's sha256: derived, never stored. It is resolved ONLY against the attachments bound (through
//! `message_attachment` JOIN `message`) to one conversation, so it is a capability within that conversation and not a
//! global name; authority never comes from the `blob` table alone.
use crate::conversation::ConversationId;
use chrono::{DateTime, Utc};
use sqlx::PgPool;

pub const HANDLE_PREFIX: &str = "att_";
pub const HANDLE_HEX_LEN: usize = 12;
/// The most attachments `list` ever returns (the model-facing cap, A9).
pub const LIST_MAX: i64 = 50;

/// `att_` + the first 12 characters of `sha256` (a lowercase hex digest; a shorter input yields a shorter handle, which
/// no `resolve` accepts).
pub fn handle_for(sha256: &str) -> String {
    let prefix: String = sha256.chars().take(HANDLE_HEX_LEN).collect();
    format!("{HANDLE_PREFIX}{prefix}")
}

/// The 12-hex prefix of a well-formed handle: `att_` and exactly 12 characters of `[0-9a-f]`. Anything else is `None`.
pub fn parse_handle(handle: &str) -> Option<&str> {
    let hex = handle.strip_prefix(HANDLE_PREFIX)?;
    (hex.len() == HANDLE_HEX_LEN && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))).then_some(hex)
}

/// The stored name of the `kubeclaw_attachment` block carrying `sha256` in a message's content, if any (an assistant
/// message, whose blobs are bound by `store_outbound_attachments`, has no such block).
pub fn attachment_name(content: &serde_json::Value, sha256: &str) -> Option<String> {
    content
        .as_array()?
        .iter()
        .find(|b| b["type"] == "kubeclaw_attachment" && b["sha256"] == sha256)?["name"]
        .as_str()
        .map(str::to_string)
}

/// What a handle names, without the bytes (the listing shape). `name` is the RAW stored name; callers sanitise it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentSummary {
    pub handle: String,
    pub sha256: String,
    pub channel_instance_id: String,
    pub mime: String,
    pub size: i64,
    pub name: Option<String>,
    /// The MOST RECENT message of the conversation that carried this blob.
    pub message_id: i64,
    pub sent_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentRow {
    pub summary: AttachmentSummary,
    pub bytes: Vec<u8>,
}

#[derive(Debug)]
pub enum ResolveError {
    /// Malformed, unknown, or bound only to another conversation: one indistinguishable outcome.
    NotFound,
    /// The 12-hex prefix matches two DIFFERENT blobs of this conversation.
    Ambiguous,
    Db(anyhow::Error),
}

impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ResolveError::NotFound => write!(f, "attachment not found"),
            ResolveError::Ambiguous => write!(f, "ambiguous attachment handle"),
            ResolveError::Db(e) => write!(f, "attachment lookup failed: {e}"),
        }
    }
}

impl std::error::Error for ResolveError {}

impl From<sqlx::Error> for ResolveError {
    fn from(e: sqlx::Error) -> Self {
        ResolveError::Db(e.into())
    }
}

/// (channel_instance_id, mime, size, bytes (NULL unless asked for), message_id, sent_at, content)
type ResolveRow = (String, String, i64, Option<Vec<u8>>, i64, DateTime<Utc>, serde_json::Value);
/// (sha256, channel_instance_id, mime, size, message_id, sent_at, content)
type ListRow = (String, String, String, i64, i64, DateTime<Utc>, serde_json::Value);

/// The one sha256 `handle` names inside `conversation`: zero distinct matches `NotFound`, two or more `Ambiguous`.
async fn unique_sha(pool: &PgPool, conversation: ConversationId, handle: &str) -> Result<String, ResolveError> {
    let prefix = parse_handle(handle).ok_or(ResolveError::NotFound)?;
    let shas: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT ma.sha256 FROM message_attachment ma \
         JOIN message m ON m.id = ma.message_id \
         WHERE m.conversation_id = $1 AND left(ma.sha256, $3) = $2 \
         ORDER BY ma.sha256 LIMIT 2",
    )
    .bind(conversation.0)
    .bind(prefix)
    .bind(HANDLE_HEX_LEN as i32)
    .fetch_all(pool)
    .await?;
    match shas.as_slice() {
        [] => Err(ResolveError::NotFound),
        [one] => Ok(one.clone()),
        _ => Err(ResolveError::Ambiguous),
    }
}

/// The shared lookup behind `resolve` and `resolve_summary`. With `with_bytes` false the `bytea` column is never produced (the
/// `CASE` is not taken), so a caller that only needs the size does not read a 64 MiB blob.
async fn lookup(
    pool: &PgPool,
    conversation: ConversationId,
    handle: &str,
    with_bytes: bool,
) -> Result<(AttachmentSummary, Option<Vec<u8>>), ResolveError> {
    let sha256 = unique_sha(pool, conversation, handle).await?;
    let row: Option<ResolveRow> = sqlx::query_as(
        "SELECT ma.channel_instance_id, b.mime, b.size, CASE WHEN $3 THEN b.bytes END, m.id, m.created_at, m.content \
         FROM message_attachment ma \
         JOIN message m ON m.id = ma.message_id \
         JOIN blob b ON b.channel_instance_id = ma.channel_instance_id AND b.sha256 = ma.sha256 \
         WHERE m.conversation_id = $1 AND ma.sha256 = $2 \
         ORDER BY m.created_at DESC, m.id DESC LIMIT 1",
    )
    .bind(conversation.0)
    .bind(&sha256)
    .bind(with_bytes)
    .fetch_optional(pool)
    .await?;
    let Some((channel_instance_id, mime, size, bytes, message_id, sent_at, content)) = row else {
        return Err(ResolveError::NotFound); // erased between the two statements
    };
    let summary = AttachmentSummary {
        handle: handle_for(&sha256),
        name: attachment_name(&content, &sha256),
        sha256,
        channel_instance_id,
        mime,
        size,
        message_id,
        sent_at,
    };
    Ok((summary, bytes))
}

/// Resolves `handle` inside `conversation`. The bytes come back in the same row as their metadata, so a concurrent
/// erasure yields bytes or `NotFound`, never a partial answer.
pub async fn resolve(pool: &PgPool, conversation: ConversationId, handle: &str) -> Result<AttachmentRow, ResolveError> {
    let (summary, bytes) = lookup(pool, conversation, handle, true).await?;
    Ok(AttachmentRow { summary, bytes: bytes.unwrap_or_default() })
}

/// `resolve` without the bytes: the same lookup and the same errors, but the `bytea` is never read, so refusing a large blob
/// does not load it (docs/specs/2026-10-29-v2-small-interface-items.md 6.3 item 6).
pub async fn resolve_summary(pool: &PgPool, conversation: ConversationId, handle: &str) -> Result<AttachmentSummary, ResolveError> {
    Ok(lookup(pool, conversation, handle, false).await?.0)
}

/// The conversation's attachments, newest send first, one row per distinct blob (its latest send), at most `limit`.
pub async fn list(pool: &PgPool, conversation: ConversationId, limit: i64) -> anyhow::Result<Vec<AttachmentSummary>> {
    let rows: Vec<ListRow> = sqlx::query_as(
        "SELECT sha256, channel_instance_id, mime, size, message_id, created_at, content FROM ( \
             SELECT DISTINCT ON (ma.sha256) ma.sha256, ma.channel_instance_id, b.mime, b.size, \
                    m.id AS message_id, m.created_at, m.content \
             FROM message_attachment ma \
             JOIN message m ON m.id = ma.message_id \
             JOIN blob b ON b.channel_instance_id = ma.channel_instance_id AND b.sha256 = ma.sha256 \
             WHERE m.conversation_id = $1 \
             ORDER BY ma.sha256, m.created_at DESC, m.id DESC \
         ) latest ORDER BY created_at DESC, message_id DESC LIMIT $2",
    )
    .bind(conversation.0)
    .bind(limit.clamp(0, LIST_MAX))
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(sha256, channel_instance_id, mime, size, message_id, sent_at, content)| AttachmentSummary {
            handle: handle_for(&sha256),
            name: attachment_name(&content, &sha256),
            sha256,
            channel_instance_id,
            mime,
            size,
            message_id,
            sent_at,
        })
        .collect())
}

/// The text capabilities retained for each of `shas` in `conversation` (docs/specs/2026-11-08-v2-retained-attachment-text.md D10, 7.1):
/// per sha, the parts of the NEWEST binding in this conversation that has any (`ma.ord DESC` breaks a tie inside one message). A sha
/// with no such binding is absent from the map; text bound only to another conversation is invisible, like the bytes. The caller applies
/// the read-time gate (D19); this function only reads.
pub async fn retained_for_shas(
    pool: &PgPool,
    conversation: ConversationId,
    shas: &[String],
) -> anyhow::Result<std::collections::HashMap<String, Vec<crate::attachment::RetainedPart>>> {
    if shas.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let rows: Vec<(String, serde_json::Value)> = sqlx::query_as(
        "SELECT DISTINCT ON (ma.sha256) ma.sha256, ma.retained \
         FROM message_attachment ma JOIN message m ON m.id = ma.message_id \
         WHERE m.conversation_id = $1 AND ma.sha256 = ANY($2) AND ma.retained IS NOT NULL \
         ORDER BY ma.sha256, m.created_at DESC, m.id DESC, ma.ord DESC",
    )
    .bind(conversation.0)
    .bind(shas)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(sha, value)| {
            let parts = crate::attachment::retained_from_db(&value);
            (!parts.is_empty()).then_some((sha, parts))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handle_for_is_att_plus_twelve_lowercase_hex_and_deterministic() {
        let sha = format!("{}{}", "0123456789ab", "c".repeat(52));
        let h = handle_for(&sha);
        assert_eq!(h, "att_0123456789ab");
        assert_eq!(h.len(), 16);
        assert_eq!(h, handle_for(&sha));
        assert!(h[4..].bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
    }

    #[test]
    fn parse_handle_accepts_exactly_att_and_twelve_lowercase_hex() {
        assert_eq!(parse_handle("att_0123456789ab"), Some("0123456789ab"));
        for bad in [
            "", "att_", "att_0123456789a", "att_0123456789abc", "ATT_0123456789ab", "att_0123456789AB",
            "att_0123456789xz", "att0123456789ab", " att_0123456789ab", "att_0123456789ab ", "att_éééééé",
        ] {
            assert_eq!(parse_handle(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn attachment_name_finds_the_block_with_that_sha_only() {
        let content = serde_json::json!([
            {"type": "text", "text": "hi", "sha256": "aa", "name": "not-me"},
            {"type": "kubeclaw_attachment", "sha256": "aa", "name": "a.png"},
            {"type": "kubeclaw_attachment", "sha256": "bb"},
        ]);
        assert_eq!(attachment_name(&content, "aa").as_deref(), Some("a.png"));
        assert_eq!(attachment_name(&content, "bb"), None, "no name stored");
        assert_eq!(attachment_name(&content, "cc"), None);
        assert_eq!(attachment_name(&serde_json::json!("plain string"), "aa"), None);
    }
}
