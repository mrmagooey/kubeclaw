//! Identity reconciliation: mapping a verified external identity onto this
//! system's own principals and group memberships.

use crate::rbac::{valid_username, Permission};
use crate::text::scrub_nul_str;
use crate::registration_policy::{self, RefusalReason, RegistrationDecision};
use crate::PrincipalId;
use sqlx::PgPool;

/// Source value for a membership an administrator created directly.
pub const SOURCE_LOCAL: &str = "local";

/// Source value for memberships synced from an identity provider.
pub fn oidc_source(issuer: &str) -> String {
    format!("oidc:{issuer}")
}

/// Deletes every group membership whose `source` is exactly `source` (for an issuer: `oidc_source(issuer)`), for every user.
/// Memberships with any other source, the local ones and other issuers' included, are untouched. Returns the number removed.
/// Takes a connection so it runs inside the caller's transaction (`&mut *tx`) or on `pool.acquire()`.
pub async fn purge_group_source(conn: &mut sqlx::PgConnection, source: &str) -> anyhow::Result<u64> {
    Ok(sqlx::query("DELETE FROM group_member WHERE source = $1").bind(source).execute(conn).await?.rows_affected())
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
    /// The verified token's `groups` claim (R7: the only source of group names for the registration gate).
    pub groups: Vec<String>,
    /// `email_verified == true` in the token; absent or non-bool is `false` (R8).
    pub email_verified: bool,
}

/// How `resolve_or_provision_oidc` arrived at a principal. `Existing` includes the loser of a first-delivery race.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProvisionedAs {
    Existing,
    NewActive,
    NewPending,
}

/// `Resolved` does NOT mean "may act": the resolved user can be `pending` or `disabled`; callers check `status = 'active'`
/// (`coordinator::registration::admit`). `Refused` means the registration policy turned a never-seen subject away and NOTHING was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProvisionOutcome {
    Resolved(PrincipalId, ProvisionedAs),
    Refused(RefusalReason),
}

impl ProvisionOutcome {
    pub fn principal(&self) -> Option<PrincipalId> {
        match self {
            Self::Resolved(p, _) => Some(*p),
            Self::Refused(_) => None,
        }
    }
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
///
/// The registration policy is read ONLY on the never-seen branch, inside this
/// transaction (R2, R20); an existing subject resolves exactly as before and
/// costs no extra query.
pub async fn resolve_or_provision_oidc(
    pool: &PgPool,
    identity: &VerifiedOidcIdentity,
) -> anyhow::Result<ProvisionOutcome> {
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
        return Ok(ProvisionOutcome::Resolved(existing, ProvisionedAs::Existing));
    }

    let mut tx = pool.begin().await?;

    // R20: the policy is read here, inside the provisioning transaction. A read error propagates (the caller refuses);
    // there is no fallback to `open`.
    let record = registration_policy::get(&mut *tx).await?;
    let status = match registration_policy::evaluate_registration(&record.policy, identity) {
        RegistrationDecision::Refuse(reason) => {
            tx.rollback().await?;
            return Ok(ProvisionOutcome::Refused(reason));
        }
        RegistrationDecision::Active => "active",
        RegistrationDecision::Pending => {
            // R10: count + insert are serialised on one fixed advisory lock (released at commit/rollback).
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('registration-pending-cap', 0))")
                .execute(&mut *tx)
                .await?;
            // Re-check existence UNDER the lock: a concurrent first delivery of this SAME subject may have just committed
            // its pending row. Without this the loser, at the cap, would be refused `pending_cap` for a subject that exists.
            let winner: Option<uuid::Uuid> =
                sqlx::query_scalar("SELECT user_id FROM identity WHERE provider = $1 AND subject = $2")
                    .bind(&provider)
                    .bind(&subject)
                    .fetch_optional(&mut *tx)
                    .await?;
            if let Some(user_id) = winner {
                tx.rollback().await?;
                return Ok(ProvisionOutcome::Resolved(PrincipalId(user_id), ProvisionedAs::Existing));
            }
            let pending: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM "user" WHERE status = 'pending'"#)
                .fetch_one(&mut *tx)
                .await?;
            if pending >= i64::from(record.policy.pending_max) {
                tx.rollback().await?;
                return Ok(ProvisionOutcome::Refused(RefusalReason::PendingCap));
            }
            "pending"
        }
    };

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
        r#"INSERT INTO "user" (id, username, email, status) VALUES ($1, $2, $3, $4)"#,
    )
    .bind(user_id)
    .bind(format!("{provider}:{subject}"))
    .bind(identity.email.as_deref())
    .bind(status)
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
            Ok(ProvisionOutcome::Resolved(
                PrincipalId(user_id),
                if status == "pending" { ProvisionedAs::NewPending } else { ProvisionedAs::NewActive },
            ))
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
) -> anyhow::Result<ProvisionOutcome> {
    crate::resolve_principal(pool, provider, subject)
        .await?
        .map(|p| ProvisionOutcome::Resolved(p, ProvisionedAs::Existing))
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
    link_identity_pinned(pool, provider, subject, username, None).await
}

/// `link_identity` that also pins the sender's key `fingerprint` (G7), so a later change is caught. `None` = legacy / unpinned.
pub async fn link_identity_pinned(
    pool: &PgPool,
    provider: &str,
    subject: &str,
    username: &str,
    fingerprint: Option<&str>,
) -> anyhow::Result<LinkOutcome> {
    link_identity_pinned_as(pool, provider, subject, username, fingerprint, None).await
}

