//! Users, roles, permissions and bindings written through the admin API
//! (spec docs/specs/2026-09-25-v2-registry-authz.md, A16/A17) -- sibling
//! to `registry.rs`'s channel-instance section, same module-per-write-path
//! pattern this crate already uses. This file (Task 8) covers local users
//! and the shared password-hashing function; roles (Task 9) and bindings
//! (Task 10) are appended to it by later tasks in this plan.

use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHasher, SaltString};
use argon2::Argon2;
use sqlx::PgPool;

use crate::PrincipalId;

/// Username charset (A16: "matches identity's"). Neither `identity.rs`'s
/// channel-native subjects nor this crate's `"user"` table itself constrain
/// a username's characters at the database layer -- `identity.rs`'s OIDC
/// JIT usernames are `"{provider}:{subject}"`, which contain `:` and are
/// never validated by this function; they are written directly by
/// `resolve_or_provision_oidc`, never through `create_user`. This charset
/// applies only to locally-created users going through this API.
///
/// Lowercase ASCII letters, digits, `_`, `-`, and `.` -- widened from an
/// initial `[a-z0-9_]`-only draft (mirroring the manifest name pattern,
/// `crates/proto/schemas/manifest-tool.schema.json`'s `^[a-z0-9_]+$`) once
/// spec review pointed out that existing seeded and e2e usernames already
/// use hyphens (`e2e-local-admin`, `e2e-registry-admin`): a charset this
/// function itself would reject on `create_user` must not be narrower than
/// names the rest of the system already produces. Still excludes `:` and
/// `/`, which stay reserved for OIDC/channel-provider namespacing
/// elsewhere in this crate.
pub fn valid_username(username: &str) -> bool {
    !username.is_empty()
        && username.chars().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-' || c == '.'
        })
}

/// Service principals (`svc:<capability>`, docs/specs/2026-10-02-v2-capability-composition.md
/// §4.10). `:` is excluded from `valid_username`, which is exactly what makes this
/// namespace un-claimable by a human; `create_service_principal` is the only creator.
pub fn valid_service_principal_name(name: &str) -> bool {
    name.strip_prefix("svc:").is_some_and(|rest| {
        !rest.is_empty()
            && rest
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    })
}

/// A human auth path (password, identity link, group membership, OIDC)
/// was asked to act on a `kind='service'` principal.
#[derive(Debug)]
pub struct ServicePrincipalRefused(pub &'static str);
impl std::fmt::Display for ServicePrincipalRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "service principals cannot use {}", self.0)
    }
}
impl std::error::Error for ServicePrincipalRefused {}

/// The longest password (in bytes) any route hashes or verifies: argon2 cost grows with the input, so a body-sized password is a
/// cheap way to burn the server's CPU. Login treats a longer one as a failed login; the password routes answer `400 invalid_password`.
pub const MAX_PASSWORD_BYTES: usize = 1024;

/// Shared password validation + Argon2id hashing (A17: "password hashing
/// moves to a shared store function used by both seed and the API").
/// `Argon2::default()` is the same RFC 9106 low-memory recommended params
/// `seed_admin` always used -- unchanged, just relocated so both the
/// bootstrap admin and every locally-created user hash the identical way.
pub fn hash_password(password: &str) -> anyhow::Result<String> {
    if password.len() > MAX_PASSWORD_BYTES {
        anyhow::bail!("password must be at most {MAX_PASSWORD_BYTES} bytes");
    }
    // `chars().count()`, not `len()` -- `len()` counts UTF-8 bytes, so
    // three four-byte emoji (12 bytes) would pass a `len() < 12` check
    // while being only 3 characters, far short of a real 12-character
    // password.
    if password.chars().count() < 12 {
        anyhow::bail!("password must be at least 12 characters");
    }
    let salt = SaltString::generate(&mut OsRng);
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|e| anyhow::anyhow!("failed to hash password: {e}"))?
        .to_string();
    Ok(hash)
}

/// The outcome of `create_user` (A16): 201, or `UsernameTaken` (mapped to
/// 409 by the admin route, Task 15) -- never a silent overwrite.
#[derive(Debug)]
pub enum CreateUserOutcome {
    Created(PrincipalId),
    UsernameTaken,
}

/// A username failed `valid_username`, or a password shorter than 12
/// characters was supplied. Distinct from `CreateUserOutcome` so a caller
/// (the admin route) can map it to 400, not 409.
#[derive(Debug)]
pub struct InvalidUserInput {
    pub message: String,
    /// The input at fault: `"username"` or `"password"` (the admin route maps it to its code and `field`).
    pub field: &'static str,
}

impl std::fmt::Display for InvalidUserInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}
impl std::error::Error for InvalidUserInput {}

fn invalid_password(e: anyhow::Error) -> InvalidUserInput {
    InvalidUserInput { message: e.to_string(), field: "password" }
}

/// A `set_password` call named the built-in anonymous principal
/// (`crate::ANONYMOUS_PRINCIPAL`). Distinct from `InvalidUserInput` so the
/// admin route (Task 15) can map this to 409, not 400 -- see
/// `set_password`'s doc comment for why this is refused unconditionally.
#[derive(Debug)]
pub struct AnonymousPrincipalProtected;

impl std::fmt::Display for AnonymousPrincipalProtected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "cannot set a password on the built-in anonymous principal"
        )
    }
}
impl std::error::Error for AnonymousPrincipalProtected {}

/// Creates a local user (A16). `password: None` creates a channel-only
/// user (`password_hash` stays NULL -- cannot log in locally, but is
/// still reachable through a linked channel identity, matching
/// `identity::link_identity`'s existing create-only semantics). No
/// dominance/escalation guard here (A10): a brand-new user has zero
/// grants, so there is nothing for `dominates` to check yet.
pub async fn create_user(
    pool: &PgPool,
    username: &str,
    password: Option<&str>,
) -> anyhow::Result<CreateUserOutcome> {
    create_user_as(pool, username, password, None).await
}

/// `create_user` that, when `actor` is `Some`, writes the detail audit row (`user:<name>`, `user create`) in the same transaction
/// (docs/reviews/2026-12-06-rbac-review-triage.md F3).
pub async fn create_user_as(
    pool: &PgPool,
    username: &str,
    password: Option<&str>,
    actor: Option<uuid::Uuid>,
) -> anyhow::Result<CreateUserOutcome> {
    if !valid_username(username) {
        return Err(InvalidUserInput {
            message: format!(
                "{username:?} is not a valid username (must be non-empty, lowercase alphanumeric, '_', '-', or '.' only)"
            ),
            field: "username",
        }
        .into());
    }
    let password_hash = match password {
        Some(p) => Some(hash_password(p).map_err(invalid_password)?),
        None => None,
    };

    let mut tx = pool.begin().await?;
    let inserted: Option<uuid::Uuid> = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status, password_hash) VALUES ($1, 'active', $2)
           ON CONFLICT (username) DO NOTHING
           RETURNING id"#,
    )
    .bind(username)
    .bind(&password_hash)
    .fetch_optional(&mut *tx)
    .await?;
    if let (Some(actor), Some(_)) = (actor, inserted) {
        let reason = format!("user create: password={}", if password.is_some() { "set" } else { "none" });
        crate::audit::insert_admin_detail(&mut *tx, actor, &format!("user:{username}"), &reason).await?;
    }
    tx.commit().await?;

    Ok(match inserted {
        Some(id) => CreateUserOutcome::Created(PrincipalId(id)),
        None => CreateUserOutcome::UsernameTaken,
    })
}

/// Sets (or resets) `username`'s local password (A16). Returns `false` if
/// no such user exists (mapped to 404 by the admin route) -- the CALLER
/// (Task 15's route) is responsible for the target-user dominance guard
/// (A10) before this is ever invoked; this function itself performs no
/// authorization beyond the anonymous-principal guard below, matching
/// every other write function in this module.
///
/// **Refuses `crate::ANONYMOUS_PRINCIPAL` unconditionally**, returning
/// `Err(AnonymousPrincipalProtected)` (mapped to 409 by the admin route,
/// Task 15), keyed on the resolved principal id rather than on `username`
/// -- the anonymous principal's username (`"anonymous"`, migration
/// `0010_anonymous_principal.sql`) is incidental, its id is the fixed,
/// load-bearing identity. Anonymous is the zero-grant fallback every
/// unlinked channel user resolves to (`lib.rs`'s `ANONYMOUS_PRINCIPAL` doc
/// comment); giving it a password would turn it into a loginable account
/// nobody administers. This cannot be caught by the route-level dominance
/// guard (A10) alone: anonymous holds zero grants, so it is dominated by
/// every actor, including one with no business touching it.
///
/// OIDC JIT-provisioned users are deliberately NOT covered by this guard
/// -- setting a local password on one is an accepted fallback login path,
/// not a bug.
pub async fn set_password(pool: &PgPool, username: &str, password: &str) -> anyhow::Result<bool> {
    set_password_as(pool, username, password, None).await
}

/// `set_password` that, when `actor` is `Some`, writes the detail audit row (`user:<name>`, `password set`) in the same transaction
/// (docs/reviews/2026-12-06-rbac-review-triage.md F3). Never the password.
pub async fn set_password_as(
    pool: &PgPool,
    username: &str,
    password: &str,
    actor: Option<uuid::Uuid>,
) -> anyhow::Result<bool> {
    set_password_audited(pool, username, password, actor.map(|a| (a, "password set")), None).await
}

/// `POST /v1/password`: the user changes their own password. The same rules and the same stamp as [`set_password_as`] (every session
/// issued before it ends, the caller's included); the one audit row is the user's own, reason `changed own password`. Never the password.
///
/// Compare-and-swap: the update applies only while the stored hash is still `expected_hash`, the one the caller's current password was
/// verified against. `Ok(false)` therefore also means the password was changed (or the user removed) since: nothing is written, so a
/// concurrent change or an operator's reset is never overwritten by a request that verified the old password.
pub async fn change_own_password(
    pool: &PgPool,
    username: &str,
    new_password: &str,
    user: uuid::Uuid,
    expected_hash: &str,
) -> anyhow::Result<bool> {
    set_password_audited(pool, username, new_password, Some((user, "changed own password")), Some(expected_hash)).await
}

