//! KubeClaw v2 persistence: the schema (`migrations/`) and every SQL statement production code runs against it.
//!
//! **Production SQL lives in kubeclaw-store.** The coordinator (`crates/coordinator/src`) and the policy engine
//! (`crates/policy/src`) never run SQL themselves: they call a function of this crate, one module per table family
//! (`quota`, `authz_grants`, `rbac` for the user table, `registry`, `task`, ...). A transaction owned by one caller
//! moves here whole behind one function; a transaction that mixes coordinator logic with SQL keeps its owner and calls
//! store functions taking `&mut PgConnection`. Tests (integration test files and `#[cfg(test)]` modules) may still use
//! SQL directly for setup and assertions. Functions moved here return the raw `sqlx::Error` (not `anyhow`) where the
//! caller maps specific errors, so call-site error mapping stays unchanged. The guard is the coordinator test
//! `sql_boundary_tests::production_sql_lives_in_the_store` (spec `docs/specs/2026-11-30-v2-store-boundary.md` S5).

mod ids;
mod seed;
mod text;

pub mod access_grant;
pub mod admin_session;
pub mod agent_profile;
pub mod agent_run;
pub mod api_key;
pub mod approval_event;
pub mod approval_live;
pub mod approval_notice;
pub mod approval_request;
pub mod attachment;
pub mod attachment_handle;
pub mod audit;
pub mod authz_grants;
pub mod capability;
pub mod capability_health;
pub mod channel_outbound;
pub mod channel_session;
pub mod code_attempt;
pub mod conversation;
pub mod coordinator_instance;
pub mod db;
pub mod egress;
pub mod fence;
#[doc(hidden)]
pub mod fixture;
pub mod hook_config;
pub mod hook_names;
pub mod hook_notice;
pub mod identity;
pub mod inbound;
pub mod lifecycle_outbox;
pub mod link_code;
pub mod login_attempt;
pub mod notice_grant;
pub mod outbox_backlog;
pub mod output;
pub mod principal_erase;
pub mod quota;
pub mod rbac;
pub mod roster;
pub mod sandbox;
pub mod registration_policy;
pub mod registry;
pub mod registry_generation;
pub mod retention;
pub mod run_export;
pub mod pool;
pub mod schedule;
pub mod secret_meta;
pub mod singleton;
pub mod self_erase;
pub mod service;
pub mod service_notice;
pub mod signal;
pub mod task;
pub mod task_budget;
pub mod task_group;
pub mod task_output;
pub mod task_event_outbox;
pub mod tool_output_rule;
pub mod turn;
pub mod turn_slot;
pub mod usage;
pub mod volume;
pub mod warm_sandbox;

pub use outbox_backlog::Backlog;
pub use ids::{ChannelInstanceId, PrincipalId};
pub use output::{channel_instance_output, OutputSettings, ReplyLevel, ThinkingLevel, ToolLevel};
pub use seed::{
    seed_admin, verify_existing_admin, AdminAlreadyExists, ExistingAdmin, ExistingUserNotAdmin,
};
pub use service::StoreError;

use sqlx::PgPool;

/// The built-in anonymous principal (architecture §4.2). A real `user` row,
/// so conversations and audit rows keep their foreign keys; zero grants, so
/// "a conversation and zero tools" falls out of ceiling RBAC with no special
/// case in the turn loop. Seeded idempotently by
/// `migrations/0010_anonymous_principal.sql`.
pub const ANONYMOUS_PRINCIPAL: uuid::Uuid = uuid::uuid!("00000000-0000-0000-0000-000000000001");

/// What a principal erase writes into `message.native_identity` of the rows it scrubs, so an erased sender stays one distinct sender of
/// the history (speaker labels) without any personal identity. It begins with a control character: the channel layer stores no
/// native identity containing one (`History` and the weak-scheme check refuse them), and the store never writes it from an adapter
/// value (`conversation::storable_adapter_identity`), so no real adapter identity can equal it.
pub const ERASED_NATIVE_IDENTITY: &str = "\u{1}erased";

