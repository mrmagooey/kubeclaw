use crate::text::{contains_nul, scrub_nul, scrub_nul_str};
use anyhow::Context as _;
use crate::fence::Fence;
use sqlx::PgPool;

/// A conversation's identifier. `Copy` because `uuid::Uuid` is `Copy` and
/// every consuming task (the M2a interface contract) passes this by value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConversationId(pub uuid::Uuid);

#[derive(Debug, Clone, PartialEq, Eq)]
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
/// summaries stay in `conversation_summary` for audit but are never loaded; a retraction (docs/specs/2026-10-30-v2-conversation-context.md
/// section 9) DELETES every summary that covers the retracted row.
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
    /// The verified sender of an inbound user row; `None` for system-written rows, rows from before the column, and anonymous senders.
    pub sender_principal_id: Option<uuid::Uuid>,
    /// The username of `sender_principal_id` when it is set and linked to a real (non-anonymous) principal.
    pub sender_username: Option<String>,
    /// The adapter-attested identity recorded on an inbound user row (unverified); `None` for system-written rows and rows without one.
    pub sender_native_identity: Option<String>,
}

/// What a turn actually prompts with: the latest summary (if any) plus
/// every message after it, per `load_context`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LoadedContext {
    pub summary: Option<Summary>,
    pub messages: Vec<StoredMessage>,
    /// `conversation.retraction_epoch` read BEFORE the messages (so it can only be older than the rows, which makes a racing
    /// summary discard itself, never accept stale content). `insert_summary_if_newer` re-checks it under the row lock.
    pub retraction_epoch: i32,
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

/// Outcome of [`claim_or_load`]: the conversation, or a refusal because another principal owns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Claimed {
    Owned(ConversationRow),
    NotOwned,
    /// `claim` was requested for a NEW conversation but the principal is not `active` (disabled/erased): nothing was inserted.
    PrincipalInactive,
}

/// Atomic create-or-load that enforces ownership (spec D9). One transaction: `INSERT ... ON CONFLICT DO NOTHING
/// RETURNING` with `owner_principal = principal` only when `claim`; if no row came back, `SELECT ... FOR SHARE` the
/// existing row; then compare. It sets the owner ONLY on insert and never rewrites an existing row's owner. A non-NULL
/// owner different from `principal` is `NotOwned` whether or not `claim` is set.
pub async fn claim_or_load(
    pool: &PgPool,
    instance: &str,
    conversation_ref: &str,
    principal: uuid::Uuid,
    claim: bool,
) -> anyhow::Result<Claimed> {
    // A concurrent erase can delete the row between our failed INSERT and our SELECT; retry the pair (bounded).
    for _ in 0..3 {
        let mut tx = pool.begin().await.context("claim_or_load: begin transaction")?;
        // A claim may bind an owner only while the principal is active. FOR SHARE on the user row serialises with
        // the erase's disable (UPDATE): the claim either commits first (and the erase's owned snapshot, taken after
        // the disable, sees it) or sees a non-active user and inserts nothing.
        let claim_ok = if claim {
            let status: Option<String> =
                sqlx::query_scalar(r#"SELECT status FROM "user" WHERE id = $1 FOR SHARE"#)
                    .bind(principal)
                    .fetch_optional(&mut *tx)
                    .await
                    .context("claim_or_load: check principal status")?;
            status.as_deref() == Some("active")
        } else {
            true
        };
        let inserted: Option<uuid::Uuid> = if claim_ok {
            sqlx::query_scalar(
                "INSERT INTO conversation (channel_instance_id, conversation_ref, owner_principal) \
                 VALUES ($1, $2, $3) ON CONFLICT (channel_instance_id, conversation_ref) DO NOTHING RETURNING id",
            )
            .bind(instance)
            .bind(conversation_ref)
            .bind(if claim { Some(principal) } else { None })
            .fetch_optional(&mut *tx)
            .await
            .context("claim_or_load: insert conversation")?
        } else {
            None
        };
        let (id, owner) = match inserted {
            Some(id) => (id, if claim { Some(principal) } else { None }),
            None => {
                let existing: Option<(uuid::Uuid, Option<uuid::Uuid>)> = sqlx::query_as(
                    "SELECT id, owner_principal FROM conversation \
                     WHERE channel_instance_id = $1 AND conversation_ref = $2 FOR SHARE",
                )
                .bind(instance)
                .bind(conversation_ref)
                .fetch_optional(&mut *tx)
                .await
                .context("claim_or_load: load existing conversation")?;
                match existing {
                    Some(x) => x,
                    None if !claim_ok => return Ok(Claimed::PrincipalInactive),
                    None => continue, // deleted in between: try the insert again
                }
            }
        };
        tx.commit().await.context("claim_or_load: commit")?;
        return Ok(match owner {
            Some(o) if o != principal => Claimed::NotOwned,
            _ => Claimed::Owned(ConversationRow {
                id: ConversationId(id),
                channel_instance: instance.to_string(),
                conversation_ref: conversation_ref.to_string(),
            }),
        });
    }
    anyhow::bail!(
        "claim_or_load: gave up after 3 attempts: the conversation was deleted between the insert conflict and the lookup each time"
    )
}

/// Outcome of [`create_api_conversation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiConversation {
    /// A new conversation, owned by the principal and marked DIRECT.
    Created(uuid::Uuid),
    /// A conversation with this `(instance, ref)` already exists (an idempotent retry); nothing was written.
    Existing(uuid::Uuid),
    /// The principal is not `active`: nothing was inserted.
    PrincipalInactive,
}

/// Creates the conversation of an API run: `INSERT ... ON CONFLICT DO NOTHING RETURNING id` with `owner_principal = principal`, only
/// while the principal is `active` (`FOR SHARE` on the user row, as [`claim_or_load`]), then marks it DIRECT. A conflict returns the
/// existing id.
pub async fn create_api_conversation(
    pool: &PgPool,
    instance: &str,
    conversation_ref: &str,
    principal: uuid::Uuid,
) -> anyhow::Result<ApiConversation> {
    let mut tx = pool.begin().await.context("create_api_conversation: begin")?;
    let status: Option<String> = sqlx::query_scalar(r#"SELECT status FROM "user" WHERE id = $1 FOR SHARE"#)
        .bind(principal)
        .fetch_optional(&mut *tx)
        .await
        .context("create_api_conversation: principal status")?;
    let active = status.as_deref() == Some("active");
    let inserted: Option<uuid::Uuid> = if active {
        sqlx::query_scalar(
            "INSERT INTO conversation (channel_instance_id, conversation_ref, owner_principal, kind) VALUES ($1, $2, $3, 1) \
             ON CONFLICT (channel_instance_id, conversation_ref) DO NOTHING RETURNING id",
        )
        .bind(instance)
        .bind(conversation_ref)
        .bind(principal)
        .fetch_optional(&mut *tx)
        .await
        .context("create_api_conversation: insert")?
    } else {
        None
    };
    if let Some(id) = inserted {
        tx.commit().await.context("create_api_conversation: commit")?;
        return Ok(ApiConversation::Created(id));
    }
    let existing: Option<uuid::Uuid> =
        sqlx::query_scalar("SELECT id FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $2")
            .bind(instance)
            .bind(conversation_ref)
            .fetch_optional(&mut *tx)
            .await
            .context("create_api_conversation: load existing")?;
    tx.commit().await.context("create_api_conversation: commit")?;
    Ok(match existing {
        Some(id) => ApiConversation::Existing(id),
        None if !active => ApiConversation::PrincipalInactive,
        // Deleted between the conflict and the read: the caller retries the start.
        None => anyhow::bail!("create_api_conversation: the conversation vanished between the insert conflict and the lookup"),
    })
}

/// Deletes a conversation that no `agent_run` references and no `running` task is anchored to (a start that failed after creating it);
/// plain DELETE, no audit. Returns whether a row went. A conversation with a run is left alone, and so is one a concurrent start's task
/// already uses (the task is created before its run row, so a loser must never remove the winner's conversation in between).
pub async fn delete_orphan(pool: &PgPool, id: uuid::Uuid) -> anyhow::Result<bool> {
    Ok(sqlx::query("DELETE FROM conversation c WHERE c.id = $1 AND NOT EXISTS (SELECT 1 FROM agent_run r WHERE r.conversation_id = c.id) AND NOT EXISTS (SELECT 1 FROM task t WHERE t.conversation_id = c.id AND t.status = 'running')")
        .bind(id)
        .execute(pool)
        .await
        .context("delete_orphan")?
        .rows_affected()
        == 1)
}

/// Records what the adapter said about the conversation, monotonically (spec 4.4): GROUP absorbs, and anything that is not an
/// explicit DIRECT (UNSPECIFIED, GROUP, an unknown number) counts as GROUP, the same fail-closed rule `dm_only` and `/secret` use.
/// One statement, so concurrent Inbounds cannot interleave a read and a write. A missing conversation matches nothing.
pub async fn record_kind(pool: &PgPool, conv: ConversationId, raw_kind: i32) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE conversation \
            SET kind = CASE WHEN $2 = 1 AND kind IS DISTINCT FROM 2 THEN 1 ELSE 2 END \
          WHERE id = $1",
    )
    .bind(conv.0)
    .bind(raw_kind)
    .execute(pool)
    .await
    .context("record_kind")?;
    Ok(())
}

/// Read-only owner lookup for the admission fast path. `None` = no such conversation, or a shared (NULL-owner) one.
pub async fn conversation_owner(
    pool: &PgPool,
    instance: &str,
    conversation_ref: &str,
) -> anyhow::Result<Option<uuid::Uuid>> {
    let owner: Option<Option<uuid::Uuid>> = sqlx::query_scalar(
        "SELECT owner_principal FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $2",
    )
    .bind(instance)
    .bind(conversation_ref)
    .fetch_optional(pool)
    .await?;
    Ok(owner.flatten())
}

#[derive(Debug, Clone)]
pub struct ConversationAdminRow {
    pub id: uuid::Uuid,
    pub instance: String,
    pub conversation_ref: String,
    pub owner_username: Option<String>,
    /// The owner's id and `integration` flag (the user reference of the admin API); `None` for an unowned conversation.
    pub owner_principal: Option<uuid::Uuid>,
    pub owner_integration: Option<bool>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// `conversation.retention_hold` (migration 0094): conversation retention skips a held conversation.
    pub retention_hold: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnerFilter {
    Any,
    None,
    User(uuid::Uuid),
}

type AdminItemTuple = (String, String, Option<String>, Option<uuid::Uuid>, Option<bool>, chrono::DateTime<chrono::Utc>, bool);
type AdminRowTuple = (uuid::Uuid, String, String, Option<String>, Option<uuid::Uuid>, Option<bool>, chrono::DateTime<chrono::Utc>, bool);

/// Admin listing ordered `(created_at, id)` ascending; keyset-paged by `after`. Returns up to `limit` rows.
pub async fn list_conversations(
    pool: &PgPool,
    instance: Option<&str>,
    owner: &OwnerFilter,
    conversation_ref: Option<&str>,
    after: Option<(chrono::DateTime<chrono::Utc>, uuid::Uuid)>,
    limit: i64,
) -> anyhow::Result<Vec<ConversationAdminRow>> {
    let (owner_null, owner_id) = match owner {
        OwnerFilter::Any => (None, None),
        OwnerFilter::None => (Some(true), None),
        OwnerFilter::User(u) => (Some(false), Some(*u)),
    };
    let rows: Vec<AdminRowTuple> = sqlx::query_as(
        r#"SELECT c.id, c.channel_instance_id, c.conversation_ref, u.username, c.owner_principal, u.integration, c.created_at, c.retention_hold
           FROM conversation c LEFT JOIN "user" u ON u.id = c.owner_principal AND u.erased_at IS NULL
           WHERE ($1::text IS NULL OR c.channel_instance_id = $1)
             AND ($2::bool IS NULL OR (c.owner_principal IS NULL) = $2)
             AND ($3::uuid IS NULL OR c.owner_principal = $3)
             AND ($4::text IS NULL OR c.conversation_ref = $4)
             AND ($5::timestamptz IS NULL OR (c.created_at, c.id) > ($5, $6))
           ORDER BY c.created_at, c.id LIMIT $7"#,
    )
    .bind(instance)
    .bind(owner_null)
    .bind(owner_id)
    .bind(conversation_ref)
    .bind(after.map(|a| a.0))
    .bind(after.map(|a| a.1))
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, instance, conversation_ref, owner_username, owner_principal, owner_integration, created_at, retention_hold)| ConversationAdminRow {
            id,
            instance,
            conversation_ref,
            owner_username,
            owner_principal,
            owner_integration,
            created_at,
            retention_hold,
        })
        .collect())
}