async fn set_password_audited(
    pool: &PgPool,
    username: &str,
    password: &str,
    audit: Option<(uuid::Uuid, &str)>,
    expected_hash: Option<&str>,
) -> anyhow::Result<bool> {
    let hash = hash_password(password).map_err(invalid_password)?;

    let existing: Option<(uuid::Uuid, String)> =
        sqlx::query_as(r#"SELECT id, kind FROM "user" WHERE username = $1"#)
            .bind(username)
            .fetch_optional(pool)
            .await?;
    let Some((id, kind)) = existing else {
        return Ok(false);
    };
    if id == crate::ANONYMOUS_PRINCIPAL {
        return Err(AnonymousPrincipalProtected.into());
    }
    if kind == "service" {
        return Err(ServicePrincipalRefused("a password").into());
    }

    // F4 (docs/reviews/2026-12-06-rbac-review-triage.md): the stamp ends every session issued before it (`user_session_state`).
    // `clock_timestamp()`, as for `status_changed_at`: the session's issue time comes from the same database clock.
    let mut tx = pool.begin().await?;
    let res = sqlx::query(
        r#"UPDATE "user" SET password_hash = $2, password_changed_at = clock_timestamp()
           WHERE id = $1 AND ($3::text IS NULL OR password_hash = $3)"#,
    )
    .bind(id)
    .bind(&hash)
    .bind(expected_hash)
    .execute(&mut *tx)
    .await?;
    let done = res.rows_affected() == 1;
    if let (Some((actor, reason)), true) = (audit, done) {
        crate::audit::insert_admin_detail(&mut *tx, actor, &format!("user:{username}"), reason).await?;
    }
    tx.commit().await?;
    Ok(done)
}

// ---------- disable/enable (S3-T4, A16/A22) ----------

/// A `set_user_status` call would disable the last remaining ACTIVE user
/// holding a literal `(admin, admin:*)` grant. Mirrors `AdminLockout` (A14)
/// -- distinct type so the admin route can map it to 409 the same way, and
/// so a caller's `match` can tell it apart from the escalation guard's own
/// `403` (`escalation::NotDominated`), which is a different failure: this
/// one is structural (the INSTALL would have no administrator left), not
/// actor-specific.
#[derive(Debug)]
pub struct LastActiveAdminLockout;
impl std::fmt::Display for LastActiveAdminLockout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "refusing to disable the last active user holding admin:*"
        )
    }
}
impl std::error::Error for LastActiveAdminLockout {}

/// `set_user_status`'s outcome: `Changed` on a real status flip, `Unchanged`
/// when `username` was already at `to_active`'s target status -- disable/
/// enable are desired-state verbs (idempotent, per the admin route's own
/// contract), not edge-triggered events, so calling either twice in a row
/// is not an error. `Erased`: a re-enable of an erased user was refused; nothing was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetUserStatusOutcome {
    Changed,
    Unchanged,
    Erased,
    /// `pending` -> `disabled` (the reject, R12/R13): the flip happened but NO `disabled` event was enqueued, because
    /// consumers never saw this user enabled.
    Rejected,
    /// An enable of a `pending` user was refused; nothing was written. The only `pending` -> `active` path is `approve_user`.
    Pending,
}

