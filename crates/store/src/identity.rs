//! Identity reconciliation: mapping a verified external identity onto this
//! system's own principals and group memberships.

use crate::text::scrub_nul_str;
use crate::PrincipalId;
use sqlx::PgPool;

/// Source value for a membership an administrator created directly.
pub const SOURCE_LOCAL: &str = "local";

/// Source value for memberships synced from an identity provider.
pub fn oidc_source(issuer: &str) -> String {
    format!("oidc:{issuer}")
}

/// Reconciles `user`'s group memberships against the `groups` claim just
/// presented by `issuer`.
///
/// Both halves of this are load-bearing, and specifying only one is how an
/// earlier revision of this design reopened the bug it claimed to close:
///
/// - **Delete** touches only rows whose `source` matches *this* issuer. An
///   administrator's `'local'` membership is never removed by any sync, and
///   two identity providers cannot clobber each other.
/// - **Insert** is `ON CONFLICT DO NOTHING`. When a claim names a group the
///   user already holds locally, the existing row *stands, keeping its
///   `'local'` provenance*. The natural alternative --
///   `DO UPDATE SET source = excluded.source` -- silently reassigns
///   provenance to the issuer, and then the *next* reconcile, once the claim
///   drops that group, deletes an administrator's grant. First writer wins,
///   and the winner keeps its provenance.
///
/// Groups named in the claim that do not exist are created. A claim cannot
/// grant anything by itself: `group` rows carry no permissions, only
/// `role_binding` does, so an unknown group name yields an empty group until
/// an administrator binds a role to it.
pub async fn reconcile_groups(
    pool: &PgPool,
    user: PrincipalId,
    issuer: &str,
    claimed: &[String],
) -> anyhow::Result<()> {
    let source = oidc_source(issuer);
    let mut tx = pool.begin().await?;

    // Resolve claim names to group ids, creating any that do not exist yet.
    let mut claimed_ids: Vec<uuid::Uuid> = Vec::with_capacity(claimed.len());
    for name in claimed {
        let id: uuid::Uuid = sqlx::query_scalar(
            r#"INSERT INTO "group" (name) VALUES ($1)
               ON CONFLICT (name) DO UPDATE SET name = EXCLUDED.name
               RETURNING id"#,
        )
        .bind(name)
        .fetch_one(&mut *tx)
        .await?;
        claimed_ids.push(id);
    }

    // Delete this issuer's stale memberships -- and only this issuer's.
    sqlx::query(
        "DELETE FROM group_member
         WHERE user_id = $1 AND source = $2 AND NOT (group_id = ANY($3))",
    )
    .bind(user.0)
    .bind(&source)
    .bind(&claimed_ids)
    .execute(&mut *tx)
    .await?;

    // Insert the claimed ones. DO NOTHING, never DO UPDATE -- see above.
    for gid in &claimed_ids {
        sqlx::query(
            "INSERT INTO group_member (group_id, user_id, source)
             VALUES ($1, $2, $3)
             ON CONFLICT (group_id, user_id) DO NOTHING",
        )
        .bind(gid)
        .bind(user.0)
        .bind(&source)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    Ok(())
}

/// A verified OIDC identity, as the coordinator's verifier produces it.
#[derive(Debug, Clone)]
pub struct VerifiedOidcIdentity {
    pub issuer: String,
    pub subject: String,
    pub email: Option<String>,
}

/// Resolves a *verified* OIDC identity to a principal, provisioning one with
/// zero grants if this subject has never been seen.
///
/// Zero grants is what makes provisioning safe. Grants are allow-only and a
/// channel is a ceiling rather than a grantor, so a newly provisioned user
/// gets a conversation and nothing else until an administrator grants
/// something — the same posture the built-in `anonymous` principal already
/// has. Rejecting unknown subjects instead would mean every user must be
/// created out of band, which does not serve "multi-user with OIDC
/// integration".
///
/// **Never links by email.** Matching is on the verified `(provider,
/// subject)` pair only. `user.email` has no UNIQUE constraint, and linking on
/// an email claim would let one issuer claim another issuer's — or a local
/// account's — users, which is a worse failure than the fragmentation it
/// avoids. Linking two identities to one user stays a deliberate
/// administrative act.
///
/// The collision is *detected* rather than prevented: provisioning a subject
/// whose email matches an existing user logs at `warn` with both ids, so an
/// administrator can link them on purpose instead of discovering the split
/// months later.
///
/// **Concurrency-safe on a brand-new subject.** Two concurrent first
/// deliveries for the same never-seen `(provider, subject)` can both miss
/// the initial lookup and both attempt to provision -- the loser resolves
/// to the SAME principal the winner created rather than a hard error; see
/// the race-handling comments inside for the mechanism and why the two
/// inserts share one transaction.
pub async fn resolve_or_provision_oidc(
    pool: &PgPool,
    identity: &VerifiedOidcIdentity,
) -> anyhow::Result<PrincipalId> {
    // Scrubbed ONCE, up front, and used everywhere below -- the lookup
    // immediately after this and the INSERT further down (if this subject
    // has never been seen) must agree on the exact same value. A verified
    // OIDC token is a narrower trust boundary than a tool result or a
    // schedule payload, but PostgreSQL still rejects a raw NUL byte in
    // these TEXT columns outright at INSERT time (`crate::text`'s module
    // doc), and scrubbing only at INSERT (not at lookup too) would mean a
    // subject containing one never matches its own previously-provisioned
    // row on a second sign-in -- silently provisioning a fresh duplicate
    // principal every time instead of resolving to the one already
    // created. `resolve_principal` (lib.rs) itself is not changed: its
    // other caller (`channel::mod`'s native-identity lookup) never inserts
    // into `identity`, so there is no INSERT path for it to disagree with.
    let provider = scrub_nul_str(&format!("oidc:{}", identity.issuer)).into_owned();
    let subject = scrub_nul_str(&identity.subject).into_owned();

    if let Some(existing) = crate::resolve_principal(pool, &provider, &subject).await? {
        return Ok(existing);
    }

    let mut tx = pool.begin().await?;

    // Detect, do not link. See the doc comment above for why email is not a
    // join key here.
    if let Some(email) = identity.email.as_deref() {
        let clash: Option<uuid::Uuid> =
            sqlx::query_scalar(r#"SELECT id FROM "user" WHERE email = $1 LIMIT 1"#)
                .bind(email)
                .fetch_optional(&mut *tx)
                .await?;
        if let Some(existing_id) = clash {
            tracing::warn!(
                existing_user_id = %existing_id,
                provider = %provider,
                subject = %subject,
                "provisioning a new user for an OIDC subject whose email matches an existing \
                 account; the two are NOT linked automatically. If they are the same person, \
                 link them deliberately -- linking on an email claim would let an issuer claim \
                 another issuer's users."
            );
        }
    }

    let user_id = uuid::Uuid::new_v4();
    // Fix round 2 (M2d follow-ups #2): two concurrent first deliveries for
    // the SAME brand-new (provider, subject) both miss the `resolve_principal`
    // lookup above (neither has committed yet) and both reach this point.
    // In practice the race lands here, on `"user".username`'s UNIQUE
    // constraint, before it ever reaches `identity`'s primary key below:
    // `username` is `format!("{provider}:{subject}")`, deterministic from
    // the exact inputs that are racing, so both concurrent calls attempt to
    // insert the identical username. Postgres blocks the second INSERT on
    // the first's uncommitted row and then raises a unique-violation once
    // the first commits (not a silent duplicate) -- so without handling
    // this, the loser gets a hard `Err` instead of the winner's principal.
    //
    // Both inserts happen in this one transaction specifically so that
    // losing costs nothing to undo: on either unique violation below (this
    // one, or -- belt and braces -- `identity`'s own PK further down) we
    // roll the whole transaction back, which means OUR OWN "user" row never
    // committed and there is no orphan to separately clean up. The
    // alternative (insert the user row on its own connection/commit,
    // *then* try the identity row) was rejected: that would leave a real
    // orphan `user` row on every lost race, needing a second cleanup step
    // that could itself fail and leak the orphan permanently.
    let insert_user = sqlx::query(
        r#"INSERT INTO "user" (id, username, email, status) VALUES ($1, $2, $3, 'active')"#,
    )
    .bind(user_id)
    .bind(format!("{provider}:{subject}"))
    .bind(identity.email.as_deref())
    .execute(&mut *tx)
    .await;
    if let Err(sqlx::Error::Database(db_err)) = &insert_user {
        if db_err.code().as_deref() == Some("23505") {
            tx.rollback().await?;
            return resolve_or_provision_oidc_race_loser(pool, &provider, &subject).await;
        }
    }
    insert_user?;

    // `ON CONFLICT DO NOTHING`, not a bare INSERT: belt and braces against
    // the `identity (provider, subject)` primary key too, in case some
    // future change ever lets two concurrent calls get past the username
    // race above with the same (provider, subject) -- e.g. `username`
    // stops being purely deterministic from these two inputs. Today this
    // arm should be unreachable (the username race above always wins
    // first), but the recovery is identical either way: roll back and
    // resolve to whichever row actually won.
    let won_the_identity_row: Option<uuid::Uuid> = sqlx::query_scalar(
        "INSERT INTO identity (provider, subject, user_id) VALUES ($1, $2, $3)
         ON CONFLICT (provider, subject) DO NOTHING
         RETURNING user_id",
    )
    .bind(&provider)
    .bind(&subject)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;

    match won_the_identity_row {
        Some(_) => {
            tx.commit().await?;
            Ok(PrincipalId(user_id))
        }
        None => {
            tx.rollback().await?;
            resolve_or_provision_oidc_race_loser(pool, &provider, &subject).await
        }
    }
}

/// Shared tail for both of `resolve_or_provision_oidc`'s race-loser paths:
/// re-resolves `(provider, subject)` after rolling back our own attempt, so
/// the loser returns the SAME principal id the concurrent winner created
/// instead of a hard error. The row must exist by now -- the winner's
/// transaction is what caused ours to lose in the first place, and a
/// transaction that caused a unique-violation for another committed before
/// that violation was raised (Postgres only raises it once the conflicting
/// row is visible). A missing row here means something impossible happened
/// between commit and this lookup, so it stays a hard error rather than
/// silently reprovisioning a second time.
async fn resolve_or_provision_oidc_race_loser(
    pool: &PgPool,
    provider: &str,
    subject: &str,
) -> anyhow::Result<PrincipalId> {
    crate::resolve_principal(pool, provider, subject)
        .await?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "lost a concurrent first-provision race for {provider}/{subject}, but the \
                 winner's identity row is not resolvable"
            )
        })
}