/// One conversation as the admin list row shows it, or `None` when the id is unknown.
pub async fn get_conversation_admin(
    pool: &PgPool,
    id: uuid::Uuid,
) -> anyhow::Result<Option<ConversationAdminRow>> {
    let row: Option<AdminItemTuple> = sqlx::query_as(
        r#"SELECT c.channel_instance_id, c.conversation_ref, u.username, c.owner_principal, u.integration, c.created_at, c.retention_hold
           FROM conversation c LEFT JOIN "user" u ON u.id = c.owner_principal AND u.erased_at IS NULL
           WHERE c.id = $1"#,
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(
        |(instance, conversation_ref, owner_username, owner_principal, owner_integration, created_at, retention_hold)| ConversationAdminRow {
            id,
            instance,
            conversation_ref,
            owner_username,
            owner_principal,
            owner_integration,
            created_at,
            retention_hold,
        },
    ))
}

/// Which conversations a retention selection covers (docs/specs/2026-12-01-v2-data-governance.md 6.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope<'a> {
    /// The effective policy of each conversation: its channel instance's `conversation_retention_days`, else the default; optionally
    /// narrowed to one instance.
    Policy(Option<&'a str>),
    /// A hypothetical uniform policy of `n` days for every conversation in scope (per-instance overrides ignored); optionally narrowed
    /// to one instance.
    Days(i32, Option<&'a str>),
}

impl Scope<'_> {
    /// `(uniform days or NULL, instance or NULL)` as the two statement parameters.
    fn binds(&self) -> (Option<i32>, Option<&str>) {
        match *self {
            Scope::Policy(i) => (None, i),
            Scope::Days(n, i) => (Some(n), i),
        }
    }
}

/// A conversation past its retention age.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Idle {
    pub id: uuid::Uuid,
    pub instance: String,
    pub conversation_ref: String,
    /// The newest `message.created_at`, else `conversation.created_at`.
    pub last_activity: chrono::DateTime<chrono::Utc>,
}

/// The candidate set shared by `idle_candidates` and `idle_counts`. Binds: `$1` uniform days (NULL = policy), `$2` default days,
/// `$3` instance (NULL = all). Effective days > 0 and last activity older than that many days. Last activity is served by
/// `message_conversation_idx`; the scan is O(conversations).
const IDLE_FROM: &str = "FROM conversation c \
     JOIN channel_instance ci ON ci.id = c.channel_instance_id \
     CROSS JOIN LATERAL (SELECT COALESCE((SELECT max(m.created_at) FROM message m WHERE m.conversation_id = c.id), c.created_at) AS last_activity) la \
     WHERE ($3::text IS NULL OR c.channel_instance_id = $3) \
       AND COALESCE($1::int, ci.conversation_retention_days, $2::int) > 0 \
       AND la.last_activity < now() - COALESCE($1::int, ci.conversation_retention_days, $2::int) * interval '1 day'";

/// `statement_timeout` of the candidate query (milliseconds).
pub const CANDIDATE_STATEMENT_TIMEOUT_MS: u32 = 60_000;

/// Conversations idle past their retention age, NOT held, oldest first by `(last_activity, id)`; `after` is the keyset cursor (the last
/// row of the previous page) so a conversation a pass skipped is not selected again in the same pass. `default_days` is the deployment
/// default (0 = keep). Spec 6.2.
pub async fn idle_candidates(
    pool: &PgPool,
    default_days: i32,
    scope: Scope<'_>,
    after: Option<(chrono::DateTime<chrono::Utc>, uuid::Uuid)>,
    limit: i64,
) -> anyhow::Result<Vec<Idle>> {
    let (days, instance) = scope.binds();
    // The candidate query scans message maxima per conversation: bound it (errata E5) so a huge first backlog cannot hold a
    // connection for minutes; a timeout is an error of this pass (the next pass retries, and each pass drains at most 500).
    let mut tx = pool.begin().await.context("idle_candidates: begin")?;
    sqlx::query(&format!("SET LOCAL statement_timeout = {}", CANDIDATE_STATEMENT_TIMEOUT_MS))
        .execute(&mut *tx)
        .await
        .context("idle_candidates: set statement_timeout")?;
    let rows: Vec<(uuid::Uuid, String, String, chrono::DateTime<chrono::Utc>)> = sqlx::query_as(&format!(
        "SELECT c.id, c.channel_instance_id, c.conversation_ref, la.last_activity {IDLE_FROM} \
           AND NOT c.retention_hold \
           AND ($4::timestamptz IS NULL OR (la.last_activity, c.id) > ($4, $5)) \
         ORDER BY la.last_activity, c.id LIMIT $6"
    ))
    .bind(days)
    .bind(default_days)
    .bind(instance)
    .bind(after.map(|a| a.0))
    .bind(after.map(|a| a.1))
    .bind(limit)
    .fetch_all(&mut *tx)
    .await
    .context("idle_candidates")?;
    tx.commit().await.context("idle_candidates: commit")?;
    Ok(rows
        .into_iter()
        .map(|(id, instance, conversation_ref, last_activity)| Idle { id, instance, conversation_ref, last_activity })
        .collect())
}

/// What the retention preview reports for one scope (spec 6.5): `total` counts idle conversations past the cutoff INCLUDING held ones,
/// `held` the held ones; the two timestamps range over the NOT held ones (`total - held` conversations; `None` when there are none).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdleCounts {
    pub total: i64,
    pub held: i64,
    pub oldest: Option<chrono::DateTime<chrono::Utc>>,
    pub newest: Option<chrono::DateTime<chrono::Utc>>,
}

/// `idle_candidates`' predicate, counted. Spec 6.2 and 6.5.
pub async fn idle_counts(pool: &PgPool, default_days: i32, scope: Scope<'_>) -> anyhow::Result<IdleCounts> {
    let (days, instance) = scope.binds();
    let (total, held, oldest, newest): (i64, i64, Option<chrono::DateTime<chrono::Utc>>, Option<chrono::DateTime<chrono::Utc>>) =
        sqlx::query_as(&format!(
            "SELECT count(*), count(*) FILTER (WHERE c.retention_hold), \
                    min(la.last_activity) FILTER (WHERE NOT c.retention_hold), max(la.last_activity) FILTER (WHERE NOT c.retention_hold) \
             {IDLE_FROM}"
        ))
        .bind(days)
        .bind(default_days)
        .bind(instance)
        .fetch_one(pool)
        .await
        .context("idle_counts")?;
    Ok(IdleCounts { total, held, oldest, newest })
}

/// Whether the conversation has work retention must not destroy (spec 6.3 step 3): a pending `approval_request` for its instance and
/// ref, a running task, an `agent_run` that is not terminal (`pending`, `running`, `waiting`; the `agent_run_status_check` set of
/// migration 0078), a live schedule (`cancelled_at` and `failed_reason` both NULL and a finite `next_fire_at`, a fired one-shot being retired at `infinity`: the erase would cancel it and a reminder months away would never fire), or a durable `turn` row that is not `ended` (`queued` or `running`; never a `maintenance` row, which is the caller's own slot), matched by `conversation_id` AND by the
/// (instance, ref) pair: a queued inbound row has no `conversation_id` yet, and a row of another or a dead process is invisible to this
/// process's in-memory turn control. Deleting such a row would drop a queued message's text and the resume record of a cut turn. The caller holds the conversation's turn slot. A read error is an `Err`: the caller skips the conversation.
pub async fn has_open_work(pool: &PgPool, id: uuid::Uuid) -> anyhow::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM approval_request a JOIN conversation c ON c.id = $1 \
                        WHERE a.channel_instance = c.channel_instance_id AND a.conversation_ref = c.conversation_ref AND a.state = 'pending') \
             OR EXISTS (SELECT 1 FROM task WHERE conversation_id = $1 AND status = 'running') \
             OR EXISTS (SELECT 1 FROM agent_run WHERE conversation_id = $1 AND status IN ('pending', 'running', 'waiting')) \
             OR EXISTS (SELECT 1 FROM turn t JOIN conversation c ON c.id = $1 \
                        WHERE t.state <> 'ended' AND t.kind <> 'maintenance' AND (t.conversation_id = $1 \
                              OR (t.channel_instance_id = c.channel_instance_id AND t.conversation_ref = c.conversation_ref))) \
             OR EXISTS (SELECT 1 FROM schedule s JOIN conversation c ON c.id = $1 \
                        WHERE s.channel_instance_id = c.channel_instance_id AND s.conversation_ref = c.conversation_ref \
                          AND s.cancelled_at IS NULL AND s.failed_reason IS NULL AND s.next_fire_at < 'infinity'::timestamptz)",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .context("has_open_work")
}

/// The outcome of `set_hold`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetHold {
    NotFound,
    /// The flag already had this value: nothing written, no audit row.
    Unchanged,
    Changed,
}

