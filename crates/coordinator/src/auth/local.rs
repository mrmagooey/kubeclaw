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
    /// A local-only authenticator can never verify an OIDC credential.
    fn supports_oidc(&self) -> bool {
        false
    }

    async fn authenticate(&self, creds: &Credentials) -> anyhow::Result<Principal> {
        let Credentials::Local { username, password } = creds else {
            // Not this task's job -- Task 3's OIDC authenticator handles
            // `Credentials::Oidc`. No password/token material to leak here.
            anyhow::bail!("local authenticator does not accept this credential type");
        };

        let row: Option<(uuid::Uuid, Option<String>, String, String)> =
            kubeclaw_store::rbac::user_login_row_by_username(&self.pool, username).await?;

        // An unknown user -- or one with no password set -- still pays the
        // full argon2 verification, against a fixed dummy hash. See
        // `dummy_hash` above for why this apparently pointless work is the
        // entire point: skipping it turns response time into a username
        // oracle. `user_id` stays `None` so the result cannot be a match no
        // matter what the comparison below returns.
        // A password over the cap is simply a failed login (nothing stored can match it), but the verification still runs, against the
        // dummy hash and on the capped prefix, so timing stays uniform and the input cost is bounded.
        let too_long = password.len() > kubeclaw_store::rbac::MAX_PASSWORD_BYTES;
        let attempt = &password.as_bytes()[..password.len().min(kubeclaw_store::rbac::MAX_PASSWORD_BYTES)];
        let (user_id, hash, status) = match row {
            // A service principal never password-logs-in, even if a hash were
            // somehow planted: it takes the dummy-hash path like "no password".
            Some((id, Some(hash), status, kind))
                if kind == "human" && !too_long =>
            {
                (Some(id), hash, status)
            }
            _ => (None, dummy_hash().to_string(), String::new()),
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
                    .verify_password(attempt, &parsed)
                    .is_ok()
            })
            .unwrap_or(false);

        match (user_id, matched) {
            (Some(id), true) if status == "active" => {
                Ok(Principal::User(kubeclaw_store::PrincipalId(id)))
            }
            // S3-T4: a correct password for a DISABLED account is still
            // refused, with the exact same generic message every other
            // failure on this path returns below -- a disabled account
            // must be indistinguishable from a wrong password on the wire.
            // The real reason is worth a log line (Debug-escaped: `username`
            // has no charset restriction once an OIDC-provisioned account
            // exists, see `identity::resolve_or_provision_oidc`'s own doc
            // comment) for an operator debugging "why can't X log in".
            (Some(_), true) => {
                tracing::info!(username = ?username, "local login refused: account is disabled");
                anyhow::bail!("authentication failed")
            }
            // One generic message for "no such user" and "wrong password"
            // alike (spec's second security property): the text must never
            // contain the username, the password, or the word "user", or
            // it becomes a distinguishing signal by itself.
            _ => anyhow::bail!("authentication failed"),
        }
    }
}