/// The outcome of `link_identity`'s create-only insert.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkOutcome {
    /// A new `identity` row was created.
    Linked,
    /// The `(provider, subject)` pair was already linked -- to this user or
    /// to a different one. Either way, the existing row was left alone.
    AlreadyLinked,
}

/// An operator tried to link an identity to a username that has no `user`
/// row. A distinct type (mirroring `turn::QuotaExceeded`) so a caller can
/// tell this apart from an internal failure without string-matching --
/// the admin REST surface (M15) maps it to 404, everything else to 500.
#[derive(Debug)]
pub struct UnknownUsername(pub String);

impl std::fmt::Display for UnknownUsername {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unknown username: {}", self.0)
    }
}

impl std::error::Error for UnknownUsername {}

/// An operator tried to manually link (or unlink) a provider outside the
/// `channel:<instance>` namespace `link_identity`/`unlink_identity` are
/// scoped to.
///
/// This is a security boundary, not a naming nicety.
/// `resolve_or_provision_oidc` (above) trusts an existing `(provider,
/// subject)` row unconditionally -- it never re-verifies how the row got
/// there. If a manual link could write an `oidc:<issuer>` row, an operator
/// (or anyone who compromises the admin surface) could plant a victim's
/// real subject against an attacker's `username`, and the victim's next
/// genuine OIDC login at that issuer would silently resolve to the
/// attacker's principal -- a persistent account takeover that the OIDC
/// flow itself has no way to detect, since from its side the row already
/// existed and looked legitimate. Restricting manual linking to
/// `channel:<instance>` keeps `oidc:` rows written by exactly one path:
/// verified token exchange in `resolve_or_provision_oidc`.
#[derive(Debug)]
pub struct InvalidProvider(pub String);

