use crate::text::{contains_nul, scrub_nul, scrub_nul_str};
use sqlx::PgPool;

/// A conversation's identifier. `Copy` because `uuid::Uuid` is `Copy` and
/// every consuming task (the M2a interface contract) passes this by value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConversationId(pub uuid::Uuid);

pub struct ConversationRow {
    pub id: ConversationId,
    pub channel_instance: String,
    pub conversation_ref: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
    Tool,
}

impl Role {
    /// The exact lowercase string `message.role` stores/accepts -- the
    /// forward direction of `from_db_str`, needed by `read_message`'s
    /// header line (F8, docs/specs/2026-09-24-v2-m2d-findings.md) so it can
    /// name a row's role without re-deriving the mapping.
    pub fn as_db_str(&self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        }
    }

    fn from_db_str(s: &str) -> anyhow::Result<Role> {
        match s {
            "user" => Ok(Role::User),
            "assistant" => Ok(Role::Assistant),
            "tool" => Ok(Role::Tool),
            other => anyhow::bail!("unknown message role {other:?} in the database"),
        }
    }
}

/// The latest compaction of a conversation's history (spec §3). Only ever
/// the single row with the highest `covers_through_message_id` -- older
/// summaries stay in `conversation_summary` for audit but are never loaded.
#[derive(Debug, Clone, PartialEq)]
pub struct Summary {
    pub content: String,
    pub covers_through: i64,
    pub inserted_after: i64,
    /// F14: ids of rows this summary's own compaction (and every one
    /// before it) elided -- still fully readable via `kubeclaw/read_message`
    /// (M2d part 2) even though their content no longer reaches the model
    /// verbatim. Sorted, deduplicated, append-only across compactions --
    /// the caller (`turn::compact`) is responsible for both; this layer
    /// stores exactly what it is given.
    pub retained_message_ids: Vec<i64>,
}

/// A single stored `message` row, in the store's own shape (not
/// `Message` -- that type carries no `id`/`prompt_tokens`, which
/// `load_context`'s callers need for compaction bookkeeping).
#[derive(Debug, Clone, PartialEq)]
pub struct StoredMessage {
    pub id: i64,
    pub role: Role,
    pub content: serde_json::Value,
    pub prompt_tokens: Option<i32>,
}

/// What a turn actually prompts with: the latest summary (if any) plus
/// every message after it, per `load_context`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LoadedContext {
    pub summary: Option<Summary>,
    pub messages: Vec<StoredMessage>,
}

/// Step 4 of the turn loop for an **inbound** turn (architecture spec §7):
/// "load or create" is correct here because a user messaging fresh
/// deserves a new conversation, and there is no prior premise to protect.
///
/// Idempotent under races: the unique `(channel_instance_id,
/// conversation_ref)` index (migration 0005) plus `ON CONFLICT DO NOTHING`
/// mean two inbound messages racing to create the same conversation both
/// end up pointing at one row, never two.
pub async fn load_or_create_conversation(
    pool: &PgPool,
    channel_instance: &str,
    conversation_ref: &str,
) -> anyhow::Result<ConversationId> {
    let inserted: Option<uuid::Uuid> = sqlx::query_scalar(
        r#"
        INSERT INTO conversation (channel_instance_id, conversation_ref)
        VALUES ($1, $2)
        ON CONFLICT (channel_instance_id, conversation_ref) DO NOTHING
        RETURNING id
        "#,
    )
    .bind(channel_instance)
    .bind(conversation_ref)
    .fetch_optional(pool)
    .await?;

    let id = match inserted {
        Some(id) => id,
        None => sqlx::query_scalar(
            "SELECT id FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $2",
        )
        .bind(channel_instance)
        .bind(conversation_ref)
        .fetch_one(pool)
        .await?,
    };
    Ok(ConversationId(id))
}