/// Whether the user with id `user_id` (text, cast to uuid) is `active`: `None` when no such user exists. The policy
/// engine's first check in `authorize()` (`crates/policy/src/sql.rs`).
pub async fn user_active_status(pool: &PgPool, user_id: &str) -> anyhow::Result<Option<bool>> {
    let active: Option<bool> =
        sqlx::query_scalar(r#"SELECT status = 'active' FROM "user" WHERE id = $1::uuid"#)
            .bind(user_id)
            .fetch_optional(pool)
            .await?;
    Ok(active)
}

// User-table lookups moved out of the coordinator (spec docs/specs/2026-11-30-v2-store-boundary.md S2/S4/S6): one function
// per distinct SQL text, the text moved verbatim, the raw `sqlx::Error` and the `fetch_optional` shape returned so each
// call site keeps its own error mapping. A former `fetch_one` site maps `None` to `sqlx::Error::RowNotFound` itself.

/// `(id, username, status, created_at, status_changed_at, integration)`: one row of the admin user API. `integration` is the
/// delegated-access label (migration 0102; docs/specs/2026-12-05-v2-delegated-access.md D11).
pub type UserRow = (
    uuid::Uuid,
    String,
    String,
    Option<chrono::DateTime<chrono::Utc>>,
    chrono::DateTime<chrono::Utc>,
    bool,
);

/// `SELECT id FROM "user" WHERE username = $1`.
pub async fn user_id_by_username(
    db: impl sqlx::PgExecutor<'_>,
    username: &str,
) -> Result<Option<uuid::Uuid>, sqlx::Error> {
    sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = $1"#)
        .bind(username)
        .fetch_optional(db)
        .await
}

/// `SELECT username FROM "user" WHERE id = $1`.
pub async fn username_by_id(
    db: impl sqlx::PgExecutor<'_>,
    id: uuid::Uuid,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(r#"SELECT username FROM "user" WHERE id = $1"#)
        .bind(id)
        .fetch_optional(db)
        .await
}

/// `SELECT id, username FROM "user" WHERE id = ANY($1)`: the usernames of the given ids (unknown ids are absent).
pub async fn usernames_by_ids(
    db: impl sqlx::PgExecutor<'_>,
    ids: &[uuid::Uuid],
) -> Result<Vec<(uuid::Uuid, String)>, sqlx::Error> {
    sqlx::query_as(r#"SELECT id, username FROM "user" WHERE id = ANY($1)"#)
        .bind(ids)
        .fetch_all(db)
        .await
}

/// `SELECT id, kind FROM "user" WHERE username = $1`.
pub async fn user_id_kind_by_username(
    db: impl sqlx::PgExecutor<'_>,
    username: &str,
) -> Result<Option<(uuid::Uuid, String)>, sqlx::Error> {
    sqlx::query_as(r#"SELECT id, kind FROM "user" WHERE username = $1"#)
        .bind(username)
        .fetch_optional(db)
        .await
}

/// `SELECT id, kind, status FROM "user" WHERE username = $1`.
pub async fn user_id_kind_status_by_username(
    db: impl sqlx::PgExecutor<'_>,
    username: &str,
) -> Result<Option<(uuid::Uuid, String, String)>, sqlx::Error> {
    sqlx::query_as(r#"SELECT id, kind, status FROM "user" WHERE username = $1"#)
        .bind(username)
        .fetch_optional(db)
        .await
}

/// `SELECT id, status, kind FROM "user" WHERE username = $1` (the erase route's column order).
pub async fn user_id_status_kind_by_username(
    db: impl sqlx::PgExecutor<'_>,
    username: &str,
) -> Result<Option<(uuid::Uuid, String, String)>, sqlx::Error> {
    sqlx::query_as(r#"SELECT id, status, kind FROM "user" WHERE username = $1"#)
        .bind(username)
        .fetch_optional(db)
        .await
}

/// `SELECT status FROM "user" WHERE id = $1`.
pub async fn user_status_by_id(
    db: impl sqlx::PgExecutor<'_>,
    id: uuid::Uuid,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(r#"SELECT status FROM "user" WHERE id = $1"#)
        .bind(id)
        .fetch_optional(db)
        .await
}

/// `SELECT status = 'active' FROM "user" WHERE id = $1` (uuid bind; `user_active_status` is the text-bind form).
pub async fn user_is_active(
    db: impl sqlx::PgExecutor<'_>,
    id: uuid::Uuid,
) -> Result<Option<bool>, sqlx::Error> {
    sqlx::query_scalar(r#"SELECT status = 'active' FROM "user" WHERE id = $1"#)
        .bind(id)
        .fetch_optional(db)
        .await
}

/// `(status = 'active', GREATEST(status_changed_at, password_changed_at))` of user `id`: the admin session check. A session issued before
/// the second value (the last status transition or password set, docs/reviews/2026-12-06-rbac-review-triage.md F4) is refused.
pub async fn user_session_state(
    db: impl sqlx::PgExecutor<'_>,
    id: uuid::Uuid,
) -> Result<Option<(bool, chrono::DateTime<chrono::Utc>)>, sqlx::Error> {
    sqlx::query_as(
        r#"SELECT status = 'active', GREATEST(status_changed_at, password_changed_at) FROM "user" WHERE id = $1"#,
    )
    .bind(id)
    .fetch_optional(db)
    .await
}

/// `SELECT kind, status, token_epoch FROM "user" WHERE id = $1`: the gateway's service-mode check.
pub async fn user_kind_status_token_epoch(
    db: impl sqlx::PgExecutor<'_>,
    id: uuid::Uuid,
) -> Result<Option<(String, String, i32)>, sqlx::Error> {
    sqlx::query_as(r#"SELECT kind, status, token_epoch FROM "user" WHERE id = $1"#)
        .bind(id)
        .fetch_optional(db)
        .await
}

/// `SELECT id, password_hash, status, kind FROM "user" WHERE username = $1`: the local authenticator's row.
pub async fn user_login_row_by_username(
    db: impl sqlx::PgExecutor<'_>,
    username: &str,
) -> Result<Option<(uuid::Uuid, Option<String>, String, String)>, sqlx::Error> {
    sqlx::query_as(r#"SELECT id, password_hash, status, kind FROM "user" WHERE username = $1"#)
        .bind(username)
        .fetch_optional(db)
        .await
}

/// `SELECT EXISTS(SELECT 1 FROM "user" WHERE id = $1 AND kind = 'human')`.
pub async fn user_is_human(db: impl sqlx::PgExecutor<'_>, id: uuid::Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(r#"SELECT EXISTS(SELECT 1 FROM "user" WHERE id = $1 AND kind = 'human')"#)
        .bind(id)
        .fetch_one(db)
        .await
}

/// `SELECT EXISTS(SELECT 1 FROM "user" WHERE id = $1 AND status = 'active' AND kind = 'human')`.
pub async fn user_is_active_human(
    db: impl sqlx::PgExecutor<'_>,
    id: uuid::Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        r#"SELECT EXISTS(SELECT 1 FROM "user" WHERE id = $1 AND status = 'active' AND kind = 'human')"#,
    )
    .bind(id)
    .fetch_one(db)
    .await
}

/// `SELECT id, username, status, created_at, status_changed_at, integration FROM "user" WHERE username = $1`.
pub async fn user_row_by_username(
    db: impl sqlx::PgExecutor<'_>,
    username: &str,
) -> Result<Option<UserRow>, sqlx::Error> {
    sqlx::query_as(
        r#"SELECT id, username, status, created_at, status_changed_at, integration FROM "user" WHERE username = $1"#,
    )
    .bind(username)
    .fetch_optional(db)
    .await
}

/// `(username, integration)` of the user `id`: what a user reference (`{id, username, integration}`) needs; `None` for no such user.
pub async fn username_and_integration(
    db: impl sqlx::PgExecutor<'_>,
    id: uuid::Uuid,
) -> Result<Option<(String, bool)>, sqlx::Error> {
    sqlx::query_as(r#"SELECT username, integration FROM "user" WHERE id = $1"#)
        .bind(id)
        .fetch_optional(db)
        .await
}

/// `SELECT id, username, integration FROM "user" WHERE id = ANY($1)`: what the user references of one page need, in ONE query
/// (unknown ids are absent). An erased user's tombstone row still holds the old username: it is not returned, so a reference to an
/// erased user is the unresolved form.
pub async fn user_refs_by_ids(
    db: impl sqlx::PgExecutor<'_>,
    ids: &[uuid::Uuid],
) -> Result<Vec<(uuid::Uuid, String, bool)>, sqlx::Error> {
    sqlx::query_as(r#"SELECT id, username, integration FROM "user" WHERE id = ANY($1) AND erased_at IS NULL"#)
        .bind(ids)
        .fetch_all(db)
        .await
}

/// The admin user list: keyset on `username` (`after`, exclusive), optional exact `status`, optional half-open `created_at` window
/// `[since, until)` (NULL for pre-upgrade rows, which a window excludes), at most `limit` rows.
pub async fn list_users_page(
    db: impl sqlx::PgExecutor<'_>,
    after: Option<String>,
    limit: i64,
    status: Option<String>,
    since: Option<chrono::DateTime<chrono::Utc>>,
    until: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<Vec<UserRow>, sqlx::Error> {
    sqlx::query_as(
        r#"SELECT id, username, status, created_at, status_changed_at, integration FROM "user"
           WHERE ($1::text IS NULL OR username > $1)
             AND ($3::text IS NULL OR status = $3)
             AND ($4::timestamptz IS NULL OR created_at >= $4)
             AND ($5::timestamptz IS NULL OR created_at < $5)
           ORDER BY username LIMIT $2"#,
    )
    .bind(after)
    .bind(limit)
    .bind(status)
    .bind(since)
    .bind(until)
    .fetch_all(db)
    .await
}

/// Sets `username`'s `"user".status` to `'active'` (`to_active: true`) or
/// `'disabled'` (S3-T4, A16/A22). Returns `Ok(None)` for an unknown
/// username, matching every other `set_*`/`delete_*` "missing row" shape in
/// this crate.
///
/// The actor's own escalation/dominance guard (A10, the target's-effective-
/// grants check `not_dominated`) and the disable-self refusal are the
/// CALLER's job (the admin route), same division of labor as
/// `set_password`: this function performs no actor-aware authorization at
/// all. What it DOES enforce is the guard below, which is structural, not
/// actor-specific -- no actor should ever be able to trigger it, dominance
/// or not.
///
/// Locked on `user:<username>` (advisory lock, same construction every
/// other write in this module uses for its own lock key) so the lockout
/// count and the `UPDATE` are atomic against a concurrent disable of a
/// DIFFERENT admin: two concurrent calls that would otherwise both count
/// "1 other active admin remaining" and both proceed, leaving zero, instead
/// serialize -- whichever commits first is counted by the second.
///
/// Refuses (`LastActiveAdminLockout`, mirrors A14) disabling the last
/// ACTIVE user holding `(admin, admin:*)` via a DIRECT `subject_kind='user'`
/// role binding -- checked only when `to_active == false`; enabling can
/// only ever add an active admin:* holder back, never remove one. Group-
/// bound roles never count: A12 already makes `admin:*` unreachable through
/// a group binding (`create_binding`/`put_role`'s own `GroupSuperuserRefused`
/// guards), so this mirrors that same exclusion rather than introducing a
/// new one.
///
/// (S3-T4 fix round 2) A real status flip also stamps `status_changed_at =
/// now()`, in the same `UPDATE` -- this is what lets `authenticated_principal_with_kind`
/// (`admin/mod.rs`) refuse a bearer token issued before the most recent
/// disable/enable transition, so re-enabling a principal never silently
/// resurrects a session that was live before they were disabled. An
/// `Unchanged` call (the branch above, already returned) touches neither
/// column: idempotency means "no write happened," not "the timestamp moved
/// anyway."
///
/// (#99) A real flip also enqueues the lifecycle event (`disabled`/`enabled`) for every capability declaring the matching
/// hook, in this same transaction and stamped with the new `status_changed_at`; a rolled-back or `Unchanged` call enqueues
/// nothing. A re-enable of an erased user returns `Erased` and writes nothing.
///
/// Writes no audit row; `set_user_status_as` is the same write plus the status-change audit row (R15).
pub async fn set_user_status(
    pool: &PgPool,
    username: &str,
    to_active: bool,
) -> anyhow::Result<Option<SetUserStatusOutcome>> {
    set_user_status_as(pool, username, to_active, None).await
}

/// `set_user_status` that, when `actor` is `Some`, audits a real change (`Changed`/`Rejected`) in the same transaction:
/// resource `user:<username>`, verb `admin`, reason `enable` / `disable` / `disable;from=pending`.
pub async fn set_user_status_as(
    pool: &PgPool,
    username: &str,
    to_active: bool,
    actor: Option<uuid::Uuid>,
) -> anyhow::Result<Option<SetUserStatusOutcome>> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("user:{username}"))
        .execute(&mut *tx)
        .await?;

    let row: Option<(uuid::Uuid, String, bool, bool)> = sqlx::query_as(
        r#"SELECT id, status, erased_at IS NOT NULL, kind = 'human' FROM "user" WHERE username = $1 FOR UPDATE"#,
    )
    .bind(username)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((id, current_status, erased, is_human)) = row else {
        return Ok(None);
    };

    // #99: an erased user is terminal. Checked BEFORE the `Unchanged` shortcut and the UPDATE, so no later writer path can
    // resurrect the tombstone. Disabling it is the ordinary `Unchanged` (it is already disabled).
    if to_active && erased {
        tx.rollback().await?;
        return Ok(Some(SetUserStatusOutcome::Erased));
    }

    // Pending users: enable is refused (approve is the explicit act); disable is the reject (R12, R13).
    if current_status == "pending" && to_active {
        tx.rollback().await?;
        return Ok(Some(SetUserStatusOutcome::Pending));
    }
    let rejecting = current_status == "pending" && !to_active;

    let target_status = if to_active { "active" } else { "disabled" };
    if current_status == target_status {
        tx.commit().await?;
        return Ok(Some(SetUserStatusOutcome::Unchanged));
    }

    // A pending row is not an active admin: rejecting it can never reduce the active admin:* count, so skip the guard.
    if !to_active && !rejecting {
        // Only relevant when the TARGET itself directly holds `admin:*` --
        // disabling anyone else can never reduce the active admin:* holder
        // count, so skip the guard (and its lock) entirely rather than
        // running a query whose answer never matters. (Fix: an earlier
        // version ran this unconditionally, so disabling ANY user in an
        // install with zero admin:* holders at all -- e.g. one where the
        // sole administrator only holds `admin:users` -- was wrongly
        // refused.)
        let target_holds_admin_star: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM role_binding rb \
             JOIN role_permission rp ON rp.role_id = rb.role_id \
             WHERE rb.subject_kind = 'user' AND rb.subject_id = $1 \
                AND rp.verb = 'admin' AND rp.resource = 'admin:*')",
        )
        .bind(id.to_string())
        .fetch_one(&mut *tx)
        .await?;

        if target_holds_admin_star {
            // A second, FIXED advisory lock (distinct from `user:<username>`
            // above), taken only on this path: serializes this count+guard
            // against every OTHER concurrent disable of a DIFFERENT admin:*
            // holder, which the per-username lock alone does not -- two
            // requests disabling two DIFFERENT admin:* holders lock two
            // DIFFERENT `user:<username>` keys, so without this they could
            // each read "at least one other active holder remains" before
            // either commits, and both succeed, leaving zero. This is the
            // one path worth paying a global lock for; every other disable/
            // enable call (the overwhelming majority) never touches it.
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('admin-lockout-guard', 0))")
                .execute(&mut *tx)
                .await?;

            let remaining_active_admins: i64 = sqlx::query_scalar(
                "SELECT COUNT(DISTINCT rb.subject_id) FROM role_binding rb \
                 JOIN role_permission rp ON rp.role_id = rb.role_id \
                    AND rp.verb = 'admin' AND rp.resource = 'admin:*' \
                 JOIN \"user\" u ON u.id::text = rb.subject_id \
                 WHERE rb.subject_kind = 'user' AND u.status = 'active' AND u.id != $1",
            )
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
            if remaining_active_admins == 0 {
                return Err(LastActiveAdminLockout.into());
            }
        }
    }

    // S3-T4 fix round 2: `status_changed_at` is stamped in the SAME
    // statement that flips `status`, never a separate write -- the two
    // must never be able to observe different values of "did the status
    // just change" (a session-lookup race between them, however narrow,
    // would defeat the point: `authenticated_principal_with_kind` compares a
    // session's `issued_at` against this exact column to refuse a token
    // issued before the most recent disable/enable transition).
    // `clock_timestamp()`, not `now()`: this runs inside a transaction that
    // first takes locks, and `now()` is transaction-START time -- it would
    // backdate the transition by the lock wait, slightly widening the
    // window in which a session issued just before it still passes.
    let stamped: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
        r#"UPDATE "user" SET status = $2, status_changed_at = clock_timestamp() WHERE id = $1 RETURNING status_changed_at"#,
    )
    .bind(id)
    .bind(target_status)
    .fetch_one(&mut *tx)
    .await?;

    // #99: the lifecycle event commits (or rolls back) with the flip.
    // Service principals are out of scope for lifecycle events: flip, but announce nothing.
    // R13: a reject (pending -> disabled) announces NOTHING: consumers never saw the user enabled.
    if is_human && !rejecting {
        crate::lifecycle_outbox::enqueue_in_tx(
            &mut tx,
            id,
            if to_active { "enabled" } else { "disabled" },
            stamped,
        )
        .await?;
    }
    if let Some(actor) = actor {
        let reason = match (to_active, rejecting) {
            (true, _) => "enable",
            (false, false) => "disable",
            (false, true) => "disable;from=pending",
        };
        crate::audit::insert_audit(
            &mut *tx,
            actor,
            "admin",
            &crate::audit::scrub_audit_text(&format!("user:{username}"), 512),
            "allow",
            reason,
            None,
        )
        .await?;
    }

    tx.commit().await?;
    Ok(Some(if rejecting {
        SetUserStatusOutcome::Rejected
    } else {
        SetUserStatusOutcome::Changed
    }))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApproveOutcome {
    Approved,
    /// The user exists but is not pending; carries the current status. Nothing was written.
    NotPending(String),
}

/// `pending` -> `active` (R12): same per-username advisory lock as `set_user_status_as`, stamps `status_changed_at`,
/// enqueues `enabled` for a human, audits `approve` when `actor` is given. `Ok(None)` for an unknown username.
pub async fn approve_user(
    pool: &PgPool,
    username: &str,
    actor: Option<uuid::Uuid>,
) -> anyhow::Result<Option<ApproveOutcome>> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("user:{username}"))
        .execute(&mut *tx)
        .await?;
    let row: Option<(uuid::Uuid, String, bool)> =
        sqlx::query_as(r#"SELECT id, status, kind = 'human' FROM "user" WHERE username = $1 FOR UPDATE"#)
            .bind(username)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((id, status, is_human)) = row else {
        return Ok(None);
    };
    if status != "pending" {
        tx.rollback().await?;
        return Ok(Some(ApproveOutcome::NotPending(status)));
    }
    let stamped: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
        r#"UPDATE "user" SET status = 'active', status_changed_at = clock_timestamp() WHERE id = $1 RETURNING status_changed_at"#,
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if is_human {
        crate::lifecycle_outbox::enqueue_in_tx(&mut tx, id, "enabled", stamped).await?;
    }
    if let Some(actor) = actor {
        crate::audit::insert_audit(
            &mut *tx,
            actor,
            "admin",
            &crate::audit::scrub_audit_text(&format!("user:{username}"), 512),
            "allow",
            "approve",
            None,
        )
        .await?;
    }
    tx.commit().await?;
    Ok(Some(ApproveOutcome::Approved))
}

// ---------- roles (Task 9, A5/A6) ----------

/// `true` for the one role every admin bootstrap depends on (`admin`,
/// `seed_admin`) and every schedule-owned role (`schedule-invoke-<id>-
/// <kind>`, `crates/store/src/schedule.rs`'s `grant_schedule_invoke`) --
/// both are refused for `PUT`/`DELETE`/bind through the admin API (A6).
/// `admin` is protected because editing it via the API risks locking out
/// every administrator; schedule roles are owned by schedule lifecycle
/// code, not an operator. `starts_with` is case-sensitive, and every real
/// schedule role name is built from a literal lowercase prefix plus a
/// UUID's lowercase `Display` form (`schedule.rs`), so there is no
/// differently-cased string that both collides with a real schedule role
/// and evades this check.
///
/// **A DELETE or bind call site should use `is_bind_or_delete_protected_
/// role_name` below instead** (quality-review follow-up, D4 Task 2): it is
/// strictly wider (covers everything this function does, plus
/// `unverified-ceiling`), and only PUT is safe to gate on this narrower
/// check alone.
pub fn is_protected_role_name(name: &str) -> bool {
    name == "admin" || name.starts_with("schedule-invoke-")
}

/// D4 U4: `true` for a role name whose DELETE and BIND are refused via
/// the admin API. Strictly wider than `is_protected_role_name` (PUT-time
/// protection): everything protected from PUT is protected here too,
/// PLUS the two trust-cap roles (`unverified-ceiling`, `attested-ceiling`) -- deleting either would reopen the trust
/// cap it enforces (the unverified-channel cap or the attested-channel cap), and binding either directly to a user, group, or
/// channel_instance would let it act as an ordinary grantor/ceiling
/// contributor instead of the read-by-name sentinel
/// `SqlPolicyEngine::authorize()` expects. `unverified-ceiling` is
/// deliberately NOT added to `is_protected_role_name` itself -- an
/// operator must still be able to `PUT /admin/roles/unverified-ceiling`
/// to widen or narrow it, exactly like any other role.
pub fn is_bind_or_delete_protected_role_name(name: &str) -> bool {
    is_protected_role_name(name) || name == "unverified-ceiling" || name == "attested-ceiling"
}

fn safe_charset(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// Same charset as `safe_charset` plus `-` and `/` (e2e definition-of-done
/// fix: real resource NAMES already contain hyphens the original charset
/// rejected -- channel_instance ids (`^[a-z0-9-]+$`), catalog credential
/// ids (`^[a-z0-9-]+$`), and schedule ids (UUIDs, which are hyphenated).
/// `/` was added for gate-4 (registry_authz_dod / unverified_ceiling): every
/// coordinator built-in tool is namespaced `kubeclaw/<name>` (see
/// `READ_MESSAGE_TOOL`, `SCHEDULE_TURN_TOOL`), so `tool:kubeclaw/read_message`
/// is a real, already-granted resource string (crates/coordinator/tests/
/// read_message.rs, turn_loop.rs) -- a PUT that reads back a role holding it
/// and writes the same desired state must not be rejected as invalid.
/// Used only for the NAME half of a resource string; the KIND half stays
/// on `safe_charset` unchanged.
///
/// Stronger safety argument than "matching is kind-prefix-scoped and never
/// treats this as a path" (spec-review follow-up, gate-4): no
/// attacker/operator-chosen name can ever reach this widened charset at
/// all. Every REGISTERED tool/capability name is schema-pinned to
/// `^[a-z0-9_]+$` (`crates/proto/schemas/manifest-tool.schema.json`,
/// `manifest-capability.schema.json`) -- no hyphen, no slash, enforced
/// before any manifest write -- and `is_reserved_name`
/// (crates/coordinator/src/admin/validation.rs) separately refuses any
/// registered name starting with `kubeclaw`/`kubeclaw_`/`kubeclaw-`,
/// whose own doc comment states directly: the manifest charset "can never
/// contain '/', so a literal `kubeclaw/` prefix check would be dead code
/// -- the coordinator's own built-ins use that separator precisely
/// because manifests cannot." So `/` in a `tool:`/`capability:` resource
/// NAME is only ever reachable by the coordinator's own fixed
/// `kubeclaw/<name>` literals, never by anything a registry caller
/// supplies -- this charset widening has no exploitable surface, it only
/// makes the validator stop rejecting a shape the product itself already
/// produces.
fn safe_name_charset(s: &str) -> bool {
    !s.is_empty()
        && s.chars().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-' || c == '/'
        })
        // `/` is only meaningful as a SINGLE namespace separator (the
        // `kubeclaw/<name>` builtin-tool convention) -- a leading or
        // trailing slash, or a run of two or more, is not a real name
        // any current caller produces, and letting it through would widen
        // the charset further than the one shape this fix exists for.
        && !s.starts_with('/')
        && !s.ends_with('/')
        && !s.contains("//")
}

/// `"kind:name"` or `"kind:*"` (A5) -- closes the "free text, no CHECK" gap
/// `role_permission.resource` has had since 0002_rbac.sql. `kind` is
/// `safe_charset` (`[a-z0-9_]+`); `name` is `safe_name_charset`
/// (`[a-z0-9_-]+`, e2e fix: hyphens are real, e.g. `channel:slack-prod`,
/// `credential:echo-passthrough`, `schedule:<uuid>`) or exactly the
/// wildcard `"*"`. `split_once(':')` means a resource with a SECOND colon
/// (`"tool:a:b"`) puts `"a:b"` into `name`, which contains `:` and so is
/// rejected by both `name == "*"` and `safe_name_charset` -- no separate
/// check is needed to refuse a second colon.
pub fn valid_resource_string(resource: &str) -> bool {
    match resource.split_once(':') {
        Some((kind, name)) => safe_charset(kind) && (name == "*" || safe_name_charset(name)),
        None => false,
    }
}

/// N2: the ONE rule for "this raw capability-tool name can carry a per-tool grant": `^[a-z0-9_-]+$`
/// (docs/specs/2026-10-24-v2-tool-grants-and-task-progress.md G5). Used by the coordinator's
/// `capability_tool_resource` and by `task::create_task` (`origin_tool`), so the two can never disagree.
/// A name outside it has no per-tool resource and falls back to `capability:<c>`.
pub fn safe_tool_name(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// The only three verbs `role_permission.verb`'s own CHECK constraint
/// allows (0002_rbac.sql) -- duplicated here as a pure function so the
/// admin route (Task 13) can reject an unknown verb with a 400 naming it,
/// before ever reaching the database's own CHECK violation.
pub fn valid_verb(verb: &str) -> bool {
    matches!(verb, "invoke" | "read" | "admin")
}

/// `^[a-z0-9_-]{1,64}$` (controller ruling, Task 9 fix round 1): `role.name`
/// itself was never validated before `put_role` wrote it -- `safe_charset`
/// plus `-` (roles are commonly hyphenated, e.g. `dod-user`, mirroring
/// `valid_username`'s charset above) and a 64-character length cap, since
/// `role.name` is `TEXT` with no length constraint at the database layer
/// (0002_rbac.sql). Does not, by itself, decide whether a name is
/// PROTECTED (`is_protected_role_name` is the separate, narrower check for
/// that); a name can be well-formed by this function and still be refused
/// by `is_protected_role_name`.
pub fn valid_role_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Permission {
    pub verb: String,
    pub resource: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Role {
    pub name: String,
    pub permissions: Vec<Permission>,
}

/// A5: an update logs the old/new permission diff -- `Updated` carries the
/// pre-write set for the CALLER (Task 13's route) to log, the same shape
/// `registry::PutOutcome::Updated { old_credentials }` already uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RolePutOutcome {
    Created,
    Updated { old_permissions: Vec<Permission> },
}

/// `put_role`/`delete_role` refused: `name` is `admin` or matches
/// `schedule-invoke-*` (A6).
#[derive(Debug)]
pub struct ProtectedRole(pub String);

impl std::fmt::Display for ProtectedRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "role {:?} is protected and cannot be written or deleted via the admin API",
            self.0
        )
    }
}
impl std::error::Error for ProtectedRole {}

/// `delete_role` refused because channel instances still name the role as
/// their `ceiling_role` override (migration 0041, FK RESTRICT).
#[derive(Debug)]
pub struct RoleInUse {
    pub role: String,
    pub instances: Vec<String>,
}

impl std::fmt::Display for RoleInUse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "role {:?} is the ceiling_role of channel instance(s): {}",
            self.role,
            self.instances.join(", ")
        )
    }
}
impl std::error::Error for RoleInUse {}