/// Sets `conversation.retention_hold` (spec 6.4). A change writes one audit row in the same transaction (principal `actor`, verb `admin`,
/// resource `conversation:<uuid>`, `via` `'admin'`, reason `retention_hold <old> -> <new>`); an idempotent call writes none.
pub async fn set_hold(pool: &PgPool, id: uuid::Uuid, hold: bool, actor: crate::PrincipalId) -> anyhow::Result<SetHold> {
    let mut tx = pool.begin().await.context("set_hold: begin")?;
    let old: Option<bool> = sqlx::query_scalar("SELECT retention_hold FROM conversation WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .context("set_hold: lock")?;
    let Some(old) = old else {
        return Ok(SetHold::NotFound);
    };
    if old == hold {
        return Ok(SetHold::Unchanged);
    }
    sqlx::query("UPDATE conversation SET retention_hold = $2 WHERE id = $1")
        .bind(id)
        .bind(hold)
        .execute(&mut *tx)
        .await
        .context("set_hold: update")?;
    sqlx::query(
        "INSERT INTO authz_audit (principal, verb, resource, verdict, reason, via, created_at) \
         VALUES ($1, 'admin', $2, 'allow', $3, 'admin', now())",
    )
    .bind(actor.0)
    .bind(format!("conversation:{id}"))
    .bind(format!("retention_hold {old} -> {hold}"))
    .execute(&mut *tx)
    .await
    .context("set_hold: audit")?;
    tx.commit().await.context("set_hold: commit")?;
    Ok(SetHold::Changed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetOwner {
    Set,
    AlreadyOwned,
    NotFound,
    /// The conversation's channel instance does not verify with `oidc_jwt`: ownership never binds there.
    NotOidc,
    /// The target user is no longer `active` (disabled/erased between the route's check and the bind).
    OwnerInactive,
}

/// Binds a NULL-owner conversation to `owner` (D16): never a transfer. Audited with the old (NULL) and new owner.
pub async fn set_owner(pool: &PgPool, id: uuid::Uuid, owner: uuid::Uuid, actor: uuid::Uuid) -> anyhow::Result<SetOwner> {
    let mut tx = pool.begin().await?;
    let row: Option<(Option<uuid::Uuid>, String)> = sqlx::query_as(
        "SELECT c.owner_principal, m.verification FROM conversation c \
         JOIN channel_instance i ON i.id = c.channel_instance_id \
         JOIN channel_manifest m ON m.type = i.type \
         WHERE c.id = $1 FOR UPDATE OF c",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    match row {
        None => return Ok(SetOwner::NotFound),
        Some((Some(_), _)) => return Ok(SetOwner::AlreadyOwned),
        Some((None, v)) if v != "oidc_jwt" => return Ok(SetOwner::NotOidc),
        Some((None, _)) => {}
    }
    // Checked under FOR SHARE in this transaction so a concurrent disable+erase cannot slip between check and bind.
    let status: Option<String> = sqlx::query_scalar(r#"SELECT status FROM "user" WHERE id = $1 FOR SHARE"#)
        .bind(owner)
        .fetch_optional(&mut *tx)
        .await?;
    if status.as_deref() != Some("active") {
        return Ok(SetOwner::OwnerInactive);
    }
    sqlx::query("UPDATE conversation SET owner_principal = $2 WHERE id = $1")
        .bind(id)
        .bind(owner)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO authz_audit (principal, verb, resource, verdict, reason, via, created_at) \
         VALUES ($1, 'admin', $2, 'allow', $3, 'admin', now())",
    )
    .bind(actor)
    .bind(format!("conversation:{id}"))
    .bind(format!("conversation owner set: old=NULL new={owner}"))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(SetOwner::Set)
}

/// Whether `conversation` holds no message row yet: the pre-insert form of "this is the first turn" (guard-hooks spec 7.2).
pub async fn has_no_messages(pool: &PgPool, conversation: ConversationId) -> anyhow::Result<bool> {
    let empty: bool = sqlx::query_scalar("SELECT NOT EXISTS (SELECT 1 FROM message WHERE conversation_id = $1)")
        .bind(conversation.0)
        .fetch_one(pool)
        .await
        .context("checking whether the conversation has no messages")?;
    Ok(empty)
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
    append_message_fenced(pool, conv, role, content, prompt_tokens, native_identity, None).await
}

/// An adapter-supplied native identity as it may be stored: neither marker (erased sender, identity-less anonymous sender) is ever
/// written from an adapter value (it would make a live sender read as an erased or anonymous one), so it is stored as absent.
fn storable_adapter_identity(native: Option<&str>) -> Option<&str> {
    native.filter(|n| *n != crate::ERASED_NATIVE_IDENTITY && *n != crate::ANONYMOUS_NATIVE_IDENTITY)
}

/// [`append_message_from`] for a write attributed to a turn: with `Some(fence)` the insert runs in a transaction that starts with
/// [`fence`](crate::fence::fence), so a stale owner or execution writes nothing and fails `Fenced` (`is_fenced`). `None` is "not a
/// turn write": no transaction, the old behaviour (admin and test callers).
pub async fn append_message_fenced(
    pool: &PgPool,
    conv: ConversationId,
    role: &str,
    content: &serde_json::Value,
    prompt_tokens: Option<i32>,
    native_identity: Option<&str>,
    fence: Option<&Fence>,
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
    let insert = sqlx::query_scalar(
        "INSERT INTO message (conversation_id, role, content, prompt_tokens, native_identity) \
         VALUES ($1, $2, $3, $4, $5) RETURNING id",
    )
    .bind(conv.0)
    .bind(role)
    .bind(content)
    .bind(prompt_tokens)
    .bind(storable_adapter_identity(native_identity));
    let Some(f) = fence else {
        return Ok(insert.fetch_one(pool).await?);
    };
    let mut tx = crate::fence::begin_guarded(pool, Some(f)).await?;
    let id: i64 = insert.fetch_one(&mut *tx).await?;
    tx.commit().await?;
    Ok(id)
}

/// A covered turn's final step (hook-extensions spec 4.4), in ONE transaction: puts each held assistant row's full content back
/// (`restores`: row id, content with its text block), then inserts the final assistant row and returns its id. A restore only
/// touches an `assistant` row of `conv` (anything else, or a row erased meanwhile, updates zero rows and is not an error). Both
/// steps scrub NUL like `append_message`; a failed insert rolls the restores back. `delivered_summary` (summary reply mode) is
/// stored on the final row in the same transaction.
pub async fn finish_assistant_rows(
    pool: &PgPool,
    conv: ConversationId,
    restores: &[(i64, serde_json::Value)],
    final_content: &serde_json::Value,
    prompt_tokens: Option<i32>,
    delivered_summary: Option<&str>,
    fence: Option<&Fence>,
) -> anyhow::Result<i64> {
    fn scrubbed(v: &serde_json::Value) -> std::borrow::Cow<'_, serde_json::Value> {
        if contains_nul(v) {
            let mut owned = v.clone();
            scrub_nul(&mut owned);
            std::borrow::Cow::Owned(owned)
        } else {
            std::borrow::Cow::Borrowed(v)
        }
    }
    let mut tx = crate::fence::begin_guarded(pool, fence).await?;
    for (id, content) in restores {
        sqlx::query(
            "UPDATE message SET content = $2, delivered_summary = NULL WHERE id = $1 AND conversation_id = $3 AND role = 'assistant'",
        )
        .bind(id)
        .bind(&*scrubbed(content))
        .bind(conv.0)
        .execute(&mut *tx)
        .await?;
    }
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO message (conversation_id, role, content, prompt_tokens, delivered_summary) \
         VALUES ($1, 'assistant', $2, $3, $4) RETURNING id",
    )
    .bind(conv.0)
    .bind(&*scrubbed(final_content))
    .bind(prompt_tokens)
    .bind(delivered_summary.map(scrub_nul_str).as_deref())
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

/// Records the summary delivered for the final assistant row `message_id` of `conv` (summary reply mode, migration 0085); returns
/// whether a row was updated. A summary set on an interim row (one with `tool_use`) is harmless: History excludes such rows by
/// the `tool_use` filter in every mode below narrated. Only an `assistant` row of `conv` that is not retracted is touched.
pub async fn set_delivered_summary(
    pool: &PgPool,
    conv: ConversationId,
    message_id: i64,
    summary: &str,
    fence: Option<&Fence>,
) -> anyhow::Result<bool> {
    let summary = scrub_nul_str(summary);
    let mut tx = crate::fence::begin_guarded(pool, fence).await?;
    let n = sqlx::query(
        "UPDATE message SET delivered_summary = $3 \
         WHERE id = $1 AND conversation_id = $2 AND role = 'assistant' AND retracted_at IS NULL",
    )
    .bind(message_id)
    .bind(conv.0)
    .bind(&*summary)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok(n == 1)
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
    // No native id: no advisory lock and no pending lookup, so the conversation ref is never read.
    append_user_row(
        pool,
        NewUserRow {
            conversation: conv,
            instance: channel_instance_id,
            conversation_ref: "",
            content,
            attachment_shas,
            native_identity,
            anonymous_inbound: false,
            sender_principal: None,
            native_message_id: None,
            retained: &[],
        },
    )
    .await
}

/// One USER row to append (spec 6, 7.3, 8). The only user-row append `persist_user_row` uses, with or without attachments and
/// with or without the adapter's native id; `append_message_from` and `append_user_message_with_attachments` stay for assistant,
/// tool and test callers.
pub struct NewUserRow<'a> {
    pub conversation: ConversationId,
    pub instance: &'a str,
    pub conversation_ref: &'a str,
    pub content: &'a serde_json::Value,
    /// The sha256 of each `kubeclaw_attachment` block, in block order (`ord`); empty for a plain-text row.
    pub attachment_shas: &'a [String],
    pub native_identity: Option<&'a str>,
    /// Set for an inbound row of the anonymous principal that is not capability-started: when the row also carries no verified sender
    /// and no adapter identity, [`crate::ANONYMOUS_NATIVE_IDENTITY`] is stored in place of the missing identity.
    pub anonymous_inbound: bool,
    /// The principal the channel layer resolved for the sender. Stored as NULL when absent or [`crate::ANONYMOUS_PRINCIPAL`]: the column
    /// holds verified senders only, and the shared anonymous id must never read back as a verified identity.
    pub sender_principal: Option<uuid::Uuid>,
    /// Stored only when [`valid_native_message_id`] (else NULL, the row is still stored); matched against `pending_retraction` only
    /// when `conversation_ref` is also [`valid_retraction_ref`] (an invalid ref can never have a pending row).
    pub native_message_id: Option<&'a str>,
    /// The text `on_attachment` hooks retained for some of the attachments, by `ord` (docs/specs/2026-11-08-v2-retained-attachment-text.md
    /// D11): written by the same insert that binds the attachment, in this transaction. Empty for a plain-text row.
    pub retained: &'a [crate::attachment::RetainedText],
}

/// Appends the user row in ONE transaction and returns its id. With a valid native id AND a valid ref the transaction first takes
/// the messages advisory lock (the same key `retract_message` takes, validated before the lock for the same reason) and consumes a
/// matching, unexpired `pending_retraction` row; when one matched it takes the conversation row `FOR UPDATE` BEFORE inserting the
/// row or locking any blob (the order `inject_result` and `inject_group_results` use: conversation, then blobs; locking it after
/// the insert and the blob binding would upgrade KEY SHARE while holding blob locks and deadlock with them), inserts, binds, then
/// runs the tombstone routine on the new row: the message is stored already retracted, the caller still gets its id and the
/// in-flight turn continues. Otherwise it is a plain insert that never takes a conversation lock stronger than the FK's KEY SHARE.
pub async fn append_user_row(pool: &PgPool, row: NewUserRow<'_>) -> anyhow::Result<i64> {
    append_user_row_for_turn(pool, row, None).await
}

/// [`append_user_row`] for a turn that has a durable `turn` row (docs/specs/2026-11-30-v2-durable-turns.md T12): the row's inbound
/// payload is nulled in the SAME transaction as the insert, so the text is never kept twice. A `turn_id` with no row (or an already
/// nulled payload) changes nothing.
///
/// docs/specs/2026-12-01-v2-turn-resume.md section 6 item 2: in the same transaction the turn's `resume` record gets phase `input`,
/// `input_last_id` and `user_message_id` (the new row), `started_via`, and for an inbound turn the origin fields copied from the row's
/// own payload (read `FOR UPDATE` just before it is nulled). A turn id with no `running` row records nothing.
///
/// The fence is the turn's own (`turn.fence()`), carried by the `merge_resume` and `null_payload` writes in this transaction: a turn another
/// process took over fails `Fenced` there and the whole transaction (user row, blob binds, tombstone) rolls back. No `FOR SHARE` fence comes
/// first: those writes take the row `FOR NO KEY UPDATE`, and upgrading from SHARE while a taker waits would deadlock (40P01).
pub async fn append_user_row_for_turn(pool: &PgPool, row: NewUserRow<'_>, turn: Option<crate::turn::TurnLink>) -> anyhow::Result<i64> {
    let scrubbed;
    let content = if contains_nul(row.content) {
        let mut owned = row.content.clone();
        scrub_nul(&mut owned);
        scrubbed = owned;
        &scrubbed
    } else {
        row.content
    };
    let native_id = row.native_message_id.filter(|id| valid_native_message_id(id));
    let conv = row.conversation.0;
    let mut tx = pool.begin().await.context("append_user_row: begin")?;
    let mut matched = false;
    if let Some(nid) = native_id.filter(|_| valid_retraction_ref(row.conversation_ref)) {
        lock_messages(&mut tx, row.instance, row.conversation_ref).await?;
        matched = sqlx::query_scalar::<_, i32>(
            "DELETE FROM pending_retraction \
              WHERE channel_instance_id = $1 AND conversation_ref = $2 AND native_message_id = $3 \
                AND created_at > now() - interval '24 hours' RETURNING 1",
        )
        .bind(row.instance)
        .bind(row.conversation_ref)
        .bind(nid)
        .fetch_optional(&mut *tx)
        .await
        .context("append_user_row: consume the pending retraction")?
        .is_some();
        if matched {
            // Lock order: conversation here, the turn row later (`record_input`); `insert_summary_if_newer` goes turn row, then
            // conversation. They cannot overlap for one turn (see its doc): the user row is appended before the body that summarises.
            sqlx::query("SELECT 1 FROM conversation WHERE id = $1 FOR UPDATE")
                .bind(conv)
                .fetch_one(&mut *tx)
                .await
                .context("append_user_row: lock the conversation")?;
        }
    }
    let stored_identity = storable_adapter_identity(row.native_identity);
    let stored_principal = row.sender_principal.filter(|p| *p != crate::ANONYMOUS_PRINCIPAL);
    let identity = match (row.anonymous_inbound, stored_principal, stored_identity) {
        (true, None, None) => Some(crate::ANONYMOUS_NATIVE_IDENTITY),
        (_, _, i) => i,
    };
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO message (conversation_id, role, content, prompt_tokens, native_identity, native_message_id, sender_principal_id) \
         VALUES ($1, 'user', $2, NULL, $3, $4, $5) RETURNING id",
    )
    .bind(conv)
    .bind(content)
    .bind(identity)
    .bind(native_id)
    .bind(stored_principal)
    .fetch_one(&mut *tx)
    .await?;
    if !row.attachment_shas.is_empty() {
        // not wrapped in `.context(..)`: a `BlobGone` must still downcast at the caller
        crate::attachment::bind_attachments_retained(&mut tx, id, row.instance, row.attachment_shas, row.retained).await?;
    }
    if matched {
        tombstone_row(&mut tx, row.instance, conv, id).await?;
        audit_retraction(&mut tx, row.instance, format!("conversation:{conv}"), "message_retracted").await?;
    }
    if let Some(turn) = turn {
        record_input(&mut tx, &turn, id).await?;
    }
    tx.commit().await.context("append_user_row: commit")?;
    Ok(id)
}

/// The turn-side half of [`append_user_row_for_turn`], in the caller's transaction: records the turn's `resume` phase `input` (with the
/// new row's id, `started_via` and, for an inbound turn, the origin fields copied from the row's payload, read `FOR UPDATE` just before
/// it is nulled) and nulls the payload. Both writes carry the turn's fence: a turn another process took over fails `Fenced` and the
/// caller's transaction rolls back.
async fn record_input(tx: &mut sqlx::PgConnection, turn: &crate::turn::TurnLink, id: i64) -> anyhow::Result<()> {
    let mut patch = crate::turn::ResumePatch {
        phase: Some(crate::turn::ResumePhase::Input),
        input_last_id: Some(id),
        user_message_id: Some(id),
        started_via: turn.started_via.clone(),
        ..Default::default()
    };
    if turn.kind == crate::turn::TurnKind::Inbound {
        let payload: Option<serde_json::Value> = sqlx::query_scalar("SELECT payload FROM turn WHERE id = $1 FOR UPDATE")
            .bind(turn.id)
            .fetch_optional(&mut *tx)
            .await
            .context("append_user_row: read the turn payload")?
            .flatten();
        if let Some(p) = payload {
            let text = |k: &str| p.get(k).and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(str::to_string);
            patch.direct = p.get("direct").and_then(|v| v.as_bool());
            patch.conversation_kind = p.get("conversation_kind").and_then(|v| v.as_i64()).and_then(|v| i32::try_from(v).ok());
            patch.native_identity = text("native_identity");
            patch.native_message_id = text("native_message_id");
            patch.owner_anon_subject = text("owner_anon_subject");
            patch.weak_sender = text("weak_sender");
        }
    }
    let recorded = crate::turn::merge_resume(&mut *tx, &turn.fence(), &patch).await.context("append_user_row: record the turn resume state")?;
    if !recorded {
        // No `running` row: the turn runs without a durable record and cannot be resumed after a restart.
        tracing::warn!(turn_id = %turn.id, "append_user_row: no running turn row to record the resume state on; the turn is not resumable");
    }
    crate::turn::null_payload(&mut *tx, &turn.fence()).await.context("append_user_row: null the turn payload")?;

    Ok(())
}

/// One raw `message` row after a turn's input, for resume (docs/specs/2026-12-01-v2-turn-resume.md 10.2): the row as stored, including
/// `delivered_summary` (summary reply mode) and whether it was retracted.
#[derive(Debug, Clone, PartialEq)]
pub struct TailMessage {
    pub id: i64,
    pub role: Role,
    pub content: serde_json::Value,
    pub delivered_summary: Option<String>,
    pub retracted: bool,
    /// When the row was stored (resume pairs a dangling call with the approval rows raised after it).
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// The raw `message` rows of `conversation` with `id > after_id`, in id order. Not `load_context`: a compaction summary could hide
/// them. Tool and assistant rows are never retracted; the flag is for completeness.
pub async fn messages_after(pool: &PgPool, conversation: ConversationId, after_id: i64) -> anyhow::Result<Vec<TailMessage>> {
    type Row = (i64, String, serde_json::Value, Option<String>, bool, chrono::DateTime<chrono::Utc>);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT id, role, content, delivered_summary, retracted_at IS NOT NULL, created_at FROM message \
         WHERE conversation_id = $1 AND id > $2 ORDER BY id",
    )
    .bind(conversation.0)
    .bind(after_id)
    .fetch_all(pool)
    .await?;
    rows.into_iter()
        .map(|(id, role, content, delivered_summary, retracted, created_at)| {
            Ok(TailMessage { id, role: Role::from_db_str(&role)?, content, delivered_summary, retracted, created_at })
        })
        .collect()
}

/// What `message` says about one id of a conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageState {
    /// No such row in that conversation.
    Absent,
    /// The row exists and was tombstoned (`retracted_at` set).
    Retracted,
    Present,
}