/// Step 4 for an **originated** turn (M2a spec §6.2): a missing
/// conversation is a deny, never a silent recreate -- a fare-watch with no
/// history has lost the thing it was watching. Returns `Ok(None)`, never an
/// error, for "no such conversation"; the caller (schedule firing, a later
/// task) turns that into a fire-time deny and an audit row, per §6.2's
/// "never a silent drop" rule.
pub async fn load_conversation(
    pool: &PgPool,
    channel_instance: &str,
    conversation_ref: &str,
) -> anyhow::Result<Option<ConversationId>> {
    let id: Option<uuid::Uuid> = sqlx::query_scalar(
        "SELECT id FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $2",
    )
    .bind(channel_instance)
    .bind(conversation_ref)
    .fetch_optional(pool)
    .await?;
    Ok(id.map(ConversationId))
}

/// Appends a row with no inbound sender (assistant, tool, scheduled and injected rows); `append_message_from` adds one.
///
/// See `crate::text`'s module doc for why every one of these binds a
/// scrubbed value: PostgreSQL rejects a NUL byte (U+0000) outright at
/// INSERT time, in both this function's jsonb `content` and
/// `insert_summary_if_newer`'s TEXT `content` below.
///
/// `contains_nul` is checked first, not `scrub_nul` unconditionally: the
/// overwhelming majority of calls carry no NUL byte at all, and
/// `contains_nul` is a non-allocating scan, so paying for `content`'s
/// owned clone only in the rare case that actually needs one avoids
/// deep-cloning every message this function ever persists.
pub async fn append_message(
    pool: &PgPool,
    conv: ConversationId,
    role: &str,
    content: &serde_json::Value,
    prompt_tokens: Option<i32>,
) -> anyhow::Result<i64> {
    append_message_from(pool, conv, role, content, prompt_tokens, None).await
}

/// `append_message`, recording the sender's adapter-supplied `Inbound.native_identity` on the row (what `History` returns).
pub async fn append_message_from(
    pool: &PgPool,
    conv: ConversationId,
    role: &str,
    content: &serde_json::Value,
    prompt_tokens: Option<i32>,
    native_identity: Option<&str>,
) -> anyhow::Result<i64> {
    let scrubbed;
    let content = if contains_nul(content) {
        let mut owned = content.clone();
        scrub_nul(&mut owned);
        scrubbed = owned;
        &scrubbed
    } else {
        content
    };
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO message (conversation_id, role, content, prompt_tokens, native_identity) \
         VALUES ($1, $2, $3, $4, $5) RETURNING id",
    )
    .bind(conv.0)
    .bind(role)
    .bind(content)
    .bind(prompt_tokens)
    .bind(native_identity)
    .fetch_one(pool)
    .await?;
    Ok(id)
}

/// A6: appends a `user`-role message whose `content` carries at least one
/// `kubeclaw_attachment` reference block, and binds every one of them to
/// `message_attachment` in the SAME transaction as the message insert --
/// the two rows a turn commits together can never be observed
/// half-committed, and a crash between them cannot happen at all.
/// `attachment_shas` lists each referenced blob's sha256 in the same
/// order its reference block appears in `content` (`ord`, matching
/// `message_attachment`'s PK). For an attachment-free user message, use
/// `append_message` instead -- this function is specifically for the
/// array-of-blocks shape A6 requires once at least one attachment is
/// present.
pub async fn append_user_message_with_attachments(
    pool: &PgPool,
    conv: ConversationId,
    content: &serde_json::Value,
    channel_instance_id: &str,
    attachment_shas: &[String],
    native_identity: Option<&str>,
) -> anyhow::Result<i64> {
    let scrubbed;
    let content = if contains_nul(content) {
        let mut owned = content.clone();
        scrub_nul(&mut owned);
        scrubbed = owned;
        &scrubbed
    } else {
        content
    };
    let mut tx = pool.begin().await?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO message (conversation_id, role, content, prompt_tokens, native_identity) \
         VALUES ($1, 'user', $2, NULL, $3) RETURNING id",
    )
    .bind(conv.0)
    .bind(content)
    .bind(native_identity)
    .fetch_one(&mut *tx)
    .await?;
    crate::attachment::bind_attachments(&mut tx, id, channel_instance_id, attachment_shas).await?;
    tx.commit().await?;
    Ok(id)
}