impl std::fmt::Display for InvalidProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "invalid provider {:?}: manual linking is only permitted for channel:<instance-id> \
             providers",
            self.0
        )
    }
}

impl std::error::Error for InvalidProvider {}

/// A required field (`subject` or `username`) was empty.
#[derive(Debug)]
pub struct EmptyField(pub &'static str);

impl std::fmt::Display for EmptyField {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} must not be empty", self.0)
    }
}

impl std::error::Error for EmptyField {}

/// The only provider namespace `link_identity`/`unlink_identity` accept:
/// `channel:<instance-id>` with a non-empty instance id. See
/// `InvalidProvider`'s doc comment for why `oidc:` (and everything else)
/// is rejected here rather than merely discouraged.
///
/// The match is exact and case-sensitive on the literal `channel:` prefix
/// (`Channel:matrix` and a leading-whitespace ` channel:matrix` both fail
/// `strip_prefix` outright, falling into the `_` arm below), and the
/// instance id itself is trimmed before the emptiness check so a
/// whitespace-only instance (`channel: `, i.e. a single trailing space) is
/// rejected the same as a truly empty one -- the raw provider string
/// itself is never altered, only what this check looks at.
fn require_channel_provider(provider: &str) -> Result<(), InvalidProvider> {
    match provider.strip_prefix("channel:") {
        Some(instance) if !instance.trim().is_empty() => Ok(()),
        _ => Err(InvalidProvider(provider.to_string())),
    }
}