/// Whether row `id` of `conversation` exists and whether it was retracted.
pub async fn message_state(pool: &PgPool, conversation: ConversationId, id: i64) -> anyhow::Result<MessageState> {
    let r: Option<bool> = sqlx::query_scalar("SELECT retracted_at IS NOT NULL FROM message WHERE conversation_id = $1 AND id = $2")
        .bind(conversation.0)
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(match r {
        None => MessageState::Absent,
        Some(true) => MessageState::Retracted,
        Some(false) => MessageState::Present,
    })
}

/// Whether the conversation has a `user` row with an id above `id` (the conversation moved on after a turn's input: spec 8.3).
pub async fn has_user_row_after(pool: &PgPool, conversation: ConversationId, id: i64) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM message WHERE conversation_id = $1 AND role = 'user' AND id > $2)",
    )
    .bind(conversation.0)
    .bind(id)
    .fetch_one(pool)
    .await?)
}

/// Whether the conversation has NO message row with an id below `id` (`first_turn` of a resumed turn: no message before its input).
pub async fn has_no_messages_before(pool: &PgPool, conversation: ConversationId, id: i64) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar("SELECT NOT EXISTS (SELECT 1 FROM message WHERE conversation_id = $1 AND id < $2)")
        .bind(conversation.0)
        .bind(id)
        .fetch_one(pool)
        .await?)
}

/// Loads what a turn actually prompts with (spec §3): the latest summary
/// (if any) plus every message after the point it was inserted at. With no
/// summary yet, that point is message id 0, so every message comes back --
/// `load_context_without_a_summary_returns_every_message_in_id_order`.
pub async fn load_context(pool: &PgPool, conv: ConversationId) -> anyhow::Result<LoadedContext> {
    // The epoch FIRST (spec 8): reading it before the rows can only make it older than what the rows show.
    let retraction_epoch: i32 = sqlx::query_scalar("SELECT retraction_epoch FROM conversation WHERE id = $1")
        .bind(conv.0)
        .fetch_optional(pool)
        .await?
        .unwrap_or(0);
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
    let rows: Vec<StoredRow> = sqlx::query_as(&format!(
        "SELECT {STORED_COLUMNS} FROM message m {STORED_JOIN} WHERE m.conversation_id = $1 AND m.id > $2 ORDER BY m.id"
    ))
    .bind(conv.0)
    .bind(after)
    .fetch_all(pool)
    .await?;
    let messages = rows.into_iter().map(stored_message).collect::<anyhow::Result<_>>()?;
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
        retraction_epoch,
    })
}

/// One sender of a conversation's user rows: the stored principal (never the anonymous principal) and adapter identity, and the
/// lowest and highest row id they appear on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SenderGroupRow {
    pub principal: Option<uuid::Uuid>,
    pub identity: Option<String>,
    pub first_id: i64,
    pub last_id: i64,
}

/// The most groups [`summarised_sender_groups`] reports; one more row than this means "too many to list". A system row group (no
/// principal, no identity) counts as a row, so 1000 real senders plus it also read as too many: harmless, labels apply.
pub const SUMMARISED_SENDERS_MAX: usize = 1000;

/// The distinct senders of the user rows up to and including `through_id` (the rows a summary folded away), one group per distinct
/// (principal, identity) pair with its lowest and highest row id. One statement over `message_conversation_id_idx`, no lock. The
/// anonymous principal is read as no principal, as [`stored_message`] does. At most `SUMMARISED_SENDERS_MAX + 1` rows come back: one
/// more than the maximum means the conversation has more senders than that.
pub async fn summarised_sender_groups(
    pool: &PgPool,
    conv: ConversationId,
    through_id: i64,
) -> anyhow::Result<Vec<SenderGroupRow>> {
    let rows: Vec<(Option<uuid::Uuid>, Option<String>, i64, i64)> = sqlx::query_as(
        "SELECT NULLIF(sender_principal_id, $3), native_identity, MIN(id), MAX(id) FROM message \
         WHERE conversation_id = $1 AND role = 'user' AND id <= $2 \
         GROUP BY 1, 2 LIMIT 1001",
    )
    .bind(conv.0)
    .bind(through_id)
    .bind(crate::ANONYMOUS_PRINCIPAL)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(principal, identity, first_id, last_id)| SenderGroupRow {
            principal,
            identity,
            first_id,
            last_id,
        })
        .collect())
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
    let row: Option<StoredRow> = sqlx::query_as(&format!(
        "SELECT {STORED_COLUMNS} FROM message m {STORED_JOIN} WHERE m.id = $1 AND m.conversation_id = $2"
    ))
    .bind(message_id)
    .bind(conv.0)
    .fetch_optional(pool)
    .await?;
    row.map(stored_message).transpose()
}

type StoredRow = (i64, String, serde_json::Value, Option<i32>, bool, Option<uuid::Uuid>, Option<String>, Option<String>);

const STORED_COLUMNS: &str = "m.id, m.role, m.content, m.prompt_tokens, m.retracted_at IS NOT NULL, m.sender_principal_id, u.username, m.native_identity";

/// The sender's username comes from the stored verified principal only, and never for the anonymous principal.
const STORED_JOIN: &str = "LEFT JOIN \"user\" u ON u.id = m.sender_principal_id AND u.id <> '00000000-0000-0000-0000-000000000001'";

fn stored_message((id, role, content, prompt_tokens, retracted, sender, username, native): StoredRow) -> anyhow::Result<StoredMessage> {
    let role = Role::from_db_str(&role)?;
    // The anonymous principal is never a verified sender, even if a row somehow holds it.
    let sender_principal_id = sender.filter(|p| *p != crate::ANONYMOUS_PRINCIPAL);
    Ok(StoredMessage {
        id,
        role,
        content: placeholder_if(retracted, role, content),
        prompt_tokens,
        sender_principal_id,
        sender_username: sender_principal_id.and(username),
        sender_native_identity: native,
    })
}

/// A tombstoned USER row reads as the placeholder (D8); every other row is returned as stored.
fn placeholder_if(retracted: bool, role: Role, content: serde_json::Value) -> serde_json::Value {
    if retracted && role == Role::User {
        serde_json::json!(RETRACTED_PLACEHOLDER)
    } else {
        content
    }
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

/// `false` means another turn already compacted at least this far, or the retraction epoch moved since `expected_epoch` was
/// read (the summary is stale) --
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
///
/// Lock order (pinned): with a fence, the TURN row first (`begin_guarded`'s `FOR SHARE`), then the CONVERSATION row. The retraction
/// branch of [`append_user_row_for_turn`] takes them the other way round (conversation, then the turn row through `record_input`). The
/// two cannot run concurrently for one turn today: the user row is appended before the turn's body starts and a summary is written only
/// from the body, in the same task; and another turn of the conversation holds a different turn row. A new caller that could overlap
/// them for one turn would deadlock (40P01) and must take the turn row first.
#[allow(clippy::too_many_arguments)] // the turn's fence is the eighth
pub async fn insert_summary_if_newer(
    pool: &PgPool,
    conv: ConversationId,
    content: &str,
    covers_through: i64,
    trigger_estimate: i32,
    retained_message_ids: &[i64],
    expected_epoch: i32,
    fence: Option<&Fence>,
) -> anyhow::Result<bool> {
    let mut tx = crate::fence::begin_guarded(pool, fence).await?;
    let epoch: i32 = sqlx::query_scalar("SELECT retraction_epoch FROM conversation WHERE id = $1 FOR UPDATE")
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
    if epoch != expected_epoch {
        // A tombstone committed after the caller read the context: its covering summaries are already deleted and this one was
        // computed from the pre-retraction text. Dropping `tx` rolls back; nothing was written.
        return Ok(false);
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

// ---------------------------------------------------------------------------------------------------------------------------
// Message retraction (docs/specs/2026-10-30-v2-conversation-context.md sections 7-9)
// ---------------------------------------------------------------------------------------------------------------------------

/// What the model, `read_message` and `History` consumers see in place of a retracted user message (D8). The stored content of a
/// tombstone is the empty JSON string; the placeholder is applied at read time by `load_context` and `load_message`.
pub const RETRACTED_PLACEHOLDER: &str = "[message retracted by the sender]";

/// A `native_message_id` is stored or matched only up to this many BYTES: it is a btree key in `message_native_message_idx` and in
/// the `pending_retraction` primary key, so an unbounded adapter-supplied value must not be able to fail a turn.
pub const MAX_NATIVE_MESSAGE_ID_BYTES: usize = 256;

/// Non-empty, at most [`MAX_NATIVE_MESSAGE_ID_BYTES`] bytes, no NUL (Postgres `text` rejects U+0000, which would turn an adapter-
/// supplied id into a failed INSERT).
pub fn valid_native_message_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_NATIVE_MESSAGE_ID_BYTES && !id.contains('\0')
}

/// The bound the coordinator applies to `Inbound.conversation_ref` (`channel::MAX_CONVERSATION_REF_BYTES`, 512; `check_conversation_ref`:
/// 1 to 512 bytes, no NUL). A retraction naming anything else cannot match a stored conversation, and an oversize ref in the
/// `pending_retraction` primary key would fail the INSERT (a btree row limit), so it is `Ignored` and audited instead.
pub const MAX_RETRACTION_REF_BYTES: usize = 512;

pub fn valid_retraction_ref(conversation_ref: &str) -> bool {
    !conversation_ref.is_empty() && conversation_ref.len() <= MAX_RETRACTION_REF_BYTES && !conversation_ref.contains('\0')
}

/// The advisory-lock key serialising `retract_message` and the append of a user row that carries a native id. The length prefix
/// keeps `("a", "b:c")` and `("a:b", "c")` distinct. Keyed on `(instance, ref)`, not the conversation row, because a retraction can
/// precede the first stored message (and so the conversation).
pub fn conversation_messages_lock_key(instance: &str, conversation_ref: &str) -> String {
    format!("conversation_messages:{}:{}:{}", instance.len(), instance, conversation_ref)
}

/// First statement of the retraction/persist transactions. Lock order everywhere: this advisory key, then the conversation row,
/// `task_group`, `task`, message, `conversation_summary`, blob rows (sorted).
pub(crate) async fn lock_messages(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    instance: &str,
    conversation_ref: &str,
) -> anyhow::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(conversation_messages_lock_key(instance, conversation_ref))
        .execute(&mut **tx)
        .await
        .context("retraction: take the messages lock")?;
    Ok(())
}

/// The audit row of a retraction event: `erase_core`'s pattern (verb `admin`, the `authz_audit.verb` CHECK allows no `retract`),
/// `principal` NULL (a channel instance is not a principal), the instance in `via`. `resource` is `conversation:<uuid>` or
/// `channel_instance:<instance>`; `reason` one of `message_retracted`, `retraction_pending`, `retraction_ignored`. Never the ref,
/// the native id or any content.
pub(crate) async fn audit_retraction(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    instance: &str,
    resource: String,
    reason: &str,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO authz_audit (principal, verb, resource, verdict, reason, via, created_at) \
         VALUES (NULL, 'admin', $1, 'allow', $2, $3, now())",
    )
    .bind(resource)
    .bind(reason)
    .bind(format!("channel:{instance}"))
    .execute(&mut **tx)
    .await
    .context("retraction: write audit row")?;
    Ok(())
}