/// Loads what a turn actually prompts with (spec §3): the latest summary
/// (if any) plus every message after the point it was inserted at. With no
/// summary yet, that point is message id 0, so every message comes back --
/// `load_context_without_a_summary_returns_every_message_in_id_order`.
pub async fn load_context(pool: &PgPool, conv: ConversationId) -> anyhow::Result<LoadedContext> {
    let summary: Option<(String, i64, i64, Vec<i64>)> = sqlx::query_as(
        "SELECT content, covers_through_message_id, inserted_after_message_id, \
                retained_message_ids \
         FROM conversation_summary WHERE conversation_id = $1 \
         ORDER BY covers_through_message_id DESC LIMIT 1",
    )
    .bind(conv.0)
    .fetch_optional(pool)
    .await?;
    let after = summary.as_ref().map_or(0, |s| s.1);
    let rows: Vec<(i64, String, serde_json::Value, Option<i32>)> = sqlx::query_as(
        "SELECT id, role, content, prompt_tokens FROM message \
         WHERE conversation_id = $1 AND id > $2 ORDER BY id",
    )
    .bind(conv.0)
    .bind(after)
    .fetch_all(pool)
    .await?;
    let messages = rows
        .into_iter()
        .map(|(id, role, content, prompt_tokens)| {
            Ok(StoredMessage {
                id,
                role: Role::from_db_str(&role)?,
                content,
                prompt_tokens,
            })
        })
        .collect::<anyhow::Result<_>>()?;
    Ok(LoadedContext {
        summary: summary.map(
            |(content, covers_through, inserted_after, retained_message_ids)| Summary {
                content,
                covers_through,
                inserted_after,
                retained_message_ids,
            },
        ),
        messages,
    })
}

/// A single row, scoped to its own conversation (F4: a missing id and a
/// row belonging to a DIFFERENT conversation both come back `None` --
/// `read_message` turns either into the same generic error, never
/// distinguishing "wrong conversation" from "never existed").
pub async fn load_message(
    pool: &PgPool,
    conv: ConversationId,
    message_id: i64,
) -> anyhow::Result<Option<StoredMessage>> {
    let row: Option<(i64, String, serde_json::Value, Option<i32>)> = sqlx::query_as(
        "SELECT id, role, content, prompt_tokens FROM message \
         WHERE id = $1 AND conversation_id = $2",
    )
    .bind(message_id)
    .bind(conv.0)
    .fetch_optional(pool)
    .await?;
    row.map(|(id, role, content, prompt_tokens)| {
        Ok(StoredMessage {
            id,
            role: Role::from_db_str(&role)?,
            content,
            prompt_tokens,
        })
    })
    .transpose()
}

/// The `name` field of the assistant `tool_use` block with this id, in
/// THIS conversation -- what `read_message`'s producing-tool
/// re-authorization (F6) resolves before deciding whether a `Tool`-role
/// row is still readable. `content @> $2::jsonb` is jsonb array
/// containment: it matches a `message` row whose `content` array has SOME
/// element containing `{"type": "tool_use", "id": tool_use_id}` as a
/// sub-object, without needing a GIN index for this call volume (scoped to
/// one conversation's assistant rows).
pub async fn find_tool_use_name(
    pool: &PgPool,
    conv: ConversationId,
    tool_use_id: &str,
) -> anyhow::Result<Option<String>> {
    let probe = serde_json::json!([{"type": "tool_use", "id": tool_use_id}]);
    let content: Option<serde_json::Value> = sqlx::query_scalar(
        "SELECT content FROM message WHERE conversation_id = $1 AND role = 'assistant' \
         AND content @> $2::jsonb LIMIT 1",
    )
    .bind(conv.0)
    .bind(&probe)
    .fetch_optional(pool)
    .await?;
    Ok(content.and_then(|c| {
        c.as_array()?
            .iter()
            .find(|b| b["type"] == "tool_use" && b["id"].as_str() == Some(tool_use_id))
            .and_then(|b| b["name"].as_str())
            .map(str::to_string)
    }))
}