/// `put_role` refused: a permission's `verb` or `resource` failed
/// validation. Carries a message naming which one and why.
#[derive(Debug)]
pub struct InvalidPermission(pub String);

impl std::fmt::Display for InvalidPermission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for InvalidPermission {}

/// `put_role` refused: `name` itself failed `valid_role_name`. Distinct
/// from `InvalidPermission` (which is about the permission list) so Task
/// 13's admin route can tell apart a malformed role name from a malformed
/// permission, both otherwise a 400.
#[derive(Debug)]
pub struct InvalidRoleName(pub String);

impl std::fmt::Display for InvalidRoleName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for InvalidRoleName {}

/// Replaces `name`'s entire permission set atomically (A5: desired state,
/// not incremental grant/revoke). Locked on `role:<name>` for the same
/// create/update-race reason every other `put_*` in this crate is locked.
/// Refuses outright (`ProtectedRole`) for `admin`/`schedule-invoke-*`
/// before any write, validates `name` itself against `valid_role_name`
/// (`InvalidRoleName` if it fails), and validates every permission's
/// `verb`/`resource` before any write too -- an invalid permission
/// anywhere in the batch aborts the whole call with `InvalidPermission`,
/// leaving the existing row (if any) completely untouched (no partial
/// write). Also refuses (still `InvalidPermission`) a batch containing the
/// same `(verb, resource)` pair twice: `role_permission`'s PK is exactly
/// that pair (0002_rbac.sql), so an undetected duplicate would otherwise
/// surface as a raw `23505` unique-violation from the second `INSERT`
/// instead of a typed 400 -- rejected rather than silently deduped, since
/// a duplicate in the request is caller error, not something to paper
/// over. This refusal is
/// the escalation guard's (A9, Task 13) PARTNER check, not a substitute
/// for it: this function only protects system-owned roles by NAME, it has
/// no notion of "does the actor already hold these permissions" (that
/// lives in the coordinator layer, calling `kubeclaw_policy::dominates`,
/// since this crate cannot depend on `kubeclaw_policy`).
pub async fn put_role(
    pool: &PgPool,
    name: &str,
    permissions: &[Permission],
) -> anyhow::Result<RolePutOutcome> {
    put_role_as(pool, name, permissions, |_| Ok(()), None).await
}