/// `link_identity_pinned` that, when `actor` is `Some`, writes the detail audit row (`identity:<provider>/<subject>`, naming the user)
/// of a new link in the same transaction (docs/reviews/2026-12-06-rbac-review-triage.md F3).
pub async fn link_identity_pinned_as(
    pool: &PgPool,
    provider: &str,
    subject: &str,
    username: &str,
    fingerprint: Option<&str>,
    actor: Option<uuid::Uuid>,
) -> anyhow::Result<LinkOutcome> {
    require_channel_provider(provider)?;
    require_nonempty("subject", subject)?;
    require_nonempty("username", username)?;
    if let Some(fp) = fingerprint {
        if !fingerprint_is_valid(fp) {
            return Err(InvalidFingerprint.into());
        }
    }

    let provider = scrub_nul_str(provider);
    let subject = scrub_nul_str(subject);

    let kind: Option<String> = sqlx::query_scalar(r#"SELECT kind FROM "user" WHERE username = $1"#)
        .bind(username)
        .fetch_optional(pool)
        .await?;
    if kind.as_deref() == Some("service") {
        return Err(crate::rbac::ServicePrincipalRefused("an identity link").into());
    }

    let mut tx = pool.begin().await?;
    let result = sqlx::query(
        r#"INSERT INTO identity (provider, subject, user_id, fingerprint)
           SELECT $1, $2, id, $4 FROM "user" WHERE username = $3 AND kind = 'human'"#,
    )
    .bind(provider.as_ref())
    .bind(subject.as_ref())
    .bind(username)
    .bind(fingerprint.filter(|f| !f.is_empty()))
    .execute(&mut *tx)
    .await;

    match result {
        Ok(res) if res.rows_affected() == 1 => {
            if let Some(actor) = actor {
                let resource = format!("identity:{provider}/{subject}");
                let reason = format!("identity link: user={username}");
                crate::audit::insert_admin_detail(&mut *tx, actor, &resource, &reason).await?;
            }
            tx.commit().await?;
            Ok(LinkOutcome::Linked)
        }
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
    unlink_identity_as(pool, provider, subject, None).await
}

/// `unlink_identity` that, when `actor` is `Some`, writes the detail audit row (`identity:<provider>/<subject>`, naming the user id the
/// link pointed to) in the same transaction (docs/reviews/2026-12-06-rbac-review-triage.md F3).
pub async fn unlink_identity_as(
    pool: &PgPool,
    provider: &str,
    subject: &str,
    actor: Option<uuid::Uuid>,
) -> anyhow::Result<bool> {
    require_channel_provider(provider)?;
    require_nonempty("subject", subject)?;

    let provider = scrub_nul_str(provider);
    let subject = scrub_nul_str(subject);

    let mut tx = pool.begin().await?;
    let removed: Option<uuid::Uuid> =
        sqlx::query_scalar("DELETE FROM identity WHERE provider = $1 AND subject = $2 RETURNING user_id")
            .bind(provider.as_ref())
            .bind(subject.as_ref())
            .fetch_optional(&mut *tx)
            .await?;
    if let (Some(actor), Some(user)) = (actor, removed) {
        let resource = format!("identity:{provider}/{subject}");
        crate::audit::insert_admin_detail(&mut *tx, actor, &resource, &format!("identity unlink: user_id={user}")).await?;
    }
    tx.commit().await?;
    Ok(removed.is_some())
}

// ---------- G7: device-bound key-change handling ----------

/// Longest fingerprint the wire accepts (docs/specs/2026-10-09-v2-device-bound-identity.md section 6). Over-long is a REFUSED turn,
/// never truncated.
pub const MAX_FINGERPRINT_BYTES: usize = 256;

/// Empty means "not asserting one". Otherwise at most 256 BYTES and no control character (Postgres would also refuse a NUL).
pub fn fingerprint_is_valid(fp: &str) -> bool {
    fp.len() <= MAX_FINGERPRINT_BYTES && !fp.chars().any(char::is_control)
}

/// A fingerprint failed `fingerprint_is_valid`; the admin surface maps it to 400.
#[derive(Debug)]
pub struct InvalidFingerprint;

impl std::fmt::Display for InvalidFingerprint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "invalid fingerprint: at most {MAX_FINGERPRINT_BYTES} bytes and no control characters"
        )
    }
}