/// `false` means another turn already compacted at least this far --
/// never conflated with `Err`, which means the caller itself is wrong:
/// `covers_through` isn't a message of `conv` at all (e.g. an id from a
/// different conversation). A caller bug must not look like a merely-lost
/// race. The same membership check closes the `max(id)` NULL path: once
/// `covers_through` is confirmed to belong to `conv`, that conversation
/// has at least one message, so `(SELECT max(id) FROM message WHERE
/// conversation_id = $1)` below can never be NULL.
///
/// The conversation row lock serialises concurrent inserts so NOT EXISTS
/// cannot pass for both. It is held only for this statement, never across
/// the summarize LLM call.
pub async fn insert_summary_if_newer(
    pool: &PgPool,
    conv: ConversationId,
    content: &str,
    covers_through: i64,
    trigger_estimate: i32,
    retained_message_ids: &[i64],
) -> anyhow::Result<bool> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT id FROM conversation WHERE id = $1 FOR UPDATE")
        .bind(conv.0)
        .fetch_one(&mut *tx)
        .await?;
    let belongs = sqlx::query("SELECT 1 FROM message WHERE id = $1 AND conversation_id = $2")
        .bind(covers_through)
        .bind(conv.0)
        .fetch_optional(&mut *tx)
        .await?;
    if belongs.is_none() {
        anyhow::bail!(
            "covers_through message {covers_through} does not belong to conversation {} -- \
             refusing to summarize past a message from another conversation",
            conv.0
        );
    }
    // See `scrub_nul`'s doc comment: `content` is a TEXT column, same NUL
    // restriction as jsonb.
    let content = scrub_nul_str(content);
    let inserted = sqlx::query(
        "INSERT INTO conversation_summary \
           (conversation_id, content, covers_through_message_id, \
            inserted_after_message_id, trigger_estimate_tokens, retained_message_ids) \
         SELECT $1, $2, $3, (SELECT max(id) FROM message WHERE conversation_id = $1), $4, $5 \
         WHERE NOT EXISTS (SELECT 1 FROM conversation_summary \
                           WHERE conversation_id = $1 AND covers_through_message_id >= $3)",
    )
    .bind(conv.0)
    .bind(content.as_ref())
    .bind(covers_through)
    .bind(trigger_estimate)
    .bind(retained_message_ids)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    tx.commit().await?;
    Ok(inserted)
}

/// One `History` row: a user or assistant message in the store's own shape.
#[derive(Debug, Clone, PartialEq)]
pub struct HistoryRow {
    pub id: i64,
    pub role: String,
    pub content: serde_json::Value,
    pub ts_ms: i64,
    pub native_identity: Option<String>,
}

/// A page of user/assistant rows of the conversation `(channel_instance, conversation_ref)`, NEWEST first, strictly older than
/// `before` (a message id) when given. `None` = no such conversation FOR THIS INSTANCE (another instance's conversation with the
/// same ref is indistinguishable from a missing one). Returns at most `limit` rows plus whether older ones remain. Tool rows are
/// never returned, nor are assistant rows with no text (a tool-call-only turn step).
pub async fn history_page(
    pool: &PgPool,
    channel_instance: &str,
    conversation_ref: &str,
    before: Option<i64>,
    limit: u32,
) -> anyhow::Result<Option<(Vec<HistoryRow>, bool)>> {
    let Some(conv) = load_conversation(pool, channel_instance, conversation_ref).await? else {
        return Ok(None);
    };
    let rows: Vec<(i64, String, serde_json::Value, i64, Option<String>)> = sqlx::query_as(
        "SELECT id, role, content, (extract(epoch FROM created_at) * 1000)::bigint, native_identity \
         FROM message \
         WHERE conversation_id = $1 AND ($2::bigint IS NULL OR id < $2) \
           AND (role = 'user' \
                OR (role = 'assistant' AND (jsonb_typeof(content) = 'string' \
                                            OR content @> '[{\"type\": \"text\"}]'::jsonb))) \
         ORDER BY id DESC LIMIT $3",
    )
    .bind(conv.0)
    .bind(before)
    .bind(i64::from(limit) + 1)
    .fetch_all(pool)
    .await?;
    let more = rows.len() > limit as usize;
    let out = rows
        .into_iter()
        .take(limit as usize)
        .map(|(id, role, content, ts_ms, native_identity)| HistoryRow {
            id,
            role,
            content,
            ts_ms,
            native_identity,
        })
        .collect();
    Ok(Some((out, more)))
}