/// What one tombstone removed beyond the row's own content.
pub(crate) struct TombstoneCounts {
    pub summaries_deleted: u64,
    pub blobs_deleted: u64,
}

/// The shared tombstone routine (spec 7.2 step 5 and 7.3): empties the row in place, bumps `retraction_epoch` (EVERY tombstone,
/// covered or not), deletes every summary covering the row, deletes the row's attachment bindings and then the blobs nothing else
/// references. The caller holds the messages advisory lock and the conversation row `FOR UPDATE`; the row is never deleted
/// (tool pairing, token anchors and the `conversation_summary` FKs keep working).
pub(crate) async fn tombstone_row(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    instance: &str,
    conv: uuid::Uuid,
    message_id: i64,
) -> anyhow::Result<TombstoneCounts> {
    sqlx::query("UPDATE message SET content = '\"\"'::jsonb, delivered_summary = NULL, retracted_at = now() WHERE id = $1 AND conversation_id = $2")
        .bind(message_id)
        .bind(conv)
        .execute(&mut **tx)
        .await
        .context("tombstone: empty the row")?;
    sqlx::query("UPDATE conversation SET retraction_epoch = retraction_epoch + 1 WHERE id = $1")
        .bind(conv)
        .execute(&mut **tx)
        .await
        .context("tombstone: bump the epoch")?;
    let summaries_deleted = sqlx::query(
        "DELETE FROM conversation_summary WHERE conversation_id = $1 AND covers_through_message_id >= $2",
    )
    .bind(conv)
    .bind(message_id)
    .execute(&mut **tx)
    .await
    .context("tombstone: delete covering summaries")?
    .rows_affected();
    let shas: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT sha256 FROM message_attachment WHERE message_id = $1 AND channel_instance_id = $2 ORDER BY sha256",
    )
    .bind(message_id)
    .bind(instance)
    .fetch_all(&mut **tx)
    .await
    .context("tombstone: list attachment blobs")?;
    sqlx::query("DELETE FROM message_attachment WHERE message_id = $1")
        .bind(message_id)
        .execute(&mut **tx)
        .await
        .context("tombstone: delete bindings")?;
    // The shared rule (also `erase_core`'s): lock the candidates sorted, delete the unreferenced ones not held by a task output.
    let blobs_deleted = crate::attachment::delete_unreferenced_blobs(tx, instance, &shas)
        .await
        .context("tombstone: delete unreferenced blobs")?;
    Ok(TombstoneCounts { summaries_deleted, blobs_deleted })
}

/// What [`retract_message`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetractOutcome {
    /// The stored user row was emptied in place.
    Tombstoned { conversation: ConversationId, message_id: i64, summaries_deleted: u64, blobs_deleted: u64 },
    /// No such stored row yet: remembered for 24 h, consumed by the append of the matching message.
    Pending,
    /// An invalid id or ref, the conversation vanished mid-way, or the message was already retracted (a resent frame). Audited,
    /// nothing stored.
    Ignored,
}

/// A `MessageRetracted` frame (spec 7.2), scoped to `(instance, conversation_ref, native_message_id)`; there is no sender check
/// (an adapter can already delete the whole conversation, and a disappearing-message timer retracts everyone's messages). ONE
/// transaction: advisory lock; validate; find the conversation and its newest non-retracted USER row with this id; not found ->
/// `pending_retraction` (refreshing an expired unswept row) and `Pending`, unless the conversation has user rows with this id that
/// are all already retracted (a resent frame): no pending row, audited, `Ignored` (A27); found -> lock the conversation row `FOR UPDATE` (a
/// concurrent erase removes it -> `Ignored`), tombstone, audit.
pub async fn retract_message(
    pool: &PgPool,
    instance: &str,
    conversation_ref: &str,
    native_message_id: &str,
) -> anyhow::Result<RetractOutcome> {
    let mut tx = pool.begin().await.context("retract_message: begin")?;
    // Validate BEFORE the lock: the lock key embeds the ref, and Postgres `text` rejects a NUL in it. An invalid frame names nothing
    // stored, so it needs no serialisation.
    if !valid_retraction_ref(conversation_ref) || !valid_native_message_id(native_message_id) {
        audit_retraction(&mut tx, instance, format!("channel_instance:{instance}"), "retraction_ignored").await?;
        tx.commit().await.context("retract_message: commit")?;
        return Ok(RetractOutcome::Ignored);
    }
    lock_messages(&mut tx, instance, conversation_ref).await?;
    let conv: Option<uuid::Uuid> =
        sqlx::query_scalar("SELECT id FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $2")
            .bind(instance)
            .bind(conversation_ref)
            .fetch_optional(&mut *tx)
            .await
            .context("retract_message: find the conversation")?;
    let target: Option<i64> = match conv {
        Some(c) => sqlx::query_scalar(
            "SELECT id FROM message WHERE conversation_id = $1 AND role = 'user' AND native_message_id = $2 \
               AND retracted_at IS NULL ORDER BY id DESC LIMIT 1",
        )
        .bind(c)
        .bind(native_message_id)
        .fetch_optional(&mut *tx)
        .await
        .context("retract_message: find the row")?,
        None => None,
    };
    if let (Some(c), None) = (conv, target) {
        let retracted: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM message WHERE conversation_id = $1 AND role = 'user' AND native_message_id = $2 \
               AND retracted_at IS NOT NULL)",
        )
        .bind(c)
        .bind(native_message_id)
        .fetch_one(&mut *tx)
        .await
        .context("retract_message: find an already retracted row")?;
        if retracted {
            audit_retraction(&mut tx, instance, format!("conversation:{c}"), "retraction_ignored").await?;
            tx.commit().await.context("retract_message: commit")?;
            return Ok(RetractOutcome::Ignored);
        }
    }
    let (Some(conv), Some(message_id)) = (conv, target) else {
        // ON CONFLICT refreshes the clock: an EXPIRED but unswept row must not make this fresh frame inert.
        sqlx::query(
            "INSERT INTO pending_retraction (channel_instance_id, conversation_ref, native_message_id) VALUES ($1, $2, $3) \
             ON CONFLICT (channel_instance_id, conversation_ref, native_message_id) DO UPDATE SET created_at = now()",
        )
        .bind(instance)
        .bind(conversation_ref)
        .bind(native_message_id)
        .execute(&mut *tx)
        .await
        .context("retract_message: record pending")?;
        let resource = match conv {
            Some(c) => format!("conversation:{c}"),
            None => format!("channel_instance:{instance}"),
        };
        audit_retraction(&mut tx, instance, resource, "retraction_pending").await?;
        tx.commit().await.context("retract_message: commit")?;
        return Ok(RetractOutcome::Pending);
    };
    // A concurrent erase (which does not take the messages lock) may have removed the conversation after the lookup above: then
    // no message is ever updated by id outside this lock.
    let locked: Option<uuid::Uuid> = sqlx::query_scalar("SELECT id FROM conversation WHERE id = $1 FOR UPDATE")
        .bind(conv)
        .fetch_optional(&mut *tx)
        .await
        .context("retract_message: lock the conversation")?;
    if locked.is_none() {
        audit_retraction(&mut tx, instance, format!("channel_instance:{instance}"), "retraction_ignored").await?;
        tx.commit().await.context("retract_message: commit")?;
        return Ok(RetractOutcome::Ignored);
    }
    let t = tombstone_row(&mut tx, instance, conv, message_id).await?;
    audit_retraction(&mut tx, instance, format!("conversation:{conv}"), "message_retracted").await?;
    tx.commit().await.context("retract_message: commit")?;
    Ok(RetractOutcome::Tombstoned {
        conversation: ConversationId(conv),
        message_id,
        summaries_deleted: t.summaries_deleted,
        blobs_deleted: t.blobs_deleted,
    })
}

/// Deletes the pending retractions older than the 24 h TTL; run by the sweep tick. The 24 h predicate of the consume query makes an
/// unswept expired row inert, so this is housekeeping, not a correctness step. Returns how many rows went.
pub async fn purge_pending_retractions(pool: &PgPool) -> anyhow::Result<u64> {
    Ok(sqlx::query("DELETE FROM pending_retraction WHERE created_at <= now() - interval '24 hours'")
        .execute(pool)
        .await
        .context("purge_pending_retractions")?
        .rows_affected())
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
///
/// `reply` is the requesting session's effective reply mode (docs/specs/2026-11-27-v2-channel-output.md O9), applied in SQL:
/// `Narrated` changes nothing; `Final` also omits assistant rows holding `tool_use` blocks (a call that ended in tool use, with
/// or without text, including covered-turn rows restored with their text); `Summary` omits those too, returns each remaining
/// assistant row's `delivered_summary` as its content (a final row with no text block still appears when it has one, the tool-only end), and omits a final row that has none (fail closed: never its full text).
pub async fn history_page(
    pool: &PgPool,
    channel_instance: &str,
    conversation_ref: &str,
    before: Option<i64>,
    limit: u32,
    reply: crate::ReplyLevel,
) -> anyhow::Result<Option<(Vec<HistoryRow>, bool)>> {
    let Some(conv) = load_conversation(pool, channel_instance, conversation_ref).await? else {
        return Ok(None);
    };
    let hide_interim = reply != crate::ReplyLevel::Narrated;
    let summary = reply == crate::ReplyLevel::Summary;
    let rows: Vec<(i64, String, serde_json::Value, i64, Option<String>)> = sqlx::query_as(
        "SELECT id, role, \
                CASE WHEN $5 AND role = 'assistant' THEN to_jsonb(delivered_summary) ELSE content END, \
                (extract(epoch FROM created_at) * 1000)::bigint, native_identity \
         FROM message \
         WHERE conversation_id = $1 AND ($2::bigint IS NULL OR id < $2) AND retracted_at IS NULL \
           AND (role = 'user' \
                OR (role = 'assistant' \
                    AND (CASE WHEN $5 THEN delivered_summary IS NOT NULL \
                              ELSE (jsonb_typeof(content) = 'string' OR content @> '[{\"type\": \"text\"}]'::jsonb) END) \
                    AND (NOT $4 OR NOT (jsonb_typeof(content) = 'array' AND content @> '[{\"type\": \"tool_use\"}]'::jsonb)))) \
         ORDER BY id DESC LIMIT $3",
    )
    .bind(conv.0)
    .bind(before)
    .bind(i64::from(limit) + 1)
    .bind(hide_interim)
    .bind(summary)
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
            native_identity: native_identity
                .filter(|n| n != crate::ERASED_NATIVE_IDENTITY && n != crate::ANONYMOUS_NATIVE_IDENTITY),
        })
        .collect();
    Ok(Some((out, more)))
}