/// What an inbound user row from the anonymous principal stores in `message.native_identity` when it carries no adapter identity and
/// no verified sender, so identity-less anonymous senders can be counted as one sender of the history (speaker labels) without any
/// personal identity. Same shape and guarantees as [`ERASED_NATIVE_IDENTITY`]: it begins with a control character, the store never
/// writes it from an adapter value (`conversation::storable_adapter_identity`), and `History` never returns it.
pub const ANONYMOUS_NATIVE_IDENTITY: &str = "\u{1}anonymous";

/// Applies every pending migration under `crates/store/migrations/`, in
/// filename order. Safe to call on every startup: sqlx tracks applied
/// migrations in its own `_sqlx_migrations` table, so this is a no-op once
/// the schema is current.
pub async fn run_migrations(pool: &PgPool) -> anyhow::Result<()> {
    sqlx::migrate!("./migrations").run(pool).await?;
    Ok(())
}

/// The highest migration version this binary embeds.
pub fn known_schema_version() -> i64 {
    sqlx::migrate!("./migrations")
        .migrations
        .iter()
        .map(|m| m.version)
        .max()
        .unwrap_or(0)
}

/// The highest successfully applied migration version, or `None` when `_sqlx_migrations` does not exist (an empty database). Safe to call
/// before migrations.
pub async fn applied_schema_version_or_none(pool: &PgPool) -> anyhow::Result<Option<i64>> {
    let present: bool = sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
        .fetch_one(pool)
        .await?;
    if !present {
        return Ok(None);
    }
    Ok(Some(
        sqlx::query_scalar("SELECT COALESCE(max(version), 0)::bigint FROM _sqlx_migrations WHERE success")
            .fetch_one(pool)
            .await?,
    ))
}

/// Whether this binary embeds a migration the database has not applied (true on an empty database).
pub async fn pending_migrations(pool: &PgPool) -> anyhow::Result<bool> {
    let Some(applied) = applied_schema_version_or_none(pool).await? else {
        return Ok(true);
    };
    Ok(applied < known_schema_version())
}

/// Applies only the migrations up to `max` (tests that need an older schema).
#[doc(hidden)]
pub async fn run_migrations_through(pool: &PgPool, max: i64) -> anyhow::Result<()> {
    let mut migrator = sqlx::migrate!("./migrations");
    migrator.migrations = migrator
        .migrations
        .iter()
        .filter(|m| m.version <= max)
        .cloned()
        .collect::<Vec<_>>()
        .into();
    migrator.run(pool).await?;
    Ok(())
}

/// Looks up the principal linked to a channel-native or OIDC identity.
/// Returns `None` for an identity nobody has linked yet. The caller (the
/// coordinator) is responsible for falling back to `ANONYMOUS_PRINCIPAL`
/// per spec §4.2 -- this function only reports what the `identity` table
/// actually holds; it never returns `ANONYMOUS_PRINCIPAL` itself.
///
/// A `needs_relink` identity does not resolve for turns (G7): its device key
/// changed and it must be re-linked. Admin paths that must still SEE such a
/// row (the A10 unlink guard) use `identity::get_row`, which is unfiltered.
pub async fn resolve_principal(
    pool: &PgPool,
    provider: &str,
    subject: &str,
) -> anyhow::Result<Option<PrincipalId>> {
    let row: Option<uuid::Uuid> =
        // `u.kind = 'human'`: a service principal never resolves through ANY identity.
        sqlx::query_scalar(
            r#"SELECT i.user_id FROM identity i JOIN "user" u ON u.id = i.user_id
               WHERE i.provider = $1 AND i.subject = $2 AND u.kind = 'human'
                 AND NOT i.needs_relink"#,
        )
        .bind(provider)
        .bind(subject)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(PrincipalId))
}