impl std::error::Error for InvalidFingerprint {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FpDecision {
    Skip,
    Pin,
    Same,
    Mismatch,
}

/// The key-change state machine, pure. `old` is the pinned fingerprint (`None` = never pinned: trust on first use); `presented`
/// is the Inbound's `attested_fingerprint`. A needs_relink row never reaches this (it does not resolve).
pub fn decide_fingerprint(old: Option<&str>, presented: &str) -> FpDecision {
    if presented.is_empty() {
        return FpDecision::Skip;
    }
    match old {
        None => FpDecision::Pin,
        Some(o) if o == presented => FpDecision::Same,
        Some(_) => FpDecision::Mismatch,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FpOutcome {
    Unprotected,
    Pinned,
    Same,
    Flagged { persisted: bool },
}

/// One transaction, `SELECT .. FOR UPDATE` then at most one UPDATE (a plain read when nothing is presented). `flag_allowed` is consulted ONLY on a mismatch.
pub async fn apply_fingerprint(
    pool: &PgPool,
    provider: &str,
    subject: &str,
    presented: &str,
    flag_allowed: impl FnOnce() -> bool,
) -> anyhow::Result<FpOutcome> {
    // Nothing presented (all IRC traffic): no write is possible, so a plain read suffices (no transaction, no row
    // lock). A flagged row still answers Flagged so the sender stays anonymous.
    if presented.is_empty() {
        let flagged: Option<bool> = sqlx::query_scalar(
            "SELECT needs_relink FROM identity WHERE provider = $1 AND subject = $2",
        )
        .bind(provider)
        .bind(subject)
        .fetch_optional(pool)
        .await?;
        return Ok(match flagged {
            Some(true) => FpOutcome::Flagged { persisted: false },
            _ => FpOutcome::Unprotected,
        });
    }
    let mut tx = pool.begin().await?;
    let row: Option<(Option<String>, bool)> = sqlx::query_as(
        "SELECT fingerprint, needs_relink FROM identity WHERE provider = $1 AND subject = $2 FOR UPDATE",
    )
    .bind(provider)
    .bind(subject)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((old, already_flagged)) = row else {
        return Ok(FpOutcome::Unprotected);
    };
    // Flagged between the caller's resolve_principal and this lock: the sender must still be anonymous (never Unprotected).
    if already_flagged {
        return Ok(FpOutcome::Flagged { persisted: false });
    }
    let outcome = match decide_fingerprint(old.as_deref(), presented) {
        FpDecision::Skip => FpOutcome::Unprotected,
        FpDecision::Same => FpOutcome::Same,
        FpDecision::Pin => {
            sqlx::query(
                "UPDATE identity SET fingerprint = $3 WHERE provider = $1 AND subject = $2",
            )
            .bind(provider)
            .bind(subject)
            .bind(presented)
            .execute(&mut *tx)
            .await?;
            FpOutcome::Pinned
        }
        FpDecision::Mismatch if flag_allowed() => {
            sqlx::query(
                "UPDATE identity SET needs_relink = true WHERE provider = $1 AND subject = $2",
            )
            .bind(provider)
            .bind(subject)
            .execute(&mut *tx)
            .await?;
            FpOutcome::Flagged { persisted: true }
        }
        FpDecision::Mismatch => FpOutcome::Flagged { persisted: false },
    };
    tx.commit().await?;
    Ok(outcome)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentityRow {
    pub user_id: uuid::Uuid,
    pub fingerprint: Option<String>,
    pub needs_relink: bool,
}

/// UNFILTERED lookup (human users only): sees `needs_relink` rows, which `resolve_principal` hides. Admin paths use this.
pub async fn get_row(
    pool: &PgPool,
    provider: &str,
    subject: &str,
) -> anyhow::Result<Option<IdentityRow>> {
    let row: Option<(uuid::Uuid, Option<String>, bool)> = sqlx::query_as(
        r#"SELECT i.user_id, i.fingerprint, i.needs_relink FROM identity i JOIN "user" u ON u.id = i.user_id
           WHERE i.provider = $1 AND i.subject = $2 AND u.kind = 'human'"#,
    )
    .bind(provider)
    .bind(subject)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(user_id, fingerprint, needs_relink)| IdentityRow {
        user_id,
        fingerprint,
        needs_relink,
    }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Marked {
    NewlySet(uuid::Uuid),
    AlreadySet(uuid::Uuid),
    NoSuchRow,
}

/// Flags a channel identity `needs_relink` (never an OIDC row). Idempotent.
pub async fn mark_needs_relink(
    pool: &PgPool,
    provider: &str,
    subject: &str,
) -> anyhow::Result<Marked> {
    let newly: Option<uuid::Uuid> = sqlx::query_scalar(
        "UPDATE identity SET needs_relink = true WHERE provider = $1 AND subject = $2 \
         AND provider LIKE 'channel:%' AND NOT needs_relink RETURNING user_id",
    )
    .bind(provider)
    .bind(subject)
    .fetch_optional(pool)
    .await?;
    if let Some(u) = newly {
        return Ok(Marked::NewlySet(u));
    }
    let existing: Option<uuid::Uuid> =
        sqlx::query_scalar("SELECT user_id FROM identity WHERE provider = $1 AND subject = $2 AND provider LIKE 'channel:%'")
            .bind(provider)
            .bind(subject)
            .fetch_optional(pool)
            .await?;
    Ok(existing.map_or(Marked::NoSuchRow, Marked::AlreadySet))
}

/// Clears `needs_relink` for a whole provider, or one subject. Fingerprints are KEPT so a changed key flags again.
/// Only rows owned by `owners` (the users the caller's escalation guard already checked) are cleared, so a row
/// flagged between that check and this UPDATE is left alone.
pub async fn clear_relink(
    pool: &PgPool,
    provider: &str,
    subject: Option<&str>,
    owners: &[uuid::Uuid],
) -> anyhow::Result<u64> {
    let res = sqlx::query(
        "UPDATE identity SET needs_relink = false WHERE provider = $1 AND needs_relink AND ($2::text IS NULL OR subject = $2) AND user_id = ANY($3)",
    )
    .bind(provider)
    .bind(subject)
    .bind(owners)
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}

/// Distinct owners of the `needs_relink` rows on one provider (the bulk clear's escalation guard needs them).
pub async fn needs_relink_owners(pool: &PgPool, provider: &str) -> anyhow::Result<Vec<uuid::Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT DISTINCT user_id FROM identity WHERE provider = $1 AND needs_relink",
    )
    .bind(provider)
    .fetch_all(pool)
    .await?)
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RelinkEntry {
    pub user_id: uuid::Uuid,
    pub provider: String,
    pub subject: String,
    pub username: String,
    pub fingerprint_pinned: bool,
    pub needs_relink: bool,
}

/// One identity link by its unique `(provider, subject)`, in the list's shape; `None` when unlinked.
pub async fn get_identity(
    pool: &PgPool,
    provider: &str,
    subject: &str,
) -> anyhow::Result<Option<RelinkEntry>> {
    let row: Option<(uuid::Uuid, String, String, String, bool, bool)> = sqlx::query_as(
        r#"SELECT u.id, i.provider, i.subject, u.username, i.fingerprint IS NOT NULL, i.needs_relink
           FROM identity i JOIN "user" u ON u.id = i.user_id
           WHERE i.provider = $1 AND i.subject = $2"#,
    )
    .bind(provider)
    .bind(subject)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(
        |(user_id, provider, subject, username, fingerprint_pinned, needs_relink)| RelinkEntry {
            user_id,
            provider,
            subject,
            username,
            fingerprint_pinned,
            needs_relink,
        },
    ))
}

pub async fn list_needs_relink(
    pool: &PgPool,
    provider: Option<&str>,
) -> anyhow::Result<Vec<RelinkEntry>> {
    list_identities(pool, provider, Some(true), i64::MAX, None).await
}

/// Every identity link, optionally narrowed to one provider and/or to the `needs_relink` state, keyset-paginated on
/// the unique `(provider, subject)`: `after` is the last row of the previous page.
pub async fn list_identities(
    pool: &PgPool,
    provider: Option<&str>,
    needs_relink: Option<bool>,
    limit: i64,
    after: Option<(String, String)>,
) -> anyhow::Result<Vec<RelinkEntry>> {
    let rows: Vec<(uuid::Uuid, String, String, String, bool, bool)> = sqlx::query_as(
        r#"SELECT u.id, i.provider, i.subject, u.username, i.fingerprint IS NOT NULL, i.needs_relink
           FROM identity i JOIN "user" u ON u.id = i.user_id
           WHERE ($1::text IS NULL OR i.provider = $1)
             AND ($2::bool IS NULL OR i.needs_relink = $2)
             AND ($3::text IS NULL OR (i.provider, i.subject) > ($3, $4))
           ORDER BY i.provider, i.subject LIMIT $5"#,
    )
    .bind(provider)
    .bind(needs_relink)
    .bind(after.as_ref().map(|a| a.0.as_str()))
    .bind(after.as_ref().map(|a| a.1.as_str()))
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(user_id, provider, subject, username, fingerprint_pinned, needs_relink)| {
                RelinkEntry {
                    user_id,
                    provider,
                    subject,
                    username,
                    fingerprint_pinned,
                    needs_relink,
                }
            },
        )
        .collect())
}