/// What one [`erase`] removed or rewrote (spec section 3.3). Counts only; never content or the ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EraseCounts {
    pub conversation_id: uuid::Uuid,
    pub messages: u64,
    pub attachments: u64,
    pub blobs: u64,
    pub tasks_scrubbed: u64,
    pub schedules_cancelled: u64,
    /// Queued `hook_notice` rows deleted for the conversation.
    pub hook_notices: u64,
    /// `notice_grant` rows deleted for grants pointing at the conversation.
    pub notice_grants: u64,
    /// Parked approval notices deleted (A11); never replaced by `resolved` rows.
    pub approval_notices: u64,
    /// `task_group` rows deleted for the conversation (docs/specs/2026-10-30-v2-task-join.md 4.10).
    pub task_groups_removed: u64,
    /// `pending_retraction` rows deleted for the conversation's ref (docs/specs/2026-10-30-v2-conversation-context.md 7.3).
    pub pending_retractions: u64,
    /// Parked approvals this erase cancelled as `(id, run profile, run mode)`; the run row is gone afterwards, so the label travels
    /// here. A caller with the broadcast announces each (SSE `Resolved`, `cancelled` metric); the SSE snapshot recovers otherwise.
    pub cancelled_approvals: Vec<(uuid::Uuid, String, String)>,
    /// Pod names of the conversation's warm sandboxes, whose rows this erase moved to `stopping` (docs/specs/2026-11-26-v2-warm-sandboxes.md
    /// W8). The caller deletes the pods after commit (best effort; the sweep retries and deletes the rows).
    pub warm_pods: Vec<String>,
    /// PVC names of the conversation's managed volumes, whose rows this erase moved to `erasing` (docs/specs/2026-11-26-v2-managed-volumes.md V10).
    /// Pending until the sweep confirms each PVC gone; a re-run returns the rows still present. Reported as `volumes_pending: <n>`.
    pub volumes_pending: Vec<String>,
    /// `conversation_member` (roster) rows deleted with the conversation (docs/specs/2026-11-27-v2-activity.md E13).
    pub conversation_members_removed: u64,
    /// `approval_request` and `authz_audit` rows whose model rationale this erase set to NULL (only rows that had one; a re-run finds no
    /// conversation). The audit rows are those reachable by the conversation's run ids or approval turn ids; policy-path rows carry neither.
    pub rationale_scrubbed: u64,
}

/// The erase's marking of the stores whose objects a sweep deletes: managed volumes (the returned PVC names) and run exports
/// (docs/specs/2026-12-30-v2-run-file-export.md 8.10, to `erasing`).
async fn mark_volumes_and_exports(tx: &mut sqlx::PgConnection, conv: uuid::Uuid) -> anyhow::Result<Vec<String>> {
    let volumes = crate::volume::erase_conversation(tx, conv).await?;
    crate::run_export::erase_conversation(tx, conv).await?;
    Ok(volumes)
}

/// Erases the conversation `(instance, conversation_ref)` and everything derived from it, in ONE transaction
/// (docs/specs/2026-10-14-v2-conversation-deletion.md section 3.3; issue #50). `Ok(None)` = no such conversation FOR THIS
/// INSTANCE (another instance's conversation with the same ref is indistinguishable from a missing one) and nothing changed.
///
/// The caller must hold the conversation's turn slot (a running turn would otherwise keep appending to a deleted
/// conversation, and a queued one would recreate it); this function cannot see in-memory turn state.
///
/// Order is load-bearing: the task scrub runs BEFORE the conversation DELETE because the `conversation_cancels_tasks`
/// trigger (migrations 0029/0030) matches `conversation_id = OLD.id AND status = 'running'` and the scrub leaves
/// `conversation_id` alone; the blobs are deleted AFTER it because the `message_attachment` references must already be gone.
pub async fn erase(
    pool: &PgPool,
    instance: &str,
    conversation_ref: &str,
) -> anyhow::Result<Option<EraseCounts>> {
    erase_core(pool, instance, EraseTarget::Ref(conversation_ref), EraseBy::Channel).await
}

/// `erase` for an operator: addresses the conversation by id and audits the admin actor (`principal = actor`,
/// `via = 'admin'`), never the ref. `Ok(None)` = unknown id. Same turn-slot precondition as [`erase`].
pub async fn erase_by_id(
    pool: &PgPool,
    id: uuid::Uuid,
    actor: crate::PrincipalId,
) -> anyhow::Result<Option<EraseCounts>> {
    erase_by_id_as(pool, id, EraseBy::Admin(actor.0)).await
}

/// `erase_by_id` for any actor (docs/specs/2026-12-01-v2-data-governance.md 8.5, 6.3). `Ok(None)` = unknown id, and for
/// `EraseBy::Retention` also: the conversation is held or no longer idle past `days` once locked (a hold set or a message that arrived
/// since selection wins); nothing changed. `EraseBy::Channel` is not addressable by id (it needs no id: use [`erase`]) and returns an
/// error. Same turn-slot precondition as [`erase`].
pub async fn erase_by_id_as(pool: &PgPool, id: uuid::Uuid, by: EraseBy) -> anyhow::Result<Option<EraseCounts>> {
    if matches!(by, EraseBy::Channel) {
        anyhow::bail!("erase_by_id_as: EraseBy::Channel has no actor to audit; use erase");
    }
    let Some((instance, _ref)) = conversation_slot(pool, id).await? else {
        return Ok(None);
    };
    erase_core(pool, &instance, EraseTarget::Id(id), by).await
}

/// `(channel_instance_id, conversation_ref)` of a conversation id (the admin route needs it for the turn-slot key).
pub async fn conversation_slot(
    pool: &PgPool,
    id: uuid::Uuid,
) -> anyhow::Result<Option<(String, String)>> {
    sqlx::query_as("SELECT channel_instance_id, conversation_ref FROM conversation WHERE id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await
        .context("conversation_slot")
}

/// Ids of the conversations a principal owns, oldest first.
pub async fn owned_conversation_ids(
    pool: &PgPool,
    owner: uuid::Uuid,
) -> anyhow::Result<Vec<uuid::Uuid>> {
    sqlx::query_scalar("SELECT id FROM conversation WHERE owner_principal = $1 ORDER BY created_at, id")
        .bind(owner)
        .fetch_all(pool)
        .await
        .context("owned_conversation_ids")
}

/// Ids of every conversation a principal erase removes (docs/specs/2026-12-01-v2-data-governance.md errata E1), oldest first: the
/// ones `principal` owns (`owner_principal`, set only for `oidc_jwt` non-group conversations), plus every DIRECT conversation
/// (`kind = 1`; a conversation later seen as a group is `kind = 2` for good, and unknown `NULL` reads as a group) that is
/// provably the principal's alone: it holds at least one user message whose recorded `native_identity` is one of the principal's
/// `identity` subjects for the conversation's own channel provider (`channel:<instance>`), and NO user message from any other
/// non-empty `native_identity`. `conversation_member` is not usable here (a roster is only reported for groups) and `turn` rows are
/// pruned after 30 days; the message sender is written on every inbound user row and never expires with the conversation.
/// `also` is a `(instance, conversation_ref)` the request was made in (self-erase): included when it is not a group and no other
/// sender spoke in it, even without a message of the principal's own. Also every conversation of a direct tool call bound to one of the
/// principal's tasks (`agent_run.subject_principal`, docs/specs/2027-01-01-v2-task-bound-tool-calls.md): the call is erased with its
/// subject as `DELETE /v1/tool-calls/:id` would erase it.
pub async fn erasable_conversation_ids(
    pool: &PgPool,
    principal: uuid::Uuid,
    also: Option<(&str, &str)>,
) -> anyhow::Result<Vec<uuid::Uuid>> {
    let (also_instance, also_ref) = also.unzip();
    // Driven from the principal's identities (errata E13): the candidates are the conversations holding a user message whose sender is
    // one of the principal's subjects, found through `message_user_sender_idx` (migration 0095), not a scan of every direct
    // conversation. The "no other non-empty sender" exclusion then runs only for those candidates (and the `also` conversation).
    let mut tx = pool.begin().await.context("erasable_conversation_ids: begin")?;
    sqlx::query("SET LOCAL statement_timeout = '60s'")
        .execute(&mut *tx)
        .await
        .context("erasable_conversation_ids: statement_timeout")?;
    let ids = sqlx::query_scalar(
        r#"WITH cand AS (
               SELECT DISTINCT c.id
               FROM identity i
               JOIN message m ON m.native_identity = i.subject AND m.role = 'user'
               JOIN conversation c ON c.id = m.conversation_id AND i.provider = 'channel:' || c.channel_instance_id
               WHERE i.user_id = $1 AND i.provider LIKE 'channel:%' AND c.kind = 1
           )
           SELECT c.id FROM conversation c
           WHERE c.owner_principal = $1
              OR c.id IN (SELECT conversation_id FROM agent_run WHERE subject_principal = $1)
              OR (c.id IN (SELECT id FROM cand)
                  AND NOT EXISTS (SELECT 1 FROM message m
                                  WHERE m.conversation_id = c.id AND m.role = 'user'
                                    AND m.native_identity IS NOT NULL AND m.native_identity <> ''
                                    AND NOT EXISTS (SELECT 1 FROM identity i
                                                    WHERE i.provider = 'channel:' || c.channel_instance_id
                                                      AND i.subject = m.native_identity AND i.user_id = $1)))
              OR (c.channel_instance_id = $2 AND c.conversation_ref = $3 AND c.kind IS DISTINCT FROM 2
                  AND NOT EXISTS (SELECT 1 FROM message m
                                  WHERE m.conversation_id = c.id AND m.role = 'user'
                                    AND m.native_identity IS NOT NULL AND m.native_identity <> ''
                                    AND NOT EXISTS (SELECT 1 FROM identity i
                                                    WHERE i.provider = 'channel:' || c.channel_instance_id
                                                      AND i.subject = m.native_identity AND i.user_id = $1)))
           ORDER BY c.created_at, c.id"#,
    )
    .bind(principal)
    .bind(also_instance)
    .bind(also_ref)
    .fetch_all(&mut *tx)
    .await
    .context("erasable_conversation_ids")?;
    tx.commit().await.context("erasable_conversation_ids: commit")?;
    Ok(ids)
}

/// Whether `conversation_id` is STILL erasable for `principal` (the same rule as [`erasable_conversation_ids`], for one conversation):
/// re-checked by a principal erase after it holds the conversation's slot, because the list was computed earlier and a conversation can
/// gain another sender's message or flip to a group in between (errata E12).
pub async fn still_erasable(
    pool: &PgPool,
    principal: uuid::Uuid,
    conversation_id: uuid::Uuid,
    also: Option<(&str, &str)>,
) -> anyhow::Result<bool> {
    let (also_instance, also_ref) = also.unzip();
    sqlx::query_scalar(
        r#"SELECT EXISTS (SELECT 1 FROM conversation c
           WHERE c.id = $4
             AND (c.owner_principal = $1
              OR c.id IN (SELECT conversation_id FROM agent_run WHERE subject_principal = $1)
              OR (c.kind = 1
                  AND EXISTS (SELECT 1 FROM message m JOIN identity i
                                ON i.provider = 'channel:' || c.channel_instance_id AND i.subject = m.native_identity
                              WHERE m.conversation_id = c.id AND m.role = 'user' AND i.user_id = $1)
                  AND NOT EXISTS (SELECT 1 FROM message m
                                  WHERE m.conversation_id = c.id AND m.role = 'user'
                                    AND m.native_identity IS NOT NULL AND m.native_identity <> ''
                                    AND NOT EXISTS (SELECT 1 FROM identity i
                                                    WHERE i.provider = 'channel:' || c.channel_instance_id
                                                      AND i.subject = m.native_identity AND i.user_id = $1)))
              OR (c.channel_instance_id = $2 AND c.conversation_ref = $3 AND c.kind IS DISTINCT FROM 2
                  AND NOT EXISTS (SELECT 1 FROM message m
                                  WHERE m.conversation_id = c.id AND m.role = 'user'
                                    AND m.native_identity IS NOT NULL AND m.native_identity <> ''
                                    AND NOT EXISTS (SELECT 1 FROM identity i
                                                    WHERE i.provider = 'channel:' || c.channel_instance_id
                                                      AND i.subject = m.native_identity AND i.user_id = $1)))))"#,
    )
    .bind(principal)
    .bind(also_instance)
    .bind(also_ref)
    .bind(conversation_id)
    .fetch_one(pool)
    .await
    .context("still_erasable")
}

#[derive(Clone, Copy)]
enum EraseTarget<'a> {
    Ref(&'a str),
    Id(uuid::Uuid),
}