/// A permission set as it is named in an audit reason: `[verb resource, ...]`.
fn permission_list(permissions: &[Permission]) -> String {
    let items: Vec<String> = permissions.iter().map(|p| format!("{} {}", p.verb, p.resource)).collect();
    format!("[{}]", items.join(", "))
}

/// `put_role` that, when `actor` is `Some`, writes the detail audit row (`role:<name>`, the old and the new permission set) in the same
/// transaction (docs/reviews/2026-12-06-rbac-review-triage.md F3). `check_old` runs on the role's CURRENT permission set (empty for a new
/// role), loaded under the `role:<name>` lock, before any write; an `Err` aborts with nothing written (F5: the admin route's dominance
/// check over the old set, TOCTOU-safe as `delete_role`'s).
pub async fn put_role_as<F>(
    pool: &PgPool,
    name: &str,
    permissions: &[Permission],
    check_old: F,
    actor: Option<uuid::Uuid>,
) -> anyhow::Result<RolePutOutcome>
where
    F: FnOnce(&[Permission]) -> anyhow::Result<()>,
{
    if is_protected_role_name(name) {
        return Err(ProtectedRole(name.to_string()).into());
    }
    if !valid_role_name(name) {
        return Err(InvalidRoleName(format!(
            "{name:?} is not a valid role name (must be 1-64 characters, lowercase alphanumeric, '_' or '-' only)"
        ))
        .into());
    }
    let mut seen: std::collections::HashSet<(&str, &str)> = std::collections::HashSet::new();
    for p in permissions {
        if !valid_verb(&p.verb) {
            return Err(InvalidPermission(format!("{:?} is not a valid verb", p.verb)).into());
        }
        if !valid_resource_string(&p.resource) {
            return Err(InvalidPermission(format!(
                "{:?} is not a valid resource string (must be \"kind:name\" or \"kind:*\")",
                p.resource
            ))
            .into());
        }
        if !seen.insert((p.verb.as_str(), p.resource.as_str())) {
            return Err(InvalidPermission(format!(
                "duplicate permission ({:?}, {:?}) in the same put_role call",
                p.verb, p.resource
            ))
            .into());
        }
    }

    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("role:{name}"))
        .execute(&mut *tx)
        .await?;

    let existed: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM role WHERE name = $1)")
        .bind(name)
        .fetch_one(&mut *tx)
        .await?;

    let old_permissions: Vec<Permission> = if existed {
        sqlx::query_as::<_, (String, String)>(
            "SELECT rp.verb, rp.resource FROM role_permission rp \
             JOIN role r ON r.id = rp.role_id WHERE r.name = $1 \
             ORDER BY rp.verb, rp.resource",
        )
        .bind(name)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .map(|(verb, resource)| Permission { verb, resource })
        .collect()
    } else {
        Vec::new()
    };
    check_old(&old_permissions)?;

    let role_id: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO role (name) VALUES ($1) \
         ON CONFLICT (name) DO UPDATE SET name = EXCLUDED.name RETURNING id",
    )
    .bind(name)
    .fetch_one(&mut *tx)
    .await?;

    // A12, the other direction (controller ruling, Task 10): create_binding
    // refuses binding a SUPERUSER-containing role to a group, but a role can
    // just as easily acquire the SUPERUSER grant *after* it already has a
    // group binding -- a plain PUT that adds `(admin, admin:*)` to a role
    // some group is already bound to would silently create the same
    // IdP-controlled-root hole A12 exists to close. Checked under this same
    // `role:<name>` lock, before the permission-set write, so the two
    // checks (this one and create_binding's) serialise against each other:
    // one can never sneak the forbidden state past the other mid-flight.
    let sets_superuser = permissions
        .iter()
        .any(|p| p.verb == "admin" && p.resource == "admin:*");
    if sets_superuser {
        let has_group_binding: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM role_binding WHERE role_id = $1 AND subject_kind = 'group')",
        )
        .bind(role_id)
        .fetch_one(&mut *tx)
        .await?;
        if has_group_binding {
            return Err(GroupSuperuserRefused.into());
        }
    }

    sqlx::query("DELETE FROM role_permission WHERE role_id = $1")
        .bind(role_id)
        .execute(&mut *tx)
        .await?;
    for p in permissions {
        sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, $2, $3)")
            .bind(role_id)
            .bind(&p.verb)
            .bind(&p.resource)
            .execute(&mut *tx)
            .await?;
    }
    if let Some(actor) = actor {
        let reason = match existed {
            true => format!("role put: updated; old={} new={}", permission_list(&old_permissions), permission_list(permissions)),
            false => format!("role put: created; new={}", permission_list(permissions)),
        };
        crate::audit::insert_admin_detail(&mut *tx, actor, &format!("role:{name}"), &reason).await?;
    }

    tx.commit().await?;
    Ok(if existed {
        RolePutOutcome::Updated { old_permissions }
    } else {
        RolePutOutcome::Created
    })
}

pub async fn get_role(pool: &PgPool, name: &str) -> anyhow::Result<Option<Role>> {
    let role_id: Option<uuid::Uuid> = sqlx::query_scalar("SELECT id FROM role WHERE name = $1")
        .bind(name)
        .fetch_optional(pool)
        .await?;
    let Some(role_id) = role_id else {
        return Ok(None);
    };
    let permissions: Vec<Permission> = sqlx::query_as::<_, (String, String)>(
        "SELECT verb, resource FROM role_permission WHERE role_id = $1 ORDER BY verb, resource",
    )
    .bind(role_id)
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|(verb, resource)| Permission { verb, resource })
    .collect();
    Ok(Some(Role {
        name: name.to_string(),
        permissions,
    }))
}

pub async fn list_roles(pool: &PgPool) -> anyhow::Result<Vec<Role>> {
    let names: Vec<String> = sqlx::query_scalar("SELECT name FROM role ORDER BY name")
        .fetch_all(pool)
        .await?;
    let mut roles = Vec::with_capacity(names.len());
    for name in names {
        if let Some(role) = get_role(pool, &name).await? {
            roles.push(role);
        }
    }
    Ok(roles)
}