/// Trims before checking, but only for the check -- `link_identity`/
/// `unlink_identity` still scrub and store the caller's exact original
/// `subject`/`username`. A whitespace-only value (` `, `\t\n`, ...) is
/// rejected the same as a truly empty one: it is not a meaningful id, and
/// silently accepting it would let e.g. a single-space `subject` link
/// successfully while being indistinguishable from "empty" to every human
/// operator who looks at it.
///
/// This closes only the whitespace-ONLY gap, deliberately not more:
/// `"sub"` and `" sub "` still trim to non-empty and pass here as two
/// distinct, unrelated identities (the stored value is never altered), the
/// same as they always have. Trimming every value would silently conflate
/// them -- a different, larger design decision this fix does not make.
fn require_nonempty(field: &'static str, value: &str) -> Result<(), EmptyField> {
    if value.trim().is_empty() {
        Err(EmptyField(field))
    } else {
        Ok(())
    }
}

/// Links `(provider, subject)` to the user named `username` (spec M15).
///
/// **Create-only.** This is a single `INSERT ... SELECT`, relying entirely
/// on the `identity (provider, subject)` primary key -- never an upsert,
/// and never a check-then-insert (which would race a concurrent linker
/// between the check and the insert). A unique-violation (SQLSTATE 23505)
/// is mapped to `AlreadyLinked`, including when the existing row already
/// points at the very same user: re-linking always requires an explicit
/// `unlink_identity` first, so an existing link can never be silently
/// reassigned by a second `link_identity` call.
///
/// **Scoped to `channel:<instance>` providers.** See `InvalidProvider`'s
/// doc comment: an `oidc:` (or any other) provider is rejected before any
/// database work happens, with no row inserted.
///
/// `subject`/`username` must be non-empty (`EmptyField`), checked before
/// any database work.
///
/// `provider`/`subject` are scrubbed for NUL bytes exactly as
/// `resolve_or_provision_oidc` above scrubs them, and for the same reason
/// (this module's doc comment / `crate::text`): they must agree with
/// whatever `resolve_principal` looks them up with later.
///
/// An unknown `username` selects zero rows, so the `INSERT` inserts zero
/// rows and raises no database error; that case is reported as
/// `Err(UnknownUsername)`.
pub async fn link_identity(
    pool: &PgPool,
    provider: &str,
    subject: &str,
    username: &str,
) -> anyhow::Result<LinkOutcome> {
    require_channel_provider(provider)?;
    require_nonempty("subject", subject)?;
    require_nonempty("username", username)?;

    let provider = scrub_nul_str(provider);
    let subject = scrub_nul_str(subject);

    let result = sqlx::query(
        r#"INSERT INTO identity (provider, subject, user_id)
           SELECT $1, $2, id FROM "user" WHERE username = $3"#,
    )
    .bind(provider.as_ref())
    .bind(subject.as_ref())
    .bind(username)
    .execute(pool)
    .await;

    match result {
        Ok(res) if res.rows_affected() == 1 => Ok(LinkOutcome::Linked),
        Ok(_) => Err(UnknownUsername(username.to_string()).into()),
        Err(sqlx::Error::Database(db_err)) if db_err.code().as_deref() == Some("23505") => {
            Ok(LinkOutcome::AlreadyLinked)
        }
        Err(e) => Err(e.into()),
    }
}

/// Unlinks `(provider, subject)`. Returns `true` iff a row was actually
/// deleted -- `false` if there was nothing to unlink.
///
/// Scoped to `channel:<instance>` providers, same as `link_identity` and
/// for the same reason (`InvalidProvider`'s doc comment): the restriction
/// is symmetric, not just a one-sided write guard, so an `oidc:` row
/// (however it got there) cannot be unlinked through this path either.
pub async fn unlink_identity(pool: &PgPool, provider: &str, subject: &str) -> anyhow::Result<bool> {
    require_channel_provider(provider)?;
    require_nonempty("subject", subject)?;

    let provider = scrub_nul_str(provider);
    let subject = scrub_nul_str(subject);

    let res = sqlx::query("DELETE FROM identity WHERE provider = $1 AND subject = $2")
        .bind(provider.as_ref())
        .bind(subject.as_ref())
        .execute(pool)
        .await?;
    Ok(res.rows_affected() == 1)
}