/// Who erases a conversation, which decides the audit row (docs/specs/2026-12-01-v2-data-governance.md 8.5, 12).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EraseBy {
    /// The channel adapter's delete (`principal` NULL, `via` `channel:<instance>`).
    Channel,
    /// An operator (`principal` = the admin, `via` `'admin'`).
    Admin(uuid::Uuid),
    /// The user erasing their own account (`principal` = the user, `via` `'self'`).
    SelfErase(uuid::Uuid),
    /// The retention policy (`principal` NULL, `via` `'retention'`): erases only a conversation that is not held and whose last
    /// activity is older than the EFFECTIVE days when the row lock is taken. `default_days` is the deployment default; the locked
    /// transaction itself reads the instance's override (`COALESCE(conversation_retention_days, default_days)`), requires it to be
    /// above 0 and uses it for the idleness re-check and the audit reason (errata E4): an override changed since selection wins.
    Retention { default_days: i32 },
    /// A user deleting their own API run's conversation (`principal` = the user, `via` `'api'`).
    Api(uuid::Uuid),
}

/// The conversation erase's overwrite of `approval_request.conversation_ref` with the `erased:<uuid>` placeholder the tasks and schedules get,
/// for the rows no longer pending (a pending one is a live request its owner may still decide, and a decision needs its `owner_subject`,
/// so that stays on pending rows; the same statement clears the anonymous owner's channel-native id on the others). The ref names the person on a direct channel
/// and the rows live until the 30-day approval prune. Runs after the rationale scrub, which is keyed by the real ref.
async fn scrub_approval_refs(tx: &mut sqlx::PgConnection, instance: &str, conversation_ref: &str, placeholder: &str) -> sqlx::Result<()> {
    sqlx::query("UPDATE approval_request SET conversation_ref = $3, owner_subject = NULL WHERE channel_instance = $1 AND conversation_ref = $2 AND state <> 'pending'")
        .bind(instance)
        .bind(conversation_ref)
        .bind(placeholder)
        .execute(tx)
        .await?;
    Ok(())
}

/// One whole erase transaction, retried up to three times when Postgres breaks a lock cycle (40P01 / 40001): the erase is idempotent
/// (a rolled-back attempt changed nothing; a re-run of a committed one finds no conversation), so running it again is safe.
async fn erase_core(
    pool: &PgPool,
    instance: &str,
    target: EraseTarget<'_>,
    by: EraseBy,
) -> anyhow::Result<Option<EraseCounts>> {
    crate::db::retry_tx(crate::db::is_retryable_anyhow, || erase_attempt(pool, instance, target, by)).await
}

/// Queued hook notices (docs/specs/2026-10-30-v2-hook-notices.md 4.8) and notice grants (docs/specs/2026-12-27-v2-capability-notices.md) that
/// point at the conversation, as `(hook_notices, notice_grants)`. The same user's grants to other conversations stay.
async fn erase_conversation_notices(
    tx: &mut sqlx::PgConnection,
    instance: &str,
    conversation_ref: &str,
) -> anyhow::Result<(u64, u64)> {
    let hook_notices = crate::hook_notice::delete_for_conversation(&mut *tx, instance, conversation_ref)
        .await
        .context("erase: delete queued hook notices")?;
    let notice_grants = crate::notice_grant::delete_for_conversation(&mut *tx, instance, conversation_ref)
        .await
        .context("erase: delete notice grants")?;
    Ok((hook_notices, notice_grants))
}