/// Batch form of [`resolve_principal`] for one provider: the distinct principals the given subjects resolve to. Unknown subjects,
/// `needs_relink` identities and non-human users resolve to nothing. Order is unspecified. The predicate MUST stay identical to
/// `resolve_principal`'s (the `resolve_principals_matches_resolve_principal` test is the guard).
pub async fn resolve_principals(
    pool: &PgPool,
    provider: &str,
    subjects: &[String],
) -> anyhow::Result<Vec<PrincipalId>> {
    let rows: Vec<uuid::Uuid> = sqlx::query_scalar(
        r#"SELECT DISTINCT i.user_id FROM identity i JOIN "user" u ON u.id = i.user_id
           WHERE i.provider = $1 AND i.subject = ANY($2) AND u.kind = 'human'
             AND NOT i.needs_relink"#,
    )
    .bind(provider)
    .bind(subjects)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(PrincipalId).collect())
}

/// A channel manifest's declared verification scheme (risk 13, M2d spec
/// §3/§4, migration `0014_channel_verification.sql`). Replaces the old
/// `verified_identity BOOLEAN`, which could only say "does this channel
/// require verification", not "verification against what" -- a boolean has
/// no way to distinguish OIDC from Matrix. The coordinator dispatches on
/// this directly (`crates/coordinator/src/channel/mod.rs`) instead of
/// inferring a scheme from whether a `signed_payload` happens to be
/// present.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verification {
    /// No verification: identity comes from `resolve_principal` on the
    /// channel-native identity, falling back to the shared anonymous
    /// principal. A presented `signed_payload` has no scheme to check it
    /// against and is rejected outright, never guessed at.
    None,
    /// The pre-existing OIDC ID-token path (M2c spec §2/§5):
    /// `verify_and_resolve_oidc_principal` verifies `signed_payload` as a
    /// JWT and provisions/reconciles the verified subject.
    OidcJwt,
    /// M2d's Matrix adapter (spec §4/M5): `signed_payload` is the Matrix
    /// event_id, verified by re-fetching the event from the homeserver.
    MatrixEvent,
    /// Risk 97 gap-closure (docs/specs/2026-10-01-v2-signed-webhook.md):
    /// a shared-secret HMAC-SHA256 signature over the raw inbound
    /// request, computed by the broker. Covers Slack/GitHub/Stripe-style
    /// webhooks with no coordinator code change per vendor -- only
    /// `channel_manifest.verification_config` + `channel_instance.
    /// verification_credential`/`.verification_namespace` vary.
    SignedWebhook,
    /// G7 (docs/specs/2026-10-09-v2-device-bound-identity.md): the channel's adapter is the transport's cryptographic endpoint
    /// and ASSERTS who the sender is; the coordinator trusts only the adapter's own channel credential. Identity resolves
    /// exactly as for `None` (an exact `identity` row, else the anonymous principal) but the channel is capped by the protected
    /// `attested-ceiling` role instead of `unverified-ceiling`. A weak scheme: nothing is cryptographically verified here.
    AdapterAttested,
}

impl Verification {
    /// Parses the `channel_manifest.verification` column's text value.
    /// Anything outside the known strings is an `Err` -- the CHECK
    /// constraint `channel_manifest_verification_check` should make that
    /// unreachable for a row this process wrote, but a value this code
    /// doesn't recognize must never silently become `None` (that would be
    /// a fail-open downgrade of whatever scheme the operator intended).
    pub fn from_db_str(s: &str) -> anyhow::Result<Self> {
        match s {
            "none" => Ok(Self::None),
            "oidc_jwt" => Ok(Self::OidcJwt),
            "matrix_event" => Ok(Self::MatrixEvent),
            "signed_webhook" => Ok(Self::SignedWebhook),
            "adapter_attested" => Ok(Self::AdapterAttested),
            other => anyhow::bail!("unrecognized channel_manifest.verification value: {other:?}"),
        }
    }

    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::OidcJwt => "oidc_jwt",
            Self::MatrixEvent => "matrix_event",
            Self::SignedWebhook => "signed_webhook",
            Self::AdapterAttested => "adapter_attested",
        }
    }
}

/// Per-channel-instance group-conversation policy (migration 0069):
/// `DmOnly` (default) refuses group conversations; `Members` admits them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupPolicy {
    DmOnly,
    Members,
}

impl GroupPolicy {
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::DmOnly => "dm_only",
            Self::Members => "members",
        }
    }

    pub fn from_db_str(s: &str) -> anyhow::Result<Self> {
        match s {
            "dm_only" => Ok(Self::DmOnly),
            "members" => Ok(Self::Members),
            other => anyhow::bail!("unrecognized channel_instance.group_policy value: {other:?}"),
        }
    }
}

