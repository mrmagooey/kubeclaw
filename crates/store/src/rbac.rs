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