async fn erase_attempt(
    pool: &PgPool,
    instance: &str,
    target: EraseTarget<'_>,
    by: EraseBy,
) -> anyhow::Result<Option<EraseCounts>> {
    let mut tx = pool.begin().await.context("erase: begin transaction")?;
    // Same key as create_schedule / put / delete / rotate of a channel instance: no live schedule can appear mid-erase.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("channel_instance:{instance}"))
        .execute(&mut *tx)
        .await
        .context("erase: take instance lock")?;
    let found: Option<(uuid::Uuid, String)> = match target {
        EraseTarget::Ref(r) => {
            sqlx::query_as(
                "SELECT id, conversation_ref FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $2 FOR UPDATE",
            )
            .bind(instance)
            .bind(r)
            .fetch_optional(&mut *tx)
            .await
        }
        EraseTarget::Id(id) => {
            // Retention re-checks the hold on the locked row (a row updated while waiting for the lock is re-evaluated).
            let not_held = if matches!(by, EraseBy::Retention { .. }) { " AND NOT retention_hold" } else { "" };
            sqlx::query_as(&format!(
                "SELECT id, conversation_ref FROM conversation WHERE channel_instance_id = $1 AND id = $2{not_held} FOR UPDATE"
            ))
            .bind(instance)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
        }
    }
    .context("erase: look up conversation")?;
    // Retention: idleness is checked by a second statement AFTER the lock (own snapshot), so a message committed before the lock was
    // granted is seen, and a later one blocks on the lock (the `message` FK takes a key share on the conversation row).
    let mut retention_days: Option<i32> = None;
    if let (Some((conv, _)), EraseBy::Retention { default_days }) = (&found, by) {
        let effective: i32 = sqlx::query_scalar(
            "SELECT COALESCE((SELECT conversation_retention_days FROM channel_instance WHERE id = $1), $2::int)",
        )
        .bind(instance)
        .bind(default_days)
        .fetch_one(&mut *tx)
        .await
        .context("erase: retention effective days")?;
        if effective <= 0 {
            return Ok(None); // the policy is now "keep"; the next pass decides
        }
        let idle: bool = sqlx::query_scalar(
            "SELECT COALESCE((SELECT max(created_at) FROM message WHERE conversation_id = c.id), c.created_at) < now() - $2::int * interval '1 day' \
             FROM conversation c WHERE c.id = $1",
        )
        .bind(conv)
        .bind(effective)
        .fetch_one(&mut *tx)
        .await
        .context("erase: retention idleness re-check")?;
        if !idle {
            return Ok(None); // dropping `tx` rolls back; nothing was written
        }
        retention_days = Some(effective);
    }
    let Some((conv, conversation_ref)) = found else {
        // A ref with no conversation row can still have pending retractions (a retraction that never found its message): remove
        // them and COMMIT (nothing else was written, so the transaction holds only this delete). By id there is no ref to clean.
        if let EraseTarget::Ref(r) = target {
            sqlx::query("DELETE FROM pending_retraction WHERE channel_instance_id = $1 AND conversation_ref = $2")
                .bind(instance)
                .bind(r)
                .execute(&mut *tx)
                .await
                .context("erase: delete pending retractions of an absent conversation")?;
            tx.commit().await.context("erase: commit")?;
        }
        return Ok(None); // by id: dropping `tx` rolls back; nothing was written
    };
    let conversation_ref = conversation_ref.as_str();
    let placeholder = format!("erased:{conv}");

    // Task groups (docs/specs/2026-10-30-v2-task-join.md 4.10). Lock order conversation -> task_group -> task, the order
    // `mark_ready_groups` takes (group row, then its member tasks): deleting the groups BEFORE any task-row lock below lets the FK
    // `ON DELETE SET NULL` clear the members' group_id in that order (the reverse order could deadlock, 40P01). Also before the task
    // scrub, which rewrites the conversation_ref the second predicate matches on.
    let task_groups_removed = sqlx::query(
        "DELETE FROM task_group WHERE conversation_id = $1 OR (channel_instance_id = $2 AND conversation_ref = $3)",
    )
    .bind(conv)
    .bind(instance)
    .bind(conversation_ref)
    .execute(&mut *tx)
    .await
    .context("erase: delete task groups")?
    .rows_affected();

    let messages: i64 =
        sqlx::query_scalar("SELECT count(*) FROM message WHERE conversation_id = $1")
            .bind(conv)
            .fetch_one(&mut *tx)
            .await
            .context("erase: count messages")?;
    let attachments: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM message_attachment ma JOIN message m ON m.id = ma.message_id WHERE m.conversation_id = $1",
    )
    .bind(conv)
    .fetch_one(&mut *tx)
    .await
    .context("erase: count attachments")?;
    let shas: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT ma.sha256 FROM message_attachment ma JOIN message m ON m.id = ma.message_id \
         WHERE m.conversation_id = $1 AND ma.channel_instance_id = $2 ORDER BY ma.sha256",
    )
    .bind(conv)
    .bind(instance)
    .fetch_all(&mut *tx)
    .await
    .context("erase: list attachment blobs")?;

    // Result text snapshotted for a pending `on_task_complete` event must not outlive the conversation it came from. The event row
    // itself stays (it is built from the scrubbed task row at delivery); only the snapshot goes. Runs BEFORE the task scrub below:
    // the scrub overwrites the conversation_ref this subquery matches on.
    sqlx::query(
        "UPDATE task_event_outbox SET result_text = NULL, result_truncated = NULL \
         WHERE result_text IS NOT NULL AND task_id IN ( \
             SELECT id FROM task WHERE (channel_instance_id = $1 AND conversation_ref = $2) OR conversation_id = $3)",
    )
    .bind(instance)
    .bind(conversation_ref)
    .bind(conv)
    .execute(&mut *tx)
    .await
    .context("erase: null task event result snapshots")?;

    // Staged task output of the tasks scrubbed below: the chunks go first (the scrub overwrites the conversation_ref this subquery
    // matches on). Task rows are scrubbed in place, never deleted, so the FK cascade of task_output_chunk never fires.
    // The rows are locked FOR UPDATE first: an in-flight `stage_chunk` (counter UPDATE done, chunk INSERT uncommitted) holds
    // its row lock, so this waits for it to commit; the DELETE below then runs as a new READ COMMITTED statement and sees its
    // chunk. A stage that starts after our lock blocks on the row until this tx ends, when the conversation DELETE has
    // cancelled the task (trigger), so it answers NotRunning. No chunk can survive the scrub's `output_staged = 0`.
    sqlx::query(
        "SELECT id FROM task WHERE (channel_instance_id = $1 AND conversation_ref = $2) OR conversation_id = $3 \
         ORDER BY id FOR UPDATE",
    )
    .bind(instance)
    .bind(conversation_ref)
    .bind(conv)
    .execute(&mut *tx)
    .await
    .context("erase: lock tasks")?;
    sqlx::query(
        "DELETE FROM task_output_chunk WHERE task_id IN ( \
             SELECT id FROM task WHERE (channel_instance_id = $1 AND conversation_ref = $2) OR conversation_id = $3)",
    )
    .bind(instance)
    .bind(conversation_ref)
    .bind(conv)
    .execute(&mut *tx)
    .await
    .context("erase: delete staged task output")?;

    // Tasks: content out, shape kept. Must not touch status / ended_at / cancelled_by / delivery_status (CHECKs),
    // keeps result_preview NULL-ness (task_result_shape), and leaves conversation_id for the trigger.
    let tasks_scrubbed = sqlx::query(
        "UPDATE task SET description = '[erased]', \
                result_preview = CASE WHEN result_preview IS NULL THEN NULL ELSE '[erased]' END, \
                result_content = NULL, progress_note = NULL, cancel_note = NULL, output_sha256 = NULL, output_size = NULL, \
                output_staged = 0, conversation_ref = $3 \
         WHERE (channel_instance_id = $1 AND conversation_ref = $2) OR conversation_id = $4",
    )
    .bind(instance)
    .bind(conversation_ref)
    .bind(&placeholder)
    .bind(conv)
    .execute(&mut *tx)
    .await
    .context("erase: scrub tasks")?
    .rows_affected();

    // Turn rows (docs/specs/2026-11-30-v2-durable-turns.md T12): lock order conversation, then tasks (above), then turn rows. A row
    // can hold the inbound text of a still-queued message, so it goes with the conversation; by ref too, for a row whose
    // conversation_id was never set (the conversation delete below would cascade only the others).
    crate::turn::delete_for_conversation(&mut tx, instance, conversation_ref, conv)
        .await
        .context("erase: delete turn rows")?;

    // Schedules: soft cancel (both columns together: schedule_cancel_pair), prompt text cleared, ref overwritten.
    // One statement: lock the rows, then count exactly those this erase moved from live to cancelled.
    let schedules_cancelled: i64 = sqlx::query_scalar(
        "WITH t AS (SELECT id, cancelled_at IS NULL AS live FROM schedule \
                    WHERE channel_instance_id = $1 AND conversation_ref = $2 FOR UPDATE), \
              u AS (UPDATE schedule s SET payload = '', conversation_ref = $3, \
                           cancelled_at = COALESCE(s.cancelled_at, now()), \
                           cancelled_by = COALESCE(s.cancelled_by, 'system:conversation_deleted') \
                    FROM t WHERE s.id = t.id RETURNING t.live) \
         SELECT count(*) FILTER (WHERE live) FROM u",
    )
    .bind(instance)
    .bind(conversation_ref)
    .bind(&placeholder)
    .fetch_one(&mut *tx)
    .await
    .context("erase: cancel schedules")?;

    // Other plain refs. A NULL service origin means "no notice target"; a NULLed link code simply stops matching.
    sqlx::query("UPDATE service SET origin_conversation = NULL WHERE origin_instance = $1 AND origin_conversation = $2")
        .bind(instance)
        .bind(conversation_ref)
        .execute(&mut *tx)
        .await
    .context("erase: null service origin")?;
    sqlx::query("UPDATE link_code SET pending_conversation_ref = NULL WHERE instance_id = $1 AND pending_conversation_ref = $2")
        .bind(instance)
        .bind(conversation_ref)
        .execute(&mut *tx)
        .await
    .context("erase: null link code ref")?;

    // #155: undelivered ends hold reply text for this conversation; drop them before the ref is gone.
    sqlx::query("DELETE FROM channel_outbound WHERE channel_instance_id = $1 AND conversation_ref = $2")
        .bind(instance)
        .bind(conversation_ref)
        .execute(&mut *tx)
        .await
        .context("erase: delete queued channel ends")?;

    // Hook notices queued for this conversation hold capability text for it (docs/specs/2026-10-30-v2-hook-notices.md 4.8): drop them
    // before the ref is gone, so a conversation re-created under the same ref never receives them.
    let (hook_notices, notice_grants) = erase_conversation_notices(&mut tx, instance, conversation_ref).await?;

    // Retractions waiting for a message of this ref must not outlive it: a conversation re-created under the same ref would
    // otherwise tombstone its first message that reuses the id. Not order-sensitive. (Both targets: the ref is known either way.)
    let pending_retractions =
        sqlx::query("DELETE FROM pending_retraction WHERE channel_instance_id = $1 AND conversation_ref = $2")
            .bind(instance)
            .bind(conversation_ref)
            .execute(&mut *tx)
            .await
            .context("erase: delete pending retractions")?
            .rows_affected();

    // docs/specs/2026-11-24-v2-agent-run-approvals.md: the conversation delete cascades the runs, and approval_request.agent_run_id is
    // ON DELETE SET NULL. Lock order task -> agent_run -> approval_request: the tasks were scrubbed above, so lock the runs (ORDER BY id),
    // then cancel their pending parked requests, then delete. A park that committed before the lock is seen by the cancel; one that
    // comes after blocks on the run lock and is fenced once the run is gone.
    let run_ids: Vec<uuid::Uuid> = sqlx::query_scalar("SELECT id FROM agent_run WHERE conversation_id = $1 ORDER BY id FOR UPDATE")
        .bind(conv)
        .fetch_all(&mut *tx)
        .await
        .context("erase: lock runs")?;
    let cancelled_approvals: Vec<(uuid::Uuid, String, String)> = sqlx::query_as(
        "UPDATE approval_request a SET state = 'cancelled', resolution = 'turn_cancelled', decided_at = now(), channel_code_hash = NULL, owner_subject = NULL \
         FROM agent_run r \
         WHERE r.id = a.agent_run_id AND a.parked AND a.state = 'pending' AND a.agent_run_id = ANY($1) \
         RETURNING a.id, r.profile, r.mode",
    )
    .bind(&run_ids)
    .fetch_all(&mut *tx)
    .await
    .context("erase: cancel parked approvals")?;
    let cancelled_ids: Vec<uuid::Uuid> = cancelled_approvals.iter().map(|(id, _, _)| *id).collect();
    crate::approval_request::audit_system_resolution(&mut tx, &cancelled_ids, "cancelled")
        .await
        .context("erase: audit cancelled parked approvals")?;
    // docs/specs/2026-11-25-v2-parked-approval-notices.md A11: after the requests are locked and cancelled (request -> notice), drop every
    // notice of this conversation (a `created` one holds a live code) and write no `resolved` one.
    let approval_notices = crate::approval_notice::delete_for_conversation(&mut *tx, instance, conversation_ref)
        .await
        .context("erase: delete approval notices")?;

    // docs/specs/2026-12-02-v2-governance-docs-tests.md 2: scrub the model's free-text rationale (set NULL; the audit facts stay). The
    // approval rows are keyed by the conversation's ref; their `turn_id`s and the run ids reach the audit rows. Collected BEFORE the delete
    // cascades the runs and sets approval_request.agent_run_id NULL. No lookup through `turn` (deleted early, pruned after 30 days).
    // An API or subagent run's approval may carry a conversation_ref other than the conversation's (L7), so the rows are also reached by
    // run id (`approval_request.agent_run_id`, still set here: the run delete comes later).
    let approval_turn_ids: Vec<String> = sqlx::query_scalar(
        "SELECT turn_id FROM approval_request WHERE ((channel_instance = $1 AND conversation_ref = $2) OR agent_run_id = ANY($3)) AND turn_id IS NOT NULL",
    )
    .bind(instance)
    .bind(conversation_ref)
    .bind(&run_ids)
    .fetch_all(&mut *tx)
    .await
    .context("erase: collect approval turn ids")?;
    let mut rationale_scrubbed = sqlx::query(
        "UPDATE approval_request SET rationale = NULL WHERE rationale IS NOT NULL \
         AND ((channel_instance = $1 AND conversation_ref = $2) OR agent_run_id = ANY($3))",
    )
    .bind(instance)
    .bind(conversation_ref)
    .bind(&run_ids)
    .execute(&mut *tx)
    .await.context("erase: scrub approval rationale")?
    .rows_affected();
    scrub_approval_refs(&mut tx, instance, conversation_ref, &placeholder).await.context("erase: overwrite approval conversation_ref")?;
    // Two UPDATEs, one per key, so each uses its partial index (migration 0097) instead of scanning authz_audit on an OR. The second only
    // sees rows still carrying a rationale, so a row reached by both keys is counted once.
    if !run_ids.is_empty() {
        rationale_scrubbed += sqlx::query("UPDATE authz_audit SET rationale = NULL WHERE rationale IS NOT NULL AND agent_run_id = ANY($1)")
            .bind(&run_ids)
            .execute(&mut *tx)
            .await
            .context("erase: scrub audit rationale by run")?
            .rows_affected();
    }
    if !approval_turn_ids.is_empty() {
        rationale_scrubbed += sqlx::query("UPDATE authz_audit SET rationale = NULL WHERE rationale IS NOT NULL AND turn_id = ANY($1)")
            .bind(&approval_turn_ids)
            .execute(&mut *tx)
            .await
            .context("erase: scrub audit rationale by turn")?
            .rows_affected();
    }

    // The conversation: cascades message (-> message_attachment) and conversation_summary; the trigger cancels running
    // tasks; task.conversation_id becomes NULL.
    let conversation_members_removed = sqlx::query("DELETE FROM conversation_member WHERE conversation_id = $1")
        .bind(conv)
        .execute(&mut *tx)
        .await
        .context("erase: delete roster rows")?
        .rows_affected();
    sqlx::query("DELETE FROM conversation WHERE id = $1")
        .bind(conv)
        .execute(&mut *tx)
        .await
        .context("erase: delete conversation")?;
    // Warm sandboxes: plain UPDATE to `stopping`, no waiting; a busy call's conditional release then affects no row.
    let warm_pods = crate::warm_sandbox::erase_conversation(&mut tx, conv).await.context("erase: stop warm sandboxes")?;

    // Managed volumes (V10): the same plain UPDATE to `erasing`; the PVCs are deleted by the sweep (and after commit by the caller).
    let volumes_pending = mark_volumes_and_exports(&mut tx, conv).await.context("erase: mark managed volumes and run exports")?;

    // Blobs nobody references any more (this conversation's own tasks were scrubbed above, so they no longer count as holders).
    let blobs = crate::attachment::delete_unreferenced_blobs(&mut tx, instance, &shas).await.context("erase: delete blobs")?;

    let counts = EraseCounts {
        conversation_id: conv,
        messages: messages as u64,
        attachments: attachments as u64,
        blobs,
        tasks_scrubbed,
        schedules_cancelled: schedules_cancelled as u64,
        hook_notices,
        notice_grants,
        approval_notices,
        task_groups_removed,
        pending_retractions,
        cancelled_approvals,
        warm_pods,
        volumes_pending,
        conversation_members_removed,
        rationale_scrubbed,
    };
    // The fact of the erasure, not its content: the uuid and counts, never the ref. principal is NULL (a channel instance
    // is not a principal); the instance rides in `via`, which the admin audit view already shows.
    let (principal, via, who): (Option<uuid::Uuid>, String, String) = match by {
        EraseBy::Channel => (
            None,
            format!("channel:{instance}"),
            format!("channel instance {instance}"),
        ),
        EraseBy::Admin(a) => (Some(a), "admin".to_string(), "admin".to_string()),
        EraseBy::SelfErase(u) => (Some(u), "self".to_string(), "self-erasure".to_string()),
        EraseBy::Api(u) => (Some(u), "api".to_string(), "api".to_string()),
        EraseBy::Retention { .. } => (
            None,
            "retention".to_string(),
            format!("retention policy (idle > {} days)", retention_days.unwrap_or_default()),
        ),
    };
    sqlx::query(
        "INSERT INTO authz_audit (principal, verb, resource, verdict, reason, via, created_at) \
         VALUES ($1, 'admin', $2, 'allow', $3, $4, now())",
    )
    .bind(principal)
    .bind(format!("conversation:{conv}"))
    .bind(format!(
        "conversation erased by {who}: messages={} attachments={} blobs={} tasks_scrubbed={} schedules_cancelled={} rationale_scrubbed={}",
        counts.messages, counts.attachments, counts.blobs, counts.tasks_scrubbed, counts.schedules_cancelled, counts.rationale_scrubbed
    ))
    .bind(via)
    .execute(&mut *tx)
    .await
    .context("erase: write audit row")?;
    tx.commit().await.context("erase: commit")?;
    Ok(Some(counts))
}

// Reads and writes moved out of the coordinator (spec docs/specs/2026-11-30-v2-store-boundary.md): SQL verbatim,
// the raw `sqlx::Error` returned so each call site keeps its own error mapping.

/// The conversation's recorded kind (`SELECT kind FROM conversation WHERE id = $1`): outer `None` for no such
/// conversation, inner `None` when no kind was recorded.
pub async fn conversation_kind(
    db: impl sqlx::PgExecutor<'_>,
    id: uuid::Uuid,
) -> Result<Option<Option<i16>>, sqlx::Error> {
    sqlx::query_scalar("SELECT kind FROM conversation WHERE id = $1")
        .bind(id)
        .fetch_optional(db)
        .await
}

/// [`conversation_kind`] by `(channel_instance_id, conversation_ref)`.
pub async fn conversation_kind_by_ref(
    db: impl sqlx::PgExecutor<'_>,
    channel_instance: &str,
    conversation_ref: &str,
) -> Result<Option<Option<i16>>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT kind FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $2",
    )
    .bind(channel_instance)
    .bind(conversation_ref)
    .fetch_optional(db)
    .await
}

/// `(the channel instance exists, the conversation exists)` in one statement, on the caller's transaction (the parked
/// approval notice worker's access re-check, between its claim and its delete).
pub async fn channel_instance_and_conversation_exist(
    conn: &mut sqlx::PgConnection,
    channel_instance: &str,
    conversation_ref: &str,
) -> Result<(bool, bool), sqlx::Error> {
    sqlx::query_as(
        "SELECT EXISTS(SELECT 1 FROM channel_instance WHERE id = $1), \
                EXISTS(SELECT 1 FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $2)",
    )
    .bind(channel_instance)
    .bind(conversation_ref)
    .fetch_one(conn)
    .await
}

/// A synthetic `tool` row answering `tool_use_id` with `content`, unless a `tool` row answering it already exists after
/// message `after_id` (one `INSERT .. SELECT .. WHERE NOT EXISTS`). Returns the rows written (0 or 1).
pub async fn insert_tool_result_unless_answered(
    pool: &PgPool,
    conversation: ConversationId,
    content: &serde_json::Value,
    tool_use_id: &str,
    after_id: i64,
    fence: Option<&Fence>,
) -> anyhow::Result<u64> {
    let mut tx = crate::fence::begin_guarded(pool, fence).await?;
    let res = sqlx::query(
        "INSERT INTO message (conversation_id, role, content) \
         SELECT $1, 'tool', $2 WHERE NOT EXISTS ( \
           SELECT 1 FROM message WHERE conversation_id = $1 AND role = 'tool' \
             AND content->0->>'tool_use_id' = $3 AND id > $4)",
    )
    .bind(conversation.0)
    .bind(content)
    .bind(tool_use_id)
    .bind(after_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(res.rows_affected())
}