// ---------- group administration (S3-T2, docs/specs/2026-09-25-v2-registry-authz.md A22) ----------
//
// Groups exist and can be bound (migrations 0002/0011), but until this task
// the only writer of `group`/`group_member` was `reconcile_groups` above --
// a local-accounts-only install had no way to create a group or put a user
// in one. These functions are the admin-API write path (mirroring
// `rbac.rs`'s user/role/binding sections); `crates/coordinator/src/admin/
// group_routes.rs` is the thin HTTP wrapper over them.

/// `group.name` charset/length (S3-T2 brief: "same validator used for
/// usernames -- reuse, don't duplicate"): calls `valid_username` itself
/// rather than re-deriving the same character class, so the two can never
/// silently drift apart.
fn validate_group_name(name: &str) -> Result<(), InvalidGroupName> {
    if valid_username(name) {
        Ok(())
    } else {
        Err(InvalidGroupName(format!(
            "{name:?} is not a valid group name (must be non-empty, lowercase alphanumeric, \
             '_', '-', or '.' only)"
        )))
    }
}

/// `create_group` refused: `name` failed `validate_group_name`.
#[derive(Debug)]
pub struct InvalidGroupName(pub String);

impl std::fmt::Display for InvalidGroupName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for InvalidGroupName {}

/// A group name given to `delete_group`/`get_group_members`/`add_member`/
/// `remove_member` has no `"group"` row. Distinct from `UnknownUsername`
/// (this file) and `rbac::UnknownSubject`/`UnknownRole` so a caller's `match`
/// can tell exactly which half of a two-part path (`/groups/{name}/members/
/// {username}`) was the one that didn't resolve.
#[derive(Debug)]
pub struct UnknownGroup(pub String);

impl std::fmt::Display for UnknownGroup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unknown group: {}", self.0)
    }
}
impl std::error::Error for UnknownGroup {}

/// `delete_group` refused: at least one role is still bound to this group
/// (`role_binding.subject_kind = 'group'`). Carries every such role's name,
/// in the order given, so the admin route can name all of them in the 409
/// body -- an operator unbinding one at a time, re-running `delete` after
/// each, would otherwise get a moving target with no idea how many remain.
#[derive(Debug)]
pub struct GroupBoundByRoles(pub Vec<String>);

impl std::fmt::Display for GroupBoundByRoles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "group is still bound to role(s): {} -- unbind before deleting",
            self.0.join(", ")
        )
    }
}
impl std::error::Error for GroupBoundByRoles {}

/// `remove_member` refused: the only `group_member` row for this
/// `(group, user)` pair was written by an identity-provider sync
/// (`reconcile_groups`), not by this admin API. Carries the row's own
/// `source` value (e.g. `"oidc:okta"`) so the 409 body can name the issuer.
/// Removing it here would just have the next sync reinstate it (or, worse,
/// silently diverge from the IdP's own view of membership) -- the brief's
/// ruling is that the identity provider is authoritative over its own rows,
/// same posture `reconcile_groups`'s own doc comment establishes for why a
/// sync never touches a `'local'` row.
#[derive(Debug)]
pub struct GroupMemberManagedByIdp(pub String);

impl std::fmt::Display for GroupMemberManagedByIdp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "group membership is managed by the identity provider ({}); remove it there",
            self.0
        )
    }
}
impl std::error::Error for GroupMemberManagedByIdp {}

/// The outcome of `create_group`: 201, or `NameTaken` (409) -- never a
/// silent no-op, matching `rbac::CreateUserOutcome`'s exact shape.
#[derive(Debug)]
pub enum CreateGroupOutcome {
    Created(uuid::Uuid),
    NameTaken,
}

/// Creates a local group (S3-T2). No dominance/escalation guard: a
/// brand-new, unbound group grants nothing to anyone (a `role_binding` is
/// what turns a group into a grant, and none exists yet for a group this
/// call just created), the same "zero grants, nothing to dominate" argument
/// `rbac::create_user`'s own doc comment makes for user creation.
pub async fn create_group(pool: &PgPool, name: &str) -> anyhow::Result<CreateGroupOutcome> {
    create_group_as(pool, name, None).await
}

/// `create_group` that, when `actor` is `Some`, writes the detail audit row (`group:<name>`, `group create`) in the same transaction
/// (docs/reviews/2026-12-06-rbac-review-triage.md F3).
pub async fn create_group_as(
    pool: &PgPool,
    name: &str,
    actor: Option<uuid::Uuid>,
) -> anyhow::Result<CreateGroupOutcome> {
    validate_group_name(name)?;

    let mut tx = pool.begin().await?;
    let inserted: Option<uuid::Uuid> = sqlx::query_scalar(
        r#"INSERT INTO "group" (name) VALUES ($1) ON CONFLICT (name) DO NOTHING RETURNING id"#,
    )
    .bind(name)
    .fetch_optional(&mut *tx)
    .await?;
    if let (Some(actor), Some(_)) = (actor, inserted) {
        crate::audit::insert_admin_detail(&mut *tx, actor, &format!("group:{name}"), "group create").await?;
    }
    tx.commit().await?;

    Ok(match inserted {
        Some(id) => CreateGroupOutcome::Created(id),
        None => CreateGroupOutcome::NameTaken,
    })
}

/// One row of `list_groups`'s response: a group's name plus its member
/// counts split by provenance. Counts, not the members themselves (S3-T2
/// brief offered either shape) -- an install with many groups gets an
/// O(1)-per-group summary instead of a response whose size is unbounded in
/// total membership; `get_group_members` is the separate, per-group detail
/// call for when an operator actually needs the names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupSummary {
    pub name: String,
    pub local_members: i64,
    pub idp_members: i64,
}

/// Every group, with local/IdP-sourced member counts (S3-T2). `LEFT JOIN`
/// (not an inner join): a group with zero members must still be listed, with
/// both counts at 0, not omitted entirely -- an operator just having created
/// an empty group needs to see it in the listing to confirm the create
/// worked. Grouped by `(g.id, g.name)` rather than `g.name` alone so this
/// remains valid regardless of whether Postgres treats a UNIQUE (non-PK)
/// column as satisfying a functional-dependency exemption from `GROUP BY`.
pub async fn list_groups(pool: &PgPool) -> anyhow::Result<Vec<GroupSummary>> {
    let rows: Vec<(String, i64, i64)> = sqlx::query_as(
        r#"SELECT g.name,
                  COUNT(*) FILTER (WHERE gm.source = $1) AS local_members,
                  COUNT(*) FILTER (WHERE gm.source != $1) AS idp_members
           FROM "group" g LEFT JOIN group_member gm ON gm.group_id = g.id
           GROUP BY g.id, g.name
           ORDER BY g.name"#,
    )
    .bind(SOURCE_LOCAL)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(name, local_members, idp_members)| GroupSummary {
            name,
            local_members,
            idp_members,
        })
        .collect())
}