/// Cascades `role_permission` and `role_binding` (both FK `ON DELETE
/// CASCADE` to `role`, 0002_rbac.sql) -- deleting a role revokes every
/// grant and every binding it carried, in one statement, by construction.
/// Refuses (`ProtectedRole`) for `admin`/`schedule-invoke-*` (A6).
///
/// Locked on `role:<name>` (fix round 2, Task 10), the same advisory lock
/// `put_role`/`create_binding` take, so a concurrent `create_binding` can
/// never commit its `role` lookup against a row this call is in the middle
/// of deleting: without this lock, `create_binding` could read `role_id`
/// as still present, then have this DELETE cascade the row (and every
/// `role_binding` FK-ing to it) out from under it before its own `INSERT
/// INTO role_binding` ran -- surfacing as a raw sqlx foreign-key-violation
/// error instead of the typed `UnknownRole` a caller expects.
///
/// `check` (A9 fix round 3, TOCTOU fix): runs INSIDE this same locked
/// transaction, against the permissions loaded UNDER the lock -- not a
/// caller-side load taken beforehand. A caller (the coordinator's
/// `delete_role_route`) previously read the role via `get_role` (no lock)
/// to check dominance, then called this function separately; a concurrent
/// `put_role` widening the same role's permissions (e.g. adding the
/// literal `(admin, admin:*)` grant) could commit in the gap between that
/// read and this function's own lock acquisition, so the delete would
/// remove a role the actor never actually dominated. Passing the check as
/// a closure run after this function has ALREADY taken the `role:<name>`
/// lock and loaded the CURRENT permissions closes that gap: any concurrent
/// `put_role` must have committed and released the lock (or not yet
/// started) before this function's lock acquisition can even proceed, so
/// `check` always sees the latest committed permission set, never a stale
/// one. This crate stays independent of `kubeclaw_policy` -- `check` is
/// generic, not typed to `PermissionSet`/`dominates`, so the coordinator
/// supplies its own policy-aware closure (Task 13's `delete_role_route`)
/// while a caller with no dominance notion (this crate's own tests) can
/// just pass `|_| Ok(())`. Returns `Ok(false)` (not calling `check` at
/// all) when the role does not exist -- nothing to check permissions
/// against, matching every other `delete_*`'s missing-row semantics in
/// this crate. Running `check` before the `DELETE` below is fail-fast and
/// cheaper (an actor who fails it never pays for a delete that would just
/// be undone), but that ordering is NOT the safety mechanism: SAFETY comes
/// from `tx` never being committed on `Err` (see the inline comment above
/// `check(&permissions)?` below).
pub async fn delete_role<F>(pool: &PgPool, name: &str, check: F) -> anyhow::Result<bool>
where
    F: FnOnce(&[Permission]) -> anyhow::Result<()>,
{
    delete_role_as(pool, name, check, None).await
}

/// `delete_role` that, when `actor` is `Some`, writes the detail audit row (`role:<name>`, the deleted permission set) in the same
/// transaction (docs/reviews/2026-12-06-rbac-review-triage.md F3).
pub async fn delete_role_as<F>(
    pool: &PgPool,
    name: &str,
    check: F,
    actor: Option<uuid::Uuid>,
) -> anyhow::Result<bool>
where
    F: FnOnce(&[Permission]) -> anyhow::Result<()>,
{
    if is_bind_or_delete_protected_role_name(name) {
        return Err(ProtectedRole(name.to_string()).into());
    }

    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("role:{name}"))
        .execute(&mut *tx)
        .await?;

    let role_id: Option<uuid::Uuid> = sqlx::query_scalar("SELECT id FROM role WHERE name = $1")
        .bind(name)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(role_id) = role_id else {
        return Ok(false);
    };

    let permissions: Vec<Permission> = sqlx::query_as::<_, (String, String)>(
        "SELECT verb, resource FROM role_permission WHERE role_id = $1 ORDER BY verb, resource",
    )
    .bind(role_id)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .map(|(verb, resource)| Permission { verb, resource })
    .collect();

    // Ordered before the DELETE below for fail-fast/cheaper reasons only
    // (see this function's own doc comment) -- SAFETY rests on `tx` never
    // being committed: `?` returns early on `Err`, `tx` is dropped without
    // a `commit()`, and sqlx rolls it back, undoing any write already
    // issued on it.
    check(&permissions)?;

    let in_use: Vec<String> =
        sqlx::query_scalar("SELECT id FROM channel_instance WHERE ceiling_role = $1 ORDER BY id")
            .bind(name)
            .fetch_all(&mut *tx)
            .await?;
    if !in_use.is_empty() {
        return Err(RoleInUse {
            role: name.to_string(),
            instances: in_use,
        }
        .into());
    }

    let res = sqlx::query("DELETE FROM role WHERE id = $1")
        .bind(role_id)
        .execute(&mut *tx)
        .await?;
    if let Some(actor) = actor {
        let reason = format!("role delete; permissions={}", permission_list(&permissions));
        crate::audit::insert_admin_detail(&mut *tx, actor, &format!("role:{name}"), &reason).await?;
    }

    tx.commit().await?;
    Ok(res.rows_affected() == 1)
}

// ---------- bindings (Task 10, A7/A12/A13/A14) ----------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    pub role: String,
    pub subject_kind: String,
    pub subject_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateBindingOutcome {
    Created,
    AlreadyExists,
}

#[derive(Debug)]
pub struct UnknownRole(pub String);
impl std::fmt::Display for UnknownRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unknown role: {}", self.0)
    }
}
impl std::error::Error for UnknownRole {}

#[derive(Debug)]
pub struct UnknownSubject(pub String);
impl std::fmt::Display for UnknownSubject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unknown subject: {}", self.0)
    }
}
impl std::error::Error for UnknownSubject {}

#[derive(Debug)]
pub struct InvalidSubjectKind(pub String);
impl std::fmt::Display for InvalidSubjectKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:?} is not a valid subject_kind (must be user, group or channel_instance)",
            self.0
        )
    }
}
impl std::error::Error for InvalidSubjectKind {}

/// A13: binding any role to the built-in `anonymous` principal is refused.
#[derive(Debug)]
pub struct AnonymousBindingRefused;
impl std::fmt::Display for AnonymousBindingRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "binding a role to the anonymous principal is refused")
    }
}
impl std::error::Error for AnonymousBindingRefused {}

/// A12: binding a role whose permission set contains the literal
/// `(admin, admin:*)` grant to `subject_kind='group'` is refused -- OIDC
/// group sync changes membership outside admin control, so a group-bound
/// superuser role would make the IdP's group list equivalent to root. This
/// error is also returned by `put_role` (controller ruling, Task 10) when a
/// PUT would add the same grant to a role that already has a group binding
/// -- the same forbidden state, reached from the other direction.
#[derive(Debug)]
pub struct GroupSuperuserRefused;
impl std::fmt::Display for GroupSuperuserRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "binding a superuser-equivalent role to a group is refused"
        )
    }
}
impl std::error::Error for GroupSuperuserRefused {}

/// A14: deleting a binding that would leave role `admin` with zero DIRECT
/// `subject_kind='user'` bindings is refused. Group bindings never count
/// (membership changes outside admin control).
#[derive(Debug)]
pub struct AdminLockout;
impl std::fmt::Display for AdminLockout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "refusing to delete the last direct user binding to role 'admin'"
        )
    }
}
impl std::error::Error for AdminLockout {}

/// Creates a `role_binding` (A7). `subject` is a username (`user`), a
/// group name (`group` -- upserted, so binding an IdP group that has not
/// logged in yet still works), or a channel-instance id (`channel_instance`
/// -- used directly, it is already the table's own TEXT primary key).
///
/// Locked on `role:<role_name>` -- the SAME advisory lock key `put_role`
/// takes (controller ruling, Task 10), not a narrower per-triple key. This
/// is deliberate: `put_role`'s new group-superuser check (A12, the other
/// direction) and this function's own group-superuser check both read and
/// reason about the same two facts -- this role's permission set, and
/// whether it has a group binding -- and only serialising both functions
/// on the same lock makes the two checks race-free against each other, not
/// just internally consistent. A per-triple lock would still stop two
/// identical concurrent binds from double-inserting, but would let a
/// concurrent `put_role` slip the SUPERUSER grant onto this role between
/// this function's own check and its `INSERT`.
///
/// This function performs NO escalation/dominance check itself in the sense
/// of computing the ACTOR's grants (A9) -- that is the caller's job (Task
/// 14's admin route), using `kubeclaw_policy::dominates`/`first_uncovered`,
/// since this crate cannot depend on `kubeclaw_policy` (circular). What it
/// DOES do is run the caller-supplied `check` closure (A9 fix round 3's
/// TOCTOU pattern, the same one `delete_role` established): `check` runs
/// INSIDE this transaction, against the role's CURRENT permissions as
/// loaded AFTER the `role:<role_name>` lock above has been acquired -- not
/// against a `get_role` read the caller took beforehand. A caller-side read
/// would be a TOCTOU: a concurrent `put_role` widening this same role could
/// commit in the gap between that read and this function's own lock
/// acquisition, letting a binding through for a role the actor never
/// actually dominated. `check` is generic, not typed to
/// `PermissionSet`/`dominates`, so the coordinator supplies its own
/// policy-aware closure while this crate's own tests can just pass `|_|
/// Ok(())`. It ALSO performs the two checks that are pure SQL over this
/// crate's own tables: A12 (group + superuser role) and A13 (anonymous).
///
/// Refuses (`ProtectedRole`, A6) binding a `schedule-invoke-*` role, but
/// NOT `admin` (fix round 1) -- A6 only refuses `admin` for `PUT`/`DELETE`
/// of the role itself, never for binding a user to it. `admin` must stay
/// bindable on the user side or A14's lockout model is a one-way ratchet:
/// an operator could delete down to the last direct admin user but could
/// never top the role back up with a second or replacement one. `admin`
/// bound to a GROUP is still refused, via the A12 superuser-role check
/// below (the `admin` role holds `admin:*` by construction), so the
/// group-facing half of A12 is unaffected by this carve-out. Mirrors
/// `delete_binding`'s identical `role_name != "admin"` exception below.
pub async fn create_binding<F>(
    pool: &PgPool,
    role_name: &str,
    subject_kind: &str,
    subject: &str,
    check: F,
) -> anyhow::Result<CreateBindingOutcome>
where
    F: FnOnce(&[Permission]) -> anyhow::Result<()>,
{
    create_binding_as(pool, role_name, subject_kind, subject, check, None).await
}