/// The instance's stored group policy; no such instance -> Err.
pub async fn channel_group_policy(
    pool: &PgPool,
    channel_instance_id: &str,
) -> anyhow::Result<GroupPolicy> {
    let row: Option<String> =
        sqlx::query_scalar("SELECT group_policy FROM channel_instance WHERE id = $1")
            .bind(channel_instance_id)
            .fetch_optional(pool)
            .await?;
    let policy =
        row.ok_or_else(|| anyhow::anyhow!("no channel_instance {channel_instance_id:?}"))?;
    GroupPolicy::from_db_str(&policy)
}

/// This channel instance's manifest-declared verification scheme
/// (`channel_manifest.verification`, joined through `channel_instance.type`).
/// Replaces `channel_requires_verified_identity`.
///
/// Unlike its predecessor, an instance with no manifest row is an `Err`,
/// not a default: `channel_requires_verified_identity` returned `false` for
/// a nonexistent instance on the reasoning that the caller's own identity
/// lookup would fail moments later anyway, but "what scheme does this
/// channel use" has no safe default to fail open to -- fail closed and let
/// the caller reject the turn instead of silently treating an unknown
/// instance as `none`.
pub async fn channel_verification(
    pool: &PgPool,
    channel_instance_id: &str,
) -> anyhow::Result<Verification> {
    let row: Option<String> = sqlx::query_scalar(
        "SELECT m.verification \
         FROM channel_instance i JOIN channel_manifest m ON m.type = i.type \
         WHERE i.id = $1",
    )
    .bind(channel_instance_id)
    .fetch_optional(pool)
    .await?;
    let verification = row.ok_or_else(|| {
        anyhow::anyhow!("no channel_manifest found for instance {channel_instance_id:?}")
    })?;
    Verification::from_db_str(&verification)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_policy_round_trips_db_strings() {
        for (s, p) in [
            ("dm_only", GroupPolicy::DmOnly),
            ("members", GroupPolicy::Members),
        ] {
            assert_eq!(GroupPolicy::from_db_str(s).unwrap(), p);
            assert_eq!(p.as_db_str(), s);
        }
        assert!(GroupPolicy::from_db_str("all").is_err());
    }

    #[test]
    fn group_policy_serde_is_snake_case() {
        assert_eq!(
            serde_json::to_string(&GroupPolicy::DmOnly).unwrap(),
            "\"dm_only\""
        );
        assert_eq!(
            serde_json::to_string(&GroupPolicy::Members).unwrap(),
            "\"members\""
        );
        assert_eq!(
            serde_json::from_str::<GroupPolicy>("\"members\"").unwrap(),
            GroupPolicy::Members
        );
    }

    #[test]
    fn signed_webhook_round_trips_through_db_str() {
        assert_eq!(
            Verification::from_db_str("signed_webhook").unwrap(),
            Verification::SignedWebhook
        );
        assert_eq!(Verification::SignedWebhook.as_db_str(), "signed_webhook");
    }

    #[test]
    fn an_unrecognized_verification_value_still_fails_closed() {
        // Positive control for the test above: the fail-closed `bail!` arm
        // still exists and still rejects, now that a fourth real value exists.
        assert!(Verification::from_db_str("something_else").is_err());
    }

    #[test]
    fn adapter_attested_round_trips_through_db_str_and_nothing_else_does() {
        assert_eq!(
            Verification::from_db_str("adapter_attested").unwrap(),
            Verification::AdapterAttested
        );
        assert_eq!(
            Verification::AdapterAttested.as_db_str(),
            "adapter_attested"
        );
        // Fail closed, never a downgrade to None: case variants and near-misses are Err.
        for bad in [
            "ADAPTER_ATTESTED",
            "adapter-attested",
            "attested",
            " adapter_attested",
            "",
        ] {
            assert!(
                Verification::from_db_str(bad).is_err(),
                "{bad:?} must be rejected"
            );
        }
    }
}