/// Deletes a group (S3-T2). Refuses (`GroupBoundByRoles`) while any role is
/// still bound to it -- deleting out from under a live binding would
/// silently drop every grant that binding conveyed, with no trace of what
/// was lost. Returns `Ok(false)` (not an error) for an unknown name, same
/// "missing row is not an error" convention every other `delete_*` in this
/// crate follows.
///
/// Locked on `group:<name>` (the same advisory-lock convention `rbac.rs`
/// uses for `role:<name>`), so two concurrent deletes of the same group
/// serialise rather than racing on `DELETE ... WHERE id = $1`'s
/// `rows_affected` count.
///
/// ponytail: this does NOT lock out a concurrent `rbac::create_binding`
/// binding a NEW role to this group between the "no bound roles" check and
/// the `DELETE` below -- `create_binding` takes only the `role:<role_name>`
/// advisory lock, a different key, so it is not blocked by the lock this
/// function takes. `role_binding.subject_id` carries no foreign key at all
/// (0002_rbac.sql's own comment: referential integrity across the three
/// subject kinds is an application concern, not the database's), so this
/// gap is a narrowing of an already-existing design tradeoff, not a new
/// one this task introduces. Upgrade path if it ever matters in practice:
/// have `create_binding` take the `group:<subject>` advisory lock too when
/// `subject_kind == "group"`, so the two functions serialise against each
/// other exactly the way `put_role`/`create_binding` already serialise via
/// the shared `role:<name>` key.
pub async fn delete_group(pool: &PgPool, name: &str) -> anyhow::Result<bool> {
    delete_group_as(pool, name, None).await
}

/// `delete_group` that, when `actor` is `Some`, writes the detail audit row (`group:<name>`, `group delete`) in the same transaction
/// (docs/reviews/2026-12-06-rbac-review-triage.md F3).
pub async fn delete_group_as(pool: &PgPool, name: &str, actor: Option<uuid::Uuid>) -> anyhow::Result<bool> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("group:{name}"))
        .execute(&mut *tx)
        .await?;

    let group_id: Option<uuid::Uuid> =
        sqlx::query_scalar(r#"SELECT id FROM "group" WHERE name = $1"#)
            .bind(name)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(group_id) = group_id else {
        return Ok(false);
    };

    let bound_role_names: Vec<String> = sqlx::query_scalar(
        "SELECT r.name FROM role_binding rb JOIN role r ON r.id = rb.role_id \
         WHERE rb.subject_kind = 'group' AND rb.subject_id = $1 ORDER BY r.name",
    )
    .bind(group_id.to_string())
    .fetch_all(&mut *tx)
    .await?;
    if !bound_role_names.is_empty() {
        return Err(GroupBoundByRoles(bound_role_names).into());
    }

    sqlx::query(r#"DELETE FROM "group" WHERE id = $1"#)
        .bind(group_id)
        .execute(&mut *tx)
        .await?;
    if let Some(actor) = actor {
        crate::audit::insert_admin_detail(&mut *tx, actor, &format!("group:{name}"), "group delete").await?;
    }

    tx.commit().await?;
    Ok(true)
}

/// One member of a group, as `get_group_members` reports it: the
/// username, and the provenance of this specific membership row
/// (`SOURCE_LOCAL` or `oidc_source(issuer)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupMemberRow {
    pub user_id: uuid::Uuid,
    pub username: String,
    pub integration: bool,
    pub source: String,
}

