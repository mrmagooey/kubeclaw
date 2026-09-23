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

/// A single turn of conversation history, in the LLM-facing shape. This
/// type -- not a store-internal row type -- is what `conversation_history`
/// returns, because the M2a interface contract has the turn loop feed this
/// straight into `CompletionRequest.messages` with no translation step.
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub role: Role,
    pub content: serde_json::Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
    Tool,
}

impl Role {
    fn from_db_str(s: &str) -> anyhow::Result<Role> {
        match s {
            "user" => Ok(Role::User),
            "assistant" => Ok(Role::Assistant),
            "tool" => Ok(Role::Tool),
            other => anyhow::bail!("unknown message role {other:?} in the database"),
        }
    }

    pub fn as_db_str(self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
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

pub async fn append_message(
    pool: &PgPool,
    conv: ConversationId,
    role: &str,
    content: &serde_json::Value,
    prompt_tokens: Option<i32>,
) -> anyhow::Result<i64> {
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO message (conversation_id, role, content, prompt_tokens) \
         VALUES ($1, $2, $3, $4) RETURNING id",
    )
    .bind(conv.0)
    .bind(role)
    .bind(content)
    .bind(prompt_tokens)
    .fetch_one(pool)
    .await?;
    Ok(id)
}

/// Loads what a turn actually prompts with (spec §3): the latest summary
/// (if any) plus every message after the point it was inserted at. With no
/// summary yet, that point is message id 0, so every message comes back --
/// `load_context_without_a_summary_returns_every_message_in_id_order`.
pub async fn load_context(pool: &PgPool, conv: ConversationId) -> anyhow::Result<LoadedContext> {
    let summary: Option<(String, i64, i64)> = sqlx::query_as(
        "SELECT content, covers_through_message_id, inserted_after_message_id \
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
        summary: summary.map(|(content, covers_through, inserted_after)| Summary {
            content,
            covers_through,
            inserted_after,
        }),
        messages,
    })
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
    let inserted = sqlx::query(
        "INSERT INTO conversation_summary \
           (conversation_id, content, covers_through_message_id, \
            inserted_after_message_id, trigger_estimate_tokens) \
         SELECT $1, $2, $3, (SELECT max(id) FROM message WHERE conversation_id = $1), $4 \
         WHERE NOT EXISTS (SELECT 1 FROM conversation_summary \
                           WHERE conversation_id = $1 AND covers_through_message_id >= $3)",
    )
    .bind(conv.0)
    .bind(content)
    .bind(covers_through)
    .bind(trigger_estimate)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    tx.commit().await?;
    Ok(inserted)
}

/// Returns at most `cap` messages, newest last. **Errors, never
/// truncates**, when there are more than `cap` -- M2a spec §2:
/// context-window management is deferred, and "the coordinator caps
/// history and fails loudly; it never silently truncates." A cap breach
/// therefore has to surface as a turn error to the channel, not as a
/// quietly shorter prompt to the LLM.
///
/// The cap is enforced by the fetch itself -- `LIMIT cap + 1` in one query
/// -- rather than a separate `SELECT count(*)` followed by a second fetch.
/// Two queries would leave a window between them for a concurrently
/// appended message (M2a Task 7's scheduled-turn origination and an
/// inbound message can both append to the same conversation) to slip an
/// oversized, unerrored history past the cap check entirely -- exactly the
/// silent-truncation-adjacent failure the cap exists to prevent. A single
/// query has no such window: Postgres evaluates one statement against one
/// snapshot, so the rows returned and the count implied by hitting the
/// `cap + 1` limit are always consistent with each other.
pub async fn conversation_history(
    pool: &PgPool,
    conv: ConversationId,
    cap: usize,
) -> anyhow::Result<Vec<Message>> {
    let limit = cap as i64 + 1;
    let rows: Vec<(String, serde_json::Value)> = sqlx::query_as(
        "SELECT role, content FROM message WHERE conversation_id = $1 \
         ORDER BY created_at ASC, id ASC LIMIT $2",
    )
    .bind(conv.0)
    .bind(limit)
    .fetch_all(pool)
    .await?;

    if rows.len() > cap {
        anyhow::bail!(
            "conversation {} history has more than {cap} messages -- \
             refusing to silently truncate (M2a spec §2)",
            conv.0
        );
    }

    rows.into_iter()
        .map(|(role, content)| {
            Ok(Message {
                role: Role::from_db_str(&role)?,
                content,
            })
        })
        .collect()
}