/// `create_binding` that, when `actor` is `Some`, writes the detail audit row (`binding:<role>/<kind>/<subject>`) in the same transaction
/// (docs/reviews/2026-12-06-rbac-review-triage.md F3).
pub async fn create_binding_as<F>(
    pool: &PgPool,
    role_name: &str,
    subject_kind: &str,
    subject: &str,
    check: F,
    actor: Option<uuid::Uuid>,
) -> anyhow::Result<CreateBindingOutcome>
where
    F: FnOnce(&[Permission]) -> anyhow::Result<()>,
{
    if !matches!(subject_kind, "user" | "group" | "channel_instance") {
        return Err(InvalidSubjectKind(subject_kind.to_string()).into());
    }
    if is_bind_or_delete_protected_role_name(role_name) && role_name != "admin" {
        return Err(ProtectedRole(role_name.to_string()).into());
    }

    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("role:{role_name}"))
        .execute(&mut *tx)
        .await?;

    let role_id: Option<uuid::Uuid> = sqlx::query_scalar("SELECT id FROM role WHERE name = $1")
        .bind(role_name)
        .fetch_optional(&mut *tx)
        .await?;
    let role_id = role_id.ok_or_else(|| UnknownRole(role_name.to_string()))?;

    // TOCTOU-safe dominance check (see this function's own doc comment):
    // loaded under the `role:<role_name>` lock just acquired. Running it
    // before the writes below is fail-fast and cheaper (an actor who fails
    // `check` never pays for the writes it would otherwise trigger) -- it
    // is NOT what makes this safe. SAFETY comes from `tx` never being
    // committed: `check(&permissions)?`'s `?` returns early on `Err`, `tx`
    // is dropped without a `commit()`, and sqlx rolls it back, undoing any
    // write already issued on it. The same would hold if a write were
    // (accidentally or deliberately) ordered before this check.
    let permissions: Vec<Permission> = sqlx::query_as::<_, (String, String)>(
        "SELECT verb, resource FROM role_permission WHERE role_id = $1 ORDER BY verb, resource",
    )
    .bind(role_id)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .map(|(verb, resource)| Permission { verb, resource })
    .collect();
    check(&permissions)?;

    let subject_id: String = match subject_kind {
        "user" => {
            let user_id: Option<uuid::Uuid> =
                sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = $1"#)
                    .bind(subject)
                    .fetch_optional(&mut *tx)
                    .await?;
            let user_id = user_id.ok_or_else(|| UnknownSubject(subject.to_string()))?;
            // A13, checked by the RESOLVED principal id against
            // `crate::ANONYMOUS_PRINCIPAL`, not by comparing `subject` to
            // the literal string `"anonymous"` -- the anonymous principal's
            // username is incidental (migration `0010_anonymous_principal
            // .sql`), its fixed id is the load-bearing identity, matching
            // `set_password`'s existing `AnonymousPrincipalProtected` guard
            // above.
            if user_id == crate::ANONYMOUS_PRINCIPAL {
                return Err(AnonymousBindingRefused.into());
            }
            user_id.to_string()
        }
        "channel_instance" => {
            let exists: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM channel_instance WHERE id = $1)")
                    .bind(subject)
                    .fetch_one(&mut *tx)
                    .await?;
            if !exists {
                return Err(UnknownSubject(subject.to_string()).into());
            }
            subject.to_string()
        }
        "group" => {
            let group_id: uuid::Uuid = sqlx::query_scalar(
                r#"INSERT INTO "group" (name) VALUES ($1)
                   ON CONFLICT (name) DO UPDATE SET name = EXCLUDED.name
                   RETURNING id"#,
            )
            .bind(subject)
            .fetch_one(&mut *tx)
            .await?;
            group_id.to_string()
        }
        _ => unreachable!("validated above"),
    };

    if subject_kind == "group" {
        let is_superuser_role: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM role_permission WHERE role_id = $1 AND verb = 'admin' AND resource = 'admin:*')",
        )
        .bind(role_id)
        .fetch_one(&mut *tx)
        .await?;
        if is_superuser_role {
            return Err(GroupSuperuserRefused.into());
        }
    }

    let already: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM role_binding WHERE role_id = $1 AND subject_kind = $2 AND subject_id = $3)",
    )
    .bind(role_id)
    .bind(subject_kind)
    .bind(&subject_id)
    .fetch_one(&mut *tx)
    .await?;
    if already {
        return Ok(CreateBindingOutcome::AlreadyExists);
    }

    sqlx::query("INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, $2, $3)")
        .bind(role_id)
        .bind(subject_kind)
        .bind(&subject_id)
        .execute(&mut *tx)
        .await?;
    if let Some(actor) = actor {
        let resource = format!("binding:{role_name}/{subject_kind}/{subject}");
        let reason = format!("binding create; permissions={}", permission_list(&permissions));
        crate::audit::insert_admin_detail(&mut *tx, actor, &resource, &reason).await?;
    }

    tx.commit().await?;
    Ok(CreateBindingOutcome::Created)
}

/// Deletes a `role_binding` (A7). Returns `false` (not an error) for a
/// role, subject, or triple that doesn't exist -- idempotent, matching
/// every other `delete_*` in this crate. Refuses (`AdminLockout`, A14)
/// deleting the LAST direct `subject_kind='user'` binding to role `admin`
/// -- checked and refused before the delete runs, inside the same
/// transaction. Also refuses (`ProtectedRole`, A6) unbinding a
/// `schedule-invoke-*` role, the same protected-name check
/// `put_role`/`delete_role` already apply to PUT/DELETE.
///
/// `check` (controller ruling, Task 14): deleting a binding is escalation-
/// guarded exactly like creating one -- the actor must dominate the role's
/// permission set, which is what makes "only a superuser can unbind
/// `admin`" fall out of the SAME check (role `admin`'s own permission set
/// literally IS the `SUPERUSER` grant, so only an actor who also holds it
/// can dominate it). Runs INSIDE this transaction against the permissions
/// loaded AFTER the lock below, TOCTOU-safe the same way
/// `delete_role`/`create_binding` are: a caller-side `get_role` read taken
/// beforehand could be stale by the time this function's own lock
/// acquisition completes.
///
/// Lock order: a SINGLE advisory lock, `role:<role_name>`, taken
/// unconditionally before any row lookup. This is deliberately not "two
/// locks in a fixed order" -- there is only ever one lock to take. When
/// `role_name == "admin"`, `role:<role_name>` IS the literal `role:admin`
/// key the lockout guard below depends on (same string), so the one
/// acquisition above already covers both the dominance check's TOCTOU
/// safety and the lockout guard's atomicity (two concurrent deletes of the
/// last two direct admin bindings still serialise on it exactly as before:
/// whichever acquires it first sees the other's row still present,
/// computes `remaining_after == 1`, and proceeds; the second then sees
/// `remaining_after == 0` and is refused). For any other role name, the
/// lockout guard never runs at all, so no second lock is ever needed.
pub async fn delete_binding<F>(
    pool: &PgPool,
    role_name: &str,
    subject_kind: &str,
    subject: &str,
    check: F,
) -> anyhow::Result<bool>
where
    F: FnOnce(&[Permission]) -> anyhow::Result<()>,
{
    delete_binding_as(pool, role_name, subject_kind, subject, check, None).await
}

/// `delete_binding` that, when `actor` is `Some`, writes the detail audit row (`binding:<role>/<kind>/<subject>`) in the same transaction
/// (docs/reviews/2026-12-06-rbac-review-triage.md F3).
pub async fn delete_binding_as<F>(
    pool: &PgPool,
    role_name: &str,
    subject_kind: &str,
    subject: &str,
    check: F,
    actor: Option<uuid::Uuid>,
) -> anyhow::Result<bool>
where
    F: FnOnce(&[Permission]) -> anyhow::Result<()>,
{
    if !matches!(subject_kind, "user" | "group" | "channel_instance") {
        return Err(InvalidSubjectKind(subject_kind.to_string()).into());
    }
    if is_bind_or_delete_protected_role_name(role_name) && role_name != "admin" {
        // `admin` itself is handled by the lockout guard below, not this
        // blanket refusal -- an admin binding DOES need to be deletable
        // (that is the whole point of A14's guard existing), just not down
        // to zero direct user bindings. Only `schedule-invoke-*` names are
        // refused outright here.
        return Err(ProtectedRole(role_name.to_string()).into());
    }

    let mut tx = pool.begin().await?;

    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("role:{role_name}"))
        .execute(&mut *tx)
        .await?;

    let role_id: Option<uuid::Uuid> = sqlx::query_scalar("SELECT id FROM role WHERE name = $1")
        .bind(role_name)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(role_id) = role_id else {
        return Ok(false);
    };

    // TOCTOU-safe dominance check, loaded under the lock just acquired --
    // see this function's own doc comment. Running it before the
    // existence/lockout checks and the write below is fail-fast and
    // cheaper (nothing else here runs for an actor who fails `check`), but
    // that ordering is NOT the safety mechanism. SAFETY comes from `tx`
    // never being committed: `check(&permissions)?`'s `?` returns early on
    // `Err`, `tx` is dropped without a `commit()`, and sqlx rolls it back,
    // undoing any write already issued on it.
    let permissions: Vec<Permission> = sqlx::query_as::<_, (String, String)>(
        "SELECT verb, resource FROM role_permission WHERE role_id = $1 ORDER BY verb, resource",
    )
    .bind(role_id)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .map(|(verb, resource)| Permission { verb, resource })
    .collect();
    check(&permissions)?;

    let subject_id: Option<String> = match subject_kind {
        "user" => {
            sqlx::query_scalar::<_, uuid::Uuid>(r#"SELECT id FROM "user" WHERE username = $1"#)
                .bind(subject)
                .fetch_optional(&mut *tx)
                .await?
                .map(|u| u.to_string())
        }
        "group" => sqlx::query_scalar::<_, uuid::Uuid>(r#"SELECT id FROM "group" WHERE name = $1"#)
            .bind(subject)
            .fetch_optional(&mut *tx)
            .await?
            .map(|g| g.to_string()),
        "channel_instance" => Some(subject.to_string()),
        _ => None,
    };
    let Some(subject_id) = subject_id else {
        return Ok(false);
    };

    let existing: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM role_binding WHERE role_id = $1 AND subject_kind = $2 AND subject_id = $3)",
    )
    .bind(role_id)
    .bind(subject_kind)
    .bind(&subject_id)
    .fetch_one(&mut *tx)
    .await?;
    if !existing {
        return Ok(false);
    }

    if role_name == "admin" && subject_kind == "user" {
        let remaining_after: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM role_binding \
             WHERE role_id = $1 AND subject_kind = 'user' AND subject_id != $2",
        )
        .bind(role_id)
        .bind(&subject_id)
        .fetch_one(&mut *tx)
        .await?;
        if remaining_after == 0 {
            return Err(AdminLockout.into());
        }
    }

    sqlx::query(
        "DELETE FROM role_binding WHERE role_id = $1 AND subject_kind = $2 AND subject_id = $3",
    )
    .bind(role_id)
    .bind(subject_kind)
    .bind(&subject_id)
    .execute(&mut *tx)
    .await?;
    if let Some(actor) = actor {
        let resource = format!("binding:{role_name}/{subject_kind}/{subject}");
        let reason = format!("binding delete; permissions={}", permission_list(&permissions));
        crate::audit::insert_admin_detail(&mut *tx, actor, &resource, &reason).await?;
    }

    tx.commit().await?;
    Ok(true)
}

