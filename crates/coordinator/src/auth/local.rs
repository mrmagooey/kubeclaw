//! Local-account authentication (spec §2 "Local accounts"): argon2 over
//! `user.password_hash`, the column M1's migration created and, until this
//! module, no code ever wrote or read.

use super::{Authenticator, Credentials, Principal};
use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHash, PasswordHasher, SaltString};
use argon2::{Argon2, PasswordVerifier};
use sqlx::PgPool;
use std::sync::OnceLock;

pub struct LocalAuthenticator {
    pool: PgPool,
}

impl LocalAuthenticator {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

/// A syntactically valid argon2id hash that verifies against no real
/// account -- generated once per process (fresh salt, `Argon2::default()`,
/// the same parameters `kubeclaw_store::seed_admin` hashes a real admin
/// password with) and cached for the rest of the process's life.
///
/// `authenticate` below runs `Argon2::default().verify_password(..)`
/// against this EVERY time the presented username doesn't resolve to a
/// row with a password set, before returning the same generic failure it
/// would return for a real user's wrong password. That is apparently
/// pointless work -- the result is always "no match" -- but skipping it is
/// exactly the bug: argon2's hashing cost dominates a lookup that finds no
/// row, so a caller measuring response time (or noting that some usernames
/// return "instantly" while others take a few milliseconds) can otherwise
/// enumerate which usernames have accounts without ever guessing a
/// password. Running the same expensive call on every path, existing user
/// or not, is what makes the two indistinguishable.
fn dummy_hash() -> &'static str {
    static HASH: OnceLock<String> = OnceLock::new();
    HASH.get_or_init(|| {
        let salt = SaltString::generate(&mut OsRng);
        Argon2::default()
            .hash_password(b"no-account-uses-this-password", &salt)
            .expect("hashing a fixed dummy password never fails")
            .to_string()
    })
}

#[async_trait::async_trait]
impl Authenticator for LocalAuthenticator {
    async fn authenticate(&self, creds: &Credentials) -> anyhow::Result<Principal> {
        let Credentials::Local { username, password } = creds else {
            // Not this task's job -- Task 3's OIDC authenticator handles
            // `Credentials::Oidc`. No password/token material to leak here.
            anyhow::bail!("local authenticator does not accept this credential type");
        };

        let row: Option<(uuid::Uuid, Option<String>)> =
            sqlx::query_as(r#"SELECT id, password_hash FROM "user" WHERE username = $1"#)
                .bind(username)
                .fetch_optional(&self.pool)
                .await?;

        // An unknown user -- or one with no password set -- still pays the
        // full argon2 verification, against a fixed dummy hash. See
        // `dummy_hash` above for why this apparently pointless work is the
        // entire point: skipping it turns response time into a username
        // oracle. `user_id` stays `None` so the result cannot be a match no
        // matter what the comparison below returns.
        let (user_id, hash) = match row {
            Some((id, Some(hash))) => (Some(id), hash),
            _ => (None, dummy_hash().to_string()),
        };

        // A malformed stored hash (should never happen -- every writer is
        // `kubeclaw_store::seed_admin`, which always produces a valid one)
        // is treated as "no match" rather than propagated: it must not
        // short-circuit past the verification call above, and the caller
        // gets the same generic failure either way.
        let matched = PasswordHash::new(&hash)
            .ok()
            .map(|parsed| {
                Argon2::default()
                    .verify_password(password.as_bytes(), &parsed)
                    .is_ok()
            })
            .unwrap_or(false);

        match (user_id, matched) {
            (Some(id), true) => Ok(Principal::User(kubeclaw_store::PrincipalId(id))),
            // One generic message for "no such user" and "wrong password"
            // alike (spec's second security property): the text must never
            // contain the username, the password, or the word "user", or
            // it becomes a distinguishing signal by itself.
            _ => anyhow::bail!("authentication failed"),
        }
    }
}