/// Lists `name`'s members (S3-T2). `Ok(None)` for an unknown group name
/// (mapped to 404 by the admin route) -- distinct from `Ok(Some(vec![]))`,
/// which is a real, existing, empty group.
pub async fn get_group_members(
    pool: &PgPool,
    name: &str,
) -> anyhow::Result<Option<Vec<GroupMemberRow>>> {
    let group_id: Option<uuid::Uuid> =
        sqlx::query_scalar(r#"SELECT id FROM "group" WHERE name = $1"#)
            .bind(name)
            .fetch_optional(pool)
            .await?;
    let Some(group_id) = group_id else {
        return Ok(None);
    };

    let rows: Vec<(uuid::Uuid, String, bool, String)> = sqlx::query_as(
        r#"SELECT u.id, u.username, u.integration, gm.source FROM group_member gm
           JOIN "user" u ON u.id = gm.user_id
           WHERE gm.group_id = $1 ORDER BY u.username"#,
    )
    .bind(group_id)
    .fetch_all(pool)
    .await?;
    Ok(Some(
        rows.into_iter()
            .map(|(user_id, username, integration, source)| GroupMemberRow { user_id, username, integration, source })
            .collect(),
    ))
}

/// One keyset page of [`get_group_members`]: rows strictly after `after` in `(username, source)` order, at most `limit`. `Ok(None)` for an
/// unknown group.
pub async fn get_group_members_page(
    pool: &PgPool,
    name: &str,
    after: Option<(String, String)>,
    limit: i64,
) -> anyhow::Result<Option<Vec<GroupMemberRow>>> {
    let group_id: Option<uuid::Uuid> =
        sqlx::query_scalar(r#"SELECT id FROM "group" WHERE name = $1"#)
            .bind(name)
            .fetch_optional(pool)
            .await?;
    let Some(group_id) = group_id else {
        return Ok(None);
    };
    let (username, source) = after.unzip();
    let rows: Vec<(uuid::Uuid, String, bool, String)> = sqlx::query_as(
        r#"SELECT u.id, u.username, u.integration, gm.source FROM group_member gm
           JOIN "user" u ON u.id = gm.user_id
           WHERE gm.group_id = $1
             AND ($2::text IS NULL OR (u.username, gm.source) > ($2, $3))
           ORDER BY u.username, gm.source LIMIT $4"#,
    )
    .bind(group_id)
    .bind(username)
    .bind(source)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(Some(
        rows.into_iter()
            .map(|(user_id, username, integration, source)| GroupMemberRow { user_id, username, integration, source })
            .collect(),
    ))
}

/// The outcome of `add_member`'s create-only insert: 201, or `AlreadyMember`
/// (200, no row change) -- the S3-T2 brief's idempotency requirement,
/// mirroring `identity::LinkOutcome`'s exact shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddMemberOutcome {
    Added,
    AlreadyMember,
}

/// Adds `username` to `group_name` with `source = 'local'` (S3-T2).
///
/// **Idempotent, and never overwrites provenance.** `INSERT ... ON CONFLICT
/// (group_id, user_id) DO NOTHING`: if a row already exists for this pair --
/// whatever its `source` -- it is left untouched and this reports
/// `AlreadyMember`. An IdP-sourced row can never be silently reassigned to
/// `'local'` by calling this, the same "first writer wins, and the winner
/// keeps its provenance" rule `reconcile_groups`'s own doc comment states
/// for the opposite direction.
///
/// **The escalation guard (security-critical, S3-T2 brief).** Adding a user
/// to a group grants them every role currently bound to that group, exactly
/// as if an admin had bound each of those roles to the user directly --
/// so `check` must be given the UNION of every bound role's permission set,
/// not any single role's. `check` is generic (not typed to
/// `PermissionSet`/`dominates`), for the same reason `rbac::create_binding`'s
/// `check` is: this crate cannot depend on `kubeclaw_policy` (circular), so
/// the coordinator's admin route supplies its own policy-aware closure
/// (`kubeclaw_policy::dominates`/`first_uncovered`, via
/// `admin::escalation::not_dominated` -- the SAME shared function every
/// other escalation guard in this project goes through), while this crate's
/// own tests can just pass `|_| Ok(())`.
///
/// **TOCTOU-safety, generalising `rbac::create_binding`'s pattern to
/// "possibly more than one role".** A single `group:<group_name>` advisory
/// lock is taken first (serialising concurrent `add_member`/`remove_member`/
/// `delete_group` calls on the same group), then every role CURRENTLY bound
/// to this group is locked too, one at a time, in a fixed order (sorted by
/// name, via the query's own `ORDER BY r.name`) -- the exact same
/// `role:<name>` advisory-lock key `put_role`/`create_binding`/`delete_role`
/// already use. Locking every bound role in the SAME fixed order on every
/// call (never "whatever order this call happened to discover them in")
/// rules out a lock-order deadlock between two concurrent `add_member`
/// calls whose bound-role sets overlap. Only after every one of those locks
/// is held are the roles' permissions loaded -- so a concurrent `put_role`
/// widening one of them cannot commit in the gap between that load and this
/// transaction's own commit; it must wait for this transaction to release
/// the lock first, exactly as it would for a second `create_binding` call on
/// that same role.
pub async fn add_member<F>(
    pool: &PgPool,
    group_name: &str,
    username: &str,
    check: F,
) -> anyhow::Result<AddMemberOutcome>
where
    F: FnOnce(&[Permission]) -> anyhow::Result<()>,
{
    add_member_as(pool, group_name, username, check, None).await
}

/// `add_member` that, when `actor` is `Some`, writes the detail audit row (`group:<name>`, `member add`) of a real addition in the
/// same transaction (docs/reviews/2026-12-06-rbac-review-triage.md F3).
pub async fn add_member_as<F>(
    pool: &PgPool,
    group_name: &str,
    username: &str,
    check: F,
    actor: Option<uuid::Uuid>,
) -> anyhow::Result<AddMemberOutcome>
where
    F: FnOnce(&[Permission]) -> anyhow::Result<()>,
{
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("group:{group_name}"))
        .execute(&mut *tx)
        .await?;

    let group_id: Option<uuid::Uuid> =
        sqlx::query_scalar(r#"SELECT id FROM "group" WHERE name = $1"#)
            .bind(group_name)
            .fetch_optional(&mut *tx)
            .await?;
    let group_id = group_id.ok_or_else(|| UnknownGroup(group_name.to_string()))?;

    let user: Option<(uuid::Uuid, String)> =
        sqlx::query_as(r#"SELECT id, kind FROM "user" WHERE username = $1"#)
            .bind(username)
            .fetch_optional(&mut *tx)
            .await?;
    let (user_id, user_kind) = user.ok_or_else(|| UnknownUsername(username.to_string()))?;
    if user_kind == "service" {
        return Err(crate::rbac::ServicePrincipalRefused("group membership").into());
    }

    let bound_roles: Vec<(uuid::Uuid, String)> = sqlx::query_as(
        "SELECT r.id, r.name FROM role_binding rb JOIN role r ON r.id = rb.role_id \
         WHERE rb.subject_kind = 'group' AND rb.subject_id = $1 ORDER BY r.name",
    )
    .bind(group_id.to_string())
    .fetch_all(&mut *tx)
    .await?;

    for (_, role_name) in &bound_roles {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("role:{role_name}"))
            .execute(&mut *tx)
            .await?;
    }

    let role_ids: Vec<uuid::Uuid> = bound_roles.iter().map(|(id, _)| *id).collect();
    let permissions: Vec<Permission> = sqlx::query_as::<_, (String, String)>(
        "SELECT verb, resource FROM role_permission WHERE role_id = ANY($1)",
    )
    .bind(&role_ids)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .map(|(verb, resource)| Permission { verb, resource })
    .collect();

    // SAFETY of the escalation guard rests on `tx` never being committed on
    // `Err`: the `?` below returns early, `tx` is dropped without a
    // `commit()`, and sqlx rolls it back -- there is no write before this
    // point for it to undo yet, but the ordering (check before the INSERT
    // below, not after) is fail-fast/cheaper only, not the safety mechanism.
    check(&permissions)?;

    let inserted = sqlx::query(
        "INSERT INTO group_member (group_id, user_id, source) VALUES ($1, $2, $3) \
         ON CONFLICT (group_id, user_id) DO NOTHING",
    )
    .bind(group_id)
    .bind(user_id)
    .bind(SOURCE_LOCAL)
    .execute(&mut *tx)
    .await?;
    if let (Some(actor), 1) = (actor, inserted.rows_affected()) {
        let reason = format!("member add: user={username}");
        crate::audit::insert_admin_detail(&mut *tx, actor, &format!("group:{group_name}"), &reason).await?;
    }

    tx.commit().await?;
    Ok(if inserted.rows_affected() == 1 {
        AddMemberOutcome::Added
    } else {
        AddMemberOutcome::AlreadyMember
    })
}

/// Removes `username`'s membership in `group_name` (S3-T2). Returns
/// `Ok(false)` (not an error) for an unknown group, an unknown user, or an
/// existing user/group pair with no membership row -- all three are
/// "nothing to remove", reported identically as 404 by the admin route,
/// matching every other `delete_*`'s missing-row convention in this crate.
///
/// **Escalation-guarded, symmetric with `add_member` (controller ruling,
/// correcting this task's own original brief).** The brief's first draft
/// said removal needs no dominance check ("revocation"), citing
/// `binding_routes.rs`'s "unbinding" as precedent -- but that precedent
/// (`rbac::delete_binding`) IS dominance-guarded: "an actor who does not
/// dominate the role could otherwise strip a rival admin's own binding to
/// a role that outranks them, which is itself a privilege action worth
/// gating" (that file's own doc comment). The identical argument applies
/// here -- an `admin:groups`-only actor could otherwise remove ANY user,
/// including one who out-ranks them, from a group bound to a privileged
/// role, di-escalating a rival with no grant of their own to justify it.
/// So `check` is the SAME kind of closure `add_member` takes: given the
/// UNION of every role currently bound to the group, does the actor
/// dominate it? Locking discipline is identical to `add_member`'s too --
/// `group:<group_name>` first, then every currently-bound role's
/// `role:<name>` lock in name-sorted order, then the union of their
/// permissions is loaded and `check` is run against it, all before the
/// membership row itself is even looked at. `check` runs before the
/// "is this actually a member" / "is this an IdP-sourced row" checks
/// below (fail-fast/cheaper only, not the safety mechanism: `tx` is never
/// committed on `Err`, so a `?` return here undoes nothing because
/// nothing has been written yet).
pub async fn remove_member<F>(
    pool: &PgPool,
    group_name: &str,
    username: &str,
    check: F,
) -> anyhow::Result<bool>
where
    F: FnOnce(&[Permission]) -> anyhow::Result<()>,
{
    remove_member_as(pool, group_name, username, check, None).await
}

/// `remove_member` that, when `actor` is `Some`, writes the detail audit row (`group:<name>`, `member remove`) in the same
/// transaction (docs/reviews/2026-12-06-rbac-review-triage.md F3).
pub async fn remove_member_as<F>(
    pool: &PgPool,
    group_name: &str,
    username: &str,
    check: F,
    actor: Option<uuid::Uuid>,
) -> anyhow::Result<bool>
where
    F: FnOnce(&[Permission]) -> anyhow::Result<()>,
{
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("group:{group_name}"))
        .execute(&mut *tx)
        .await?;

    let group_id: Option<uuid::Uuid> =
        sqlx::query_scalar(r#"SELECT id FROM "group" WHERE name = $1"#)
            .bind(group_name)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(group_id) = group_id else {
        return Ok(false);
    };

    let user_id: Option<uuid::Uuid> =
        sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = $1"#)
            .bind(username)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(user_id) = user_id else {
        return Ok(false);
    };

    let bound_roles: Vec<(uuid::Uuid, String)> = sqlx::query_as(
        "SELECT r.id, r.name FROM role_binding rb JOIN role r ON r.id = rb.role_id \
         WHERE rb.subject_kind = 'group' AND rb.subject_id = $1 ORDER BY r.name",
    )
    .bind(group_id.to_string())
    .fetch_all(&mut *tx)
    .await?;

    for (_, role_name) in &bound_roles {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("role:{role_name}"))
            .execute(&mut *tx)
            .await?;
    }

    let role_ids: Vec<uuid::Uuid> = bound_roles.iter().map(|(id, _)| *id).collect();
    let permissions: Vec<Permission> = sqlx::query_as::<_, (String, String)>(
        "SELECT verb, resource FROM role_permission WHERE role_id = ANY($1)",
    )
    .bind(&role_ids)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .map(|(verb, resource)| Permission { verb, resource })
    .collect();

    check(&permissions)?;

    let source: Option<String> =
        sqlx::query_scalar("SELECT source FROM group_member WHERE group_id = $1 AND user_id = $2")
            .bind(group_id)
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(source) = source else {
        return Ok(false);
    };

    if source != SOURCE_LOCAL {
        return Err(GroupMemberManagedByIdp(source).into());
    }

    sqlx::query("DELETE FROM group_member WHERE group_id = $1 AND user_id = $2")
        .bind(group_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    if let Some(actor) = actor {
        let reason = format!("member remove: user={username}");
        crate::audit::insert_admin_detail(&mut *tx, actor, &format!("group:{group_name}"), &reason).await?;
    }

    tx.commit().await?;
    Ok(true)
}

/// The identity's `needs_relink` flag (`SELECT needs_relink FROM identity WHERE provider = $1 AND subject = $2`); `None`
/// when no such identity exists. The raw `sqlx::Error` is returned (the dequeue re-check fails closed on it).
pub async fn needs_relink_flag(
    db: impl sqlx::PgExecutor<'_>,
    provider: &str,
    subject: &str,
) -> Result<Option<bool>, sqlx::Error> {
    sqlx::query_scalar("SELECT needs_relink FROM identity WHERE provider = $1 AND subject = $2")
        .bind(provider)
        .bind(subject)
        .fetch_optional(db)
        .await
}

#[cfg(test)]
mod group_admin_tests {
    use super::*;

    /// `validate_group_name` is a thin wrapper over `valid_username` --
    /// this pins that it actually calls it (not a re-derived, possibly
    /// divergent, charset) by exercising the exact boundary cases
    /// `rbac.rs`'s own `valid_username_accepts_...` test does. Mutation
    /// that must make this fail: hardcode `validate_group_name` to always
    /// return `Ok(())`, or to use a different/wider charset than
    /// `valid_username`'s.
    #[test]
    fn validate_group_name_reuses_valid_username_charset() {
        assert!(validate_group_name("engineers").is_ok());
        assert!(validate_group_name("on-call_2").is_ok());
        assert!(validate_group_name("").is_err());
        assert!(validate_group_name("Engineers").is_err());
        assert!(validate_group_name("eng ineers").is_err());
        assert!(validate_group_name("eng:ineers").is_err());
    }

    #[test]
    fn group_bound_by_roles_names_every_role_in_order() {
        let err = GroupBoundByRoles(vec!["dod-user".to_string(), "on-call".to_string()]);
        let msg = err.to_string();
        assert!(msg.contains("dod-user"));
        assert!(msg.contains("on-call"));
        assert!(
            msg.find("dod-user").unwrap() < msg.find("on-call").unwrap(),
            "role names must render in the given order: {msg}"
        );
    }

    /// The 409 body's whole point is naming the issuer so an operator knows
    /// where to actually remove the membership -- this pins that the
    /// `source` value passed in is what shows up in the message. Mutation
    /// that must make this fail: a `Display` impl that prints a fixed
    /// string instead of interpolating `self.0`.
    #[test]
    fn group_member_managed_by_idp_names_the_issuer_source() {
        let err = GroupMemberManagedByIdp("oidc:okta".to_string());
        let msg = err.to_string();
        assert!(
            msg.contains("oidc:okta"),
            "message must name the issuer source: {msg}"
        );
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServicePrincipal {
    pub id: uuid::Uuid,
    pub username: String,
    pub token_epoch: i32,
    pub created: bool,
}

pub(crate) fn service_username(capability: &str) -> anyhow::Result<String> {
    let name = format!("svc:{capability}");
    if !crate::rbac::valid_service_principal_name(&name) {
        return Err(crate::rbac::InvalidUserInput {
            message: format!("{name:?} is not a valid service principal name"),
            field: "username",
        }
        .into());
    }
    Ok(name)
}

/// Idempotent. `created` is true only for the call that inserted the row
/// (the admin route creates the default buckets exactly then).
pub async fn create_service_principal(
    pool: &PgPool,
    capability: &str,
) -> anyhow::Result<ServicePrincipal> {
    let username = service_username(capability)?;
    let inserted: Option<(uuid::Uuid, i32)> = sqlx::query_as(
        r#"INSERT INTO "user" (username, status, kind) VALUES ($1, 'active', 'service')
           ON CONFLICT (username) DO NOTHING RETURNING id, token_epoch"#,
    )
    .bind(&username)
    .fetch_optional(pool)
    .await?;
    if let Some((id, token_epoch)) = inserted {
        return Ok(ServicePrincipal {
            id,
            username,
            token_epoch,
            created: true,
        });
    }
    let (id, token_epoch): (uuid::Uuid, i32) = sqlx::query_as(
        r#"SELECT id, token_epoch FROM "user" WHERE username = $1 AND kind = 'service'"#,
    )
    .bind(&username)
    .fetch_one(pool)
    .await?;
    Ok(ServicePrincipal {
        id,
        username,
        token_epoch,
        created: false,
    })
}

/// The principal's `status`, or `None` if it does not exist.
pub async fn service_principal_status(
    pool: &PgPool,
    capability: &str,
) -> anyhow::Result<Option<String>> {
    let username = service_username(capability)?;
    Ok(
        sqlx::query_scalar(r#"SELECT status FROM "user" WHERE username = $1 AND kind = 'service'"#)
            .bind(&username)
            .fetch_optional(pool)
            .await?,
    )
}

/// The principal's id, or `None` if it does not exist (any status).
pub async fn service_principal_id(
    pool: &PgPool,
    capability: &str,
) -> anyhow::Result<Option<uuid::Uuid>> {
    let username = service_username(capability)?;
    Ok(
        sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = $1 AND kind = 'service'"#)
            .bind(&username)
            .fetch_optional(pool)
            .await?,
    )
}

/// `token_epoch += 1` in one statement; `None` if the principal does not exist.
pub async fn rotate_service_token_epoch(
    pool: &PgPool,
    capability: &str,
) -> anyhow::Result<Option<ServicePrincipal>> {
    let username = service_username(capability)?;
    let row: Option<(uuid::Uuid, i32)> = sqlx::query_as(
        r#"UPDATE "user" SET token_epoch = token_epoch + 1
           WHERE username = $1 AND kind = 'service' RETURNING id, token_epoch"#,
    )
    .bind(&username)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(id, token_epoch)| ServicePrincipal {
        id,
        username,
        token_epoch,
        created: false,
    }))
}

/// A deleted capability's principal must not outlive it: bump the epoch
/// (kills live tokens), disable, and delete its direct role bindings, all
/// in one transaction -- so a later re-registration under the same name
/// inherits neither live tokens nor grants, even if an operator re-enables
/// the principal (spec §13 C8). `false` = nothing to retire.
pub async fn retire_service_principal(pool: &PgPool, capability: &str) -> anyhow::Result<bool> {
    let username = service_username(capability)?;
    let mut tx = pool.begin().await?;
    let id: Option<(uuid::Uuid,)> = sqlx::query_as(
        r#"UPDATE "user" SET token_epoch = token_epoch + 1, status = 'disabled',
               status_changed_at = clock_timestamp()
           WHERE username = $1 AND kind = 'service' RETURNING id"#,
    )
    .bind(&username)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((id,)) = id else {
        tx.rollback().await?;
        return Ok(false);
    };
    sqlx::query("DELETE FROM role_binding WHERE subject_kind = 'user' AND subject_id = $1")
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

/// Everything a token can disclose about a principal (spec §4.1), read in ONE
/// round trip. `groups` is `(group.name, group_member.source)`, unsorted: the
/// coordinator sorts byte-wise (never DB collation).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrincipalAttributes {
    pub username: String,
    pub email: Option<String>,
    pub status: String,
    pub groups: Vec<(String, String)>,
}

impl PrincipalAttributes {
    pub fn is_active(&self) -> bool {
        self.status == "active"
    }
}

/// The user row plus every membership with its provenance; `None` if the user
/// does not exist. Never cached by any caller (spec D9).
pub async fn load_principal_attributes(
    pool: &PgPool,
    principal: PrincipalId,
) -> anyhow::Result<Option<PrincipalAttributes>> {
    let row: Option<(String, Option<String>, String, serde_json::Value)> = sqlx::query_as(
        r#"SELECT u.username, u.email, u.status,
                    COALESCE(
                        jsonb_agg(jsonb_build_object('name', g.name, 'source', gm.source))
                            FILTER (WHERE g.id IS NOT NULL),
                        '[]'::jsonb)
             FROM "user" u
             LEFT JOIN group_member gm ON gm.user_id = u.id
             LEFT JOIN "group" g ON g.id = gm.group_id
             WHERE u.id = $1
             GROUP BY u.id"#,
    )
    .bind(principal.0)
    .fetch_optional(pool)
    .await?;
    let Some((username, email, status, groups)) = row else {
        return Ok(None);
    };
    #[derive(serde::Deserialize)]
    struct Membership {
        name: String,
        source: String,
    }
    let groups: Vec<Membership> = serde_json::from_value(groups)?;
    Ok(Some(PrincipalAttributes {
        username,
        email,
        status,
        groups: groups.into_iter().map(|m| (m.name, m.source)).collect(),
    }))
}