/// Whether any role is bound to the channel instance (`subject_kind='channel_instance'`). With none, the instance's
/// ceiling is empty and its users get no tools; the admin PUT surfaces that as a warning.
pub async fn channel_instance_has_binding(
    pool: &PgPool,
    instance_id: &str,
) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM role_binding WHERE subject_kind = 'channel_instance' AND subject_id = $1)",
    )
    .bind(instance_id)
    .fetch_one(pool)
    .await?)
}

/// A7: "LIST filters by role or subject" -- either filter may be omitted
/// (`None` matches everything for that column). `subject_id` is the
/// RESOLVED id `role_binding.subject_id` actually stores, not the raw
/// name a caller passed to `create_binding`/`delete_binding`: a user or
/// group subject's UUID in its text (`Display`) form, or a
/// `channel_instance`'s own TEXT primary key used directly. Filtering by
/// this parameter therefore takes that resolved id (e.g. the string form
/// of a `"user"` row's UUID), never a username or a group name.
pub async fn list_bindings(
    pool: &PgPool,
    role: Option<&str>,
    subject_id: Option<&str>,
) -> anyhow::Result<Vec<Binding>> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT r.name, rb.subject_kind, rb.subject_id \
         FROM role_binding rb JOIN role r ON r.id = rb.role_id \
         WHERE ($1::text IS NULL OR r.name = $1) AND ($2::text IS NULL OR rb.subject_id = $2) \
         ORDER BY r.name, rb.subject_kind, rb.subject_id",
    )
    .bind(role)
    .bind(subject_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(role, subject_kind, subject_id)| Binding {
            role,
            subject_kind,
            subject_id,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attested_ceiling_is_bind_and_delete_protected_but_not_put_protected() {
        assert!(is_bind_or_delete_protected_role_name("attested-ceiling"));
        assert!(
            is_bind_or_delete_protected_role_name("unverified-ceiling"),
            "the sibling stays protected (positive control)"
        );
        assert!(
            !is_protected_role_name("attested-ceiling"),
            "an operator must still be able to PUT it to widen it"
        );
        assert!(
            !is_bind_or_delete_protected_role_name("attested-ceilings"),
            "exact match only"
        );
    }
    use argon2::password_hash::PasswordHash;
    use argon2::PasswordVerifier;

    #[test]
    fn llm_resource_strings_are_valid_only_with_a_name() {
        assert!(valid_resource_string("llm:messages"));
        assert!(valid_resource_string("llm:*"));
        assert!(
            !valid_resource_string("llm"),
            "a bare `llm` (the decision log's spelling) is not a valid grant"
        );
    }

    #[test]
    fn valid_username_accepts_lowercase_alnum_dash_dot_underscore_and_rejects_everything_else() {
        assert!(valid_username("alice"));
        assert!(valid_username("alice_2"));
        assert!(valid_username("alice-2"));
        assert!(valid_username("a.b"));
        assert!(valid_username("e2e-local-admin"));
        assert!(!valid_username(""));
        assert!(!valid_username("Alice"));
        assert!(!valid_username("alice bob"));
        assert!(!valid_username("alice:bob"));
        assert!(!valid_username("alice/bob"));
    }

    /// gate-4 regression (registry_authz_dod / unverified_ceiling): a
    /// coordinator built-in's resource string (`tool:kubeclaw/read_message`,
    /// `tool:kubeclaw/schedule_turn`) must round-trip through `put_role`'s
    /// validator, since a widen-the-ceiling PUT reads back a role already
    /// holding it. Genuinely malformed strings (uppercase, a second colon,
    /// no colon at all) must still be rejected -- the fix widens the NAME
    /// charset, not the grammar.
    #[test]
    fn valid_resource_string_accepts_secret_user_and_secret_wildcard() {
        assert!(valid_resource_string("secret:user"));
        assert!(valid_resource_string("secret:*"));
        assert!(!valid_resource_string("secret:"));
        assert!(!valid_resource_string("*"));
    }

    #[test]
    fn valid_resource_string_accepts_slash_namespaced_builtin_tool_names_and_rejects_malformed_ones(
    ) {
        assert!(valid_resource_string("tool:kubeclaw/read_message"));
        assert!(valid_resource_string("tool:kubeclaw/schedule_turn"));
        assert!(valid_resource_string("channel:slack-prod"));
        assert!(valid_resource_string("tool:*"));
        assert!(!valid_resource_string("tool:KUBECLAW/read_message"));
        assert!(!valid_resource_string("tool:a:b"));
        assert!(!valid_resource_string("no-colon-here"));
        assert!(!valid_resource_string("tool:"));
        // `/` is only a single namespace separator, not a general path
        // character -- these shapes stay rejected even though bare `/` is
        // now allowed.
        assert!(!valid_resource_string("tool:/leading"));
        assert!(!valid_resource_string("tool:trailing/"));
        assert!(!valid_resource_string("tool:a//b"));
        // Quality-review follow-up: `*` combined with `/` is rejected too.
        // `name == "*"` is checked by EXACT equality before falling through
        // to `safe_name_charset`, and `safe_name_charset` itself rejects
        // `*` as a character -- so a wildcard can never be partial or
        // prefixed, only the whole name.
        assert!(!valid_resource_string("tool:kubeclaw/*"));
        assert!(!valid_resource_string("tool:*/x"));
    }

    #[test]
    fn hash_password_rejects_passwords_under_twelve_characters() {
        assert!(hash_password("short").is_err());
    }

    #[test]
    fn hash_password_accepts_a_twelve_character_password() {
        assert!(hash_password("twelve chars").is_ok());
    }

    /// (m: `len()` instead of `chars().count()`) A four-byte emoji is one
    /// character but four UTF-8 bytes -- `len()` would count 11 of them as
    /// 44 "characters" and wrongly accept a string far short of 12 real
    /// characters. Positive control: the same 12 emoji are accepted.
    #[test]
    fn hash_password_counts_multi_byte_characters_not_bytes() {
        let eleven = "\u{1F600}".repeat(11); // 11 chars, 44 bytes
        assert!(
            hash_password(&eleven).is_err(),
            "11 multi-byte characters must still be rejected as under 12 characters"
        );
        let twelve = "\u{1F600}".repeat(12); // 12 chars, 48 bytes
        assert!(
            hash_password(&twelve).is_ok(),
            "12 multi-byte characters must be accepted"
        );
    }

    /// (m1) The stored value must be an argon2 hash that verifies the
    /// original password, not the plaintext password itself -- storing the
    /// password unhashed would make this assert on `hash == password` pass
    /// were `hash_password` ever changed to just `Ok(password.to_string())`.
    #[test]
    fn hash_password_output_is_not_the_plaintext_and_verifies_with_argon2() {
        let password = "correct-horse-battery";
        let hash = hash_password(password).unwrap();
        assert_ne!(
            hash, password,
            "the stored hash must not be the plaintext password"
        );
        let parsed = PasswordHash::new(&hash).expect("a real argon2 hash string");
        assert!(Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok());
    }

    /// (S3-T4) `set_user_status`'s two outcomes are distinct values, not
    /// interchangeable -- the admin route logs which one happened
    /// (`outcome_str`), and a caller that ever collapsed them (e.g. via a
    /// `derive(PartialEq)` bug) would render every disable as "changed"
    /// even a no-op idempotent call.
    #[test]
    fn set_user_status_outcome_changed_and_unchanged_are_distinct() {
        assert_ne!(
            SetUserStatusOutcome::Changed,
            SetUserStatusOutcome::Unchanged
        );
        assert_ne!(SetUserStatusOutcome::Erased, SetUserStatusOutcome::Changed);
        assert_ne!(
            SetUserStatusOutcome::Erased,
            SetUserStatusOutcome::Unchanged
        );
    }

    /// (S3-T4) `LastActiveAdminLockout`'s message names what it refuses --
    /// the admin route surfaces this `Display` text verbatim in the 409
    /// body, so an operator reading it must be told WHY, not just that
    /// something was refused.
    #[test]
    fn last_active_admin_lockout_message_names_the_reason() {
        let msg = LastActiveAdminLockout.to_string();
        assert!(msg.contains("last active"), "{msg}");
        assert!(msg.contains("admin:*"), "{msg}");
    }
}
