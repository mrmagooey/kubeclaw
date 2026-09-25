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

/// Shared password validation + Argon2id hashing (A17: "password hashing
/// moves to a shared store function used by both seed and the API").
/// `Argon2::default()` is the same RFC 9106 low-memory recommended params
/// `seed_admin` always used -- unchanged, just relocated so both the
/// bootstrap admin and every locally-created user hash the identical way.
pub fn hash_password(password: &str) -> anyhow::Result<String> {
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
pub struct InvalidUserInput(pub String);

impl std::fmt::Display for InvalidUserInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for InvalidUserInput {}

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
    if !valid_username(username) {
        return Err(InvalidUserInput(format!(
            "{username:?} is not a valid username (must be non-empty, lowercase alphanumeric, '_', '-', or '.' only)"
        ))
        .into());
    }
    let password_hash = match password {
        Some(p) => Some(hash_password(p).map_err(|e| InvalidUserInput(e.to_string()))?),
        None => None,
    };

    let inserted: Option<uuid::Uuid> = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status, password_hash) VALUES ($1, 'active', $2)
           ON CONFLICT (username) DO NOTHING
           RETURNING id"#,
    )
    .bind(username)
    .bind(&password_hash)
    .fetch_optional(pool)
    .await?;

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
    let hash = hash_password(password).map_err(|e| InvalidUserInput(e.to_string()))?;

    let existing: Option<uuid::Uuid> =
        sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = $1"#)
            .bind(username)
            .fetch_optional(pool)
            .await?;
    let Some(id) = existing else {
        return Ok(false);
    };
    if id == crate::ANONYMOUS_PRINCIPAL {
        return Err(AnonymousPrincipalProtected.into());
    }

    let res = sqlx::query(r#"UPDATE "user" SET password_hash = $2 WHERE id = $1"#)
        .bind(id)
        .bind(&hash)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() == 1)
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
pub fn is_protected_role_name(name: &str) -> bool {
    name == "admin" || name.starts_with("schedule-invoke-")
}

fn safe_charset(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// `"kind:name"` or `"kind:*"`, both halves in the safe charset (A5) --
/// closes the "free text, no CHECK" gap `role_permission.resource` has had
/// since 0002_rbac.sql. The wildcard name `"*"` is the one exception to
/// `safe_charset` on the name half.
pub fn valid_resource_string(resource: &str) -> bool {
    match resource.split_once(':') {
        Some((kind, name)) => safe_charset(kind) && (name == "*" || safe_charset(name)),
        None => false,
    }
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

    let role_id: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO role (name) VALUES ($1) \
         ON CONFLICT (name) DO UPDATE SET name = EXCLUDED.name RETURNING id",
    )
    .bind(name)
    .fetch_one(&mut *tx)
    .await?;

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
pub async fn delete_role(pool: &PgPool, name: &str) -> anyhow::Result<bool> {
    if is_protected_role_name(name) {
        return Err(ProtectedRole(name.to_string()).into());
    }
    let res = sqlx::query("DELETE FROM role WHERE name = $1")
        .bind(name)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() == 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use argon2::password_hash::PasswordHash;
    use argon2::PasswordVerifier;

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
}
