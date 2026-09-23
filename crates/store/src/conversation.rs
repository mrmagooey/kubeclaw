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

/// PostgreSQL cannot store the NUL character (U+0000) in `text` or `jsonb`
/// columns -- both `append_message`'s `content` (jsonb) and
/// `insert_summary_if_newer`'s `content` (text) reject it outright at
/// INSERT time ("unsupported Unicode escape sequence"), which would lose
/// the entire row's content (a tool result, a user message, a summary),
/// not just the offending character. Every caller of either function
/// funnels through this choke point, so replacing U+0000 with U+FFFD (the
/// standard Unicode replacement character) here -- rather than at each of
/// the turn loop's call sites -- is the one place that can't be missed.
/// U+FFFD, not a silent drop: the substitution stays visible in the stored
/// data instead of reading as if the NUL was never there.
///
/// Recurses through every string in the JSON tree -- object values, array
/// items, and (trivially) keys -- since `content` can nest a tool result's
/// own arbitrary JSON arbitrarily deep.
fn scrub_nul(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::String(s) => {
            if s.contains('\u{0}') {
                *s = s.replace('\u{0}', "\u{FFFD}");
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                scrub_nul(item);
            }
        }
        serde_json::Value::Object(map) => {
            // `serde_json::Map` gives no in-place key mutation, so rebuild
            // it -- a key containing a NUL (unusual, but not impossible for
            // model- or tool-supplied JSON) must be scrubbed too.
            let scrubbed: serde_json::Map<String, serde_json::Value> = std::mem::take(map)
                .into_iter()
                .map(|(mut k, mut val)| {
                    if k.contains('\u{0}') {
                        k = k.replace('\u{0}', "\u{FFFD}");
                    }
                    scrub_nul(&mut val);
                    (k, val)
                })
                .collect();
            *map = scrubbed;
        }
        _ => {}
    }
}

/// Same reasoning as `scrub_nul` above, for a plain TEXT column (a
/// summary) instead of a jsonb tree. Borrows unchanged when there is
/// nothing to scrub, so the common case allocates nothing extra.
fn scrub_nul_str(s: &str) -> std::borrow::Cow<'_, str> {
    if s.contains('\u{0}') {
        std::borrow::Cow::Owned(s.replace('\u{0}', "\u{FFFD}"))
    } else {
        std::borrow::Cow::Borrowed(s)
    }
}

pub async fn append_message(
    pool: &PgPool,
    conv: ConversationId,
    role: &str,
    content: &serde_json::Value,
    prompt_tokens: Option<i32>,
) -> anyhow::Result<i64> {
    let mut content = content.clone();
    scrub_nul(&mut content);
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
    // See `scrub_nul`'s doc comment: `content` is a TEXT column, same NUL
    // restriction as jsonb.
    let content = scrub_nul_str(content);
    let inserted = sqlx::query(
        "INSERT INTO conversation_summary \
           (conversation_id, content, covers_through_message_id, \
            inserted_after_message_id, trigger_estimate_tokens) \
         SELECT $1, $2, $3, (SELECT max(id) FROM message WHERE conversation_id = $1), $4 \
         WHERE NOT EXISTS (SELECT 1 FROM conversation_summary \
                           WHERE conversation_id = $1 AND covers_through_message_id >= $3)",
    )
    .bind(conv.0)
    .bind(content.as_ref())
    .bind(covers_through)
    .bind(trigger_estimate)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    tx.commit().await?;
    Ok(inserted)
}

#[cfg(test)]
mod tests {
    use super::{scrub_nul, scrub_nul_str};

    #[test]
    fn scrub_nul_replaces_a_top_level_string() {
        let mut v = serde_json::json!("bad\u{0}data");
        scrub_nul(&mut v);
        assert_eq!(v, serde_json::json!("bad\u{FFFD}data"));
    }

    #[test]
    fn scrub_nul_replaces_nested_object_values_array_items_and_keys() {
        let mut v = serde_json::json!({
            "a\u{0}b": "one\u{0}two",
            "list": ["x\u{0}y", {"nested": "z\u{0}"}],
            "clean": "untouched",
        });
        scrub_nul(&mut v);
        assert_eq!(
            v,
            serde_json::json!({
                "a\u{FFFD}b": "one\u{FFFD}two",
                "list": ["x\u{FFFD}y", {"nested": "z\u{FFFD}"}],
                "clean": "untouched",
            })
        );
    }

    #[test]
    fn scrub_nul_leaves_a_value_with_no_nul_byte_identical() {
        let original = serde_json::json!({
            "type": "tool_result",
            "content": "ordinary text, nothing to scrub",
            "nested": {"list": [1, 2, "three"], "flag": true, "absent": null},
        });
        let mut v = original.clone();
        scrub_nul(&mut v);
        assert_eq!(
            v, original,
            "no NUL byte anywhere -- must round-trip identical"
        );
    }

    #[test]
    fn scrub_nul_str_replaces_and_leaves_clean_text_borrowed() {
        assert_eq!(scrub_nul_str("bad\u{0}data").as_ref(), "bad\u{FFFD}data");
        let clean = "nothing to scrub here";
        assert!(matches!(
            scrub_nul_str(clean),
            std::borrow::Cow::Borrowed(s) if s == clean
        ));
    }
}
