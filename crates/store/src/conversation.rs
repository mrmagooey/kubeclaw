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
) -> anyhow::Result<()> {
    sqlx::query("INSERT INTO message (conversation_id, role, content) VALUES ($1, $2, $3)")
        .bind(conv.0)
        .bind(role)
        .bind(content)
        .execute(pool)
        .await?;
    Ok(())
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
