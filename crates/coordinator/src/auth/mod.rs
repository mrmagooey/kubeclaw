//! Authentication seam for the coordinator's admin surface (architecture
//! §8): a local account (argon2 password) and OIDC (Task 3) both resolve to
//! the same `Principal`, so `admin/mod.rs`'s REST handlers never need to
//! know which credential type produced the caller they're authorizing.

pub mod local;
pub mod matrix;
pub mod oidc;
pub mod signed_webhook;

pub use local::LocalAuthenticator;
pub use matrix::{MatrixVerifier, MatrixVerifyError};
pub use oidc::{set_clock_skew_leeway, shared_verifier, OidcClaims, OidcVerifier, OidcVerifyError};
pub use signed_webhook::SignedWebhookVerifier;

use kubeclaw_store::PrincipalId;
use serde::Deserialize;

/// A resolved caller. Only `User` exists today -- there is no service-
/// account or machine-principal concept in this milestone -- but this stays
/// an enum (not a bare `PrincipalId`) so a future variant doesn't change
/// every `Authenticator` call site's return type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Principal {
    User(PrincipalId),
}

/// The credential a caller presents to `POST /authenticate`. Doubles as the
/// wire type (deserialized straight from the request body) and the
/// in-process argument to `Authenticator::authenticate` -- one type, not a
/// DTO plus a domain type that could drift apart.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Credentials {
    Local { username: String, password: String },
    Oidc { id_token: String },
}

/// (fu-8, review follow-up; fu-e2 fix -- BLOCKING) A derived `Debug` would
/// print `password`/`id_token` in plaintext -- any `{:?}`-formatted
/// `Credentials` (a log line, a panic message, a debug assertion) would
/// then leak it. This manual impl redacts both and leaves everything else
/// as a derive would have printed it. `id_token` is bearer-equivalent --
/// anyone holding it can authenticate as the token's subject exactly like
/// anyone holding `password` can -- so the original fu-8 fix only closing
/// the `password` half left an equally sensitive credential going out in
/// clear text.
impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Credentials::Local { username, .. } => f
                .debug_struct("Local")
                .field("username", username)
                .field("password", &"<redacted>")
                .finish(),
            Credentials::Oidc { .. } => f
                .debug_struct("Oidc")
                .field("id_token", &"<redacted>")
                .finish(),
        }
    }
}

/// The pluggable seam between "a credential arrived" and "here is a
/// principal" -- `LocalAuthenticator` (this task) and an OIDC verifier
/// (Task 3) both implement this, so `admin/mod.rs` authenticates against a
/// `dyn Authenticator` and never branches on credential type itself.
#[async_trait::async_trait]
pub trait Authenticator: Send + Sync {
    async fn authenticate(&self, creds: &Credentials) -> anyhow::Result<Principal>;

    /// Whether this authenticator can verify an `Oidc` credential at all. `false` only when the
    /// install has no admin OIDC verifier, which `POST /authenticate` answers with a distinct
    /// `admin_oidc_disabled` (#89) instead of the bare 401. Defaults to `true` so a fake keeps its behaviour.
    fn supports_oidc(&self) -> bool {
        true
    }
}

/// The OIDC half of the seam this module's doc comment describes.
///
/// `OidcVerifier` (auth/oidc.rs) only *verifies* a token; turning verified
/// claims into a principal is `kubeclaw_store::identity`'s job, and doing
/// both is what an `Authenticator` is. Keeping them separate means the
/// inbound channel path can verify without provisioning if it ever needs
/// to, and this wrapper is the one place that composes the two.
///
/// Without this impl the admin surface authenticates local accounts only,
/// which is precisely what the M2c whole-branch review found: the trait was
/// built for two implementations, the verifier was built to be the second,
/// and nothing ever wrote the line joining them.
pub struct OidcAuthenticator {
    verifier: std::sync::Arc<OidcVerifier>,
    pool: sqlx::PgPool,
}

impl OidcAuthenticator {
    pub fn new(verifier: std::sync::Arc<OidcVerifier>, pool: sqlx::PgPool) -> Self {
        Self { verifier, pool }
    }
}

#[async_trait::async_trait]
impl Authenticator for OidcAuthenticator {
    async fn authenticate(&self, creds: &Credentials) -> anyhow::Result<Principal> {
        let Credentials::Oidc { id_token } = creds else {
            anyhow::bail!("oidc authenticator does not accept this credential type");
        };

        let claims = self.verifier.verify(id_token).await?;

        let outcome = kubeclaw_store::identity::resolve_or_provision_oidc(
            &self.pool,
            &kubeclaw_store::identity::VerifiedOidcIdentity {
                issuer: claims.issuer.clone(),
                subject: claims.subject.clone(),
                email: claims.email.clone(),
                groups: claims.groups.clone(),
                email_verified: false, // Task 3 passes the token's real value
            },
        )
        .await?;
        // Interim (Task 3 replaces): a policy refusal is the same generic failure as a disabled account.
        let principal = match outcome {
            kubeclaw_store::identity::ProvisionOutcome::Resolved(p, _) => p,
            kubeclaw_store::identity::ProvisionOutcome::Refused(_) => {
                anyhow::bail!("authentication failed")
            }
        };

        // S3-T4: refuse a disabled account, same generic failure as an
        // unresolved credential (`CompositeAuthenticator`'s "no OIDC
        // configured" case below) -- an OIDC ID token already proves the
        // caller's identity cryptographically, so there is no password-style
        // enumeration oracle to protect against here, just the same
        // fail-closed rule every other authentication path enforces.
        let active: Option<bool> =
            sqlx::query_scalar(r#"SELECT status = 'active' FROM "user" WHERE id = $1"#)
                .bind(principal.0)
                .fetch_optional(&self.pool)
                .await?;
        if active != Some(true) {
            anyhow::bail!("authentication failed");
        }

        // Group membership is reconciled on every login, scoped to the
        // verified issuer, exactly as the inbound channel path does it --
        // an admin authenticating by OIDC must not end up with staler
        // groups than the same person arriving through a channel.
        kubeclaw_store::identity::reconcile_groups(
            &self.pool,
            principal,
            &claims.issuer,
            &claims.groups,
        )
        .await?;

        Ok(Principal::User(principal))
    }
}

/// Routes a credential to whichever authenticator handles its type.
///
/// `admin/mod.rs` holds one `dyn Authenticator` and never branches on
/// credential type itself -- that branching lives here, once.
pub struct CompositeAuthenticator {
    local: std::sync::Arc<dyn Authenticator>,
    /// `None` when the install has no OIDC configured. An `Oidc` credential
    /// then fails closed rather than silently falling back to some other
    /// path.
    oidc: Option<std::sync::Arc<dyn Authenticator>>,
}

impl CompositeAuthenticator {
    pub fn new(
        local: std::sync::Arc<dyn Authenticator>,
        oidc: Option<std::sync::Arc<dyn Authenticator>>,
    ) -> Self {
        Self { local, oidc }
    }
}

#[async_trait::async_trait]
impl Authenticator for CompositeAuthenticator {
    async fn authenticate(&self, creds: &Credentials) -> anyhow::Result<Principal> {
        match creds {
            Credentials::Local { .. } => self.local.authenticate(creds).await,
            Credentials::Oidc { .. } => match &self.oidc {
                Some(oidc) => oidc.authenticate(creds).await,
                // The admin surface answers a disabled OIDC login itself (`supports_oidc`, #89) before it gets
                // here; this stays generic for any other caller.
                None => anyhow::bail!("authentication failed"),
            },
        }
    }

    fn supports_oidc(&self) -> bool {
        self.oidc.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::Credentials;

    struct Stub;
    #[async_trait::async_trait]
    impl super::Authenticator for Stub {
        async fn authenticate(&self, _: &Credentials) -> anyhow::Result<super::Principal> {
            anyhow::bail!("stub")
        }
    }

    #[test]
    fn supports_oidc_is_false_only_for_a_composite_with_no_oidc_half() {
        use super::{Authenticator, CompositeAuthenticator};
        use std::sync::Arc;
        assert!(Stub.supports_oidc(), "the trait default is true");
        let without = CompositeAuthenticator::new(Arc::new(Stub), None);
        assert!(!without.supports_oidc());
        let with = CompositeAuthenticator::new(Arc::new(Stub), Some(Arc::new(Stub)));
        assert!(with.supports_oidc());
    }

    /// (fu-8) `format!("{:?}", creds)` must never contain the plaintext
    /// password -- a derived `Debug` would print it verbatim. Positive
    /// control: the username (not sensitive) still appears, so the
    /// assertion below is about the password specifically, not about
    /// `Debug` printing nothing at all.
    #[test]
    fn debug_format_of_local_credentials_never_contains_the_password() {
        let creds = Credentials::Local {
            username: "alice".to_string(),
            password: "correct-horse-battery-staple".to_string(),
        };
        let debug = format!("{creds:?}");
        assert!(
            debug.contains("alice"),
            "control: the username must still be visible: {debug}"
        );
        assert!(
            !debug.contains("correct-horse-battery-staple"),
            "the password must never appear in Debug output: {debug}"
        );
    }

    /// (fu-e2, review follow-up) `format!("{:?}", creds)` must never
    /// contain an OIDC id token -- it is bearer-equivalent, exactly like a
    /// password. Positive control: the variant name (not sensitive) still
    /// appears, so the assertion below is about the token specifically.
    #[test]
    fn debug_format_of_oidc_credentials_never_contains_the_id_token() {
        let creds = Credentials::Oidc {
            id_token: "eyJ-a-very-real-looking-jwt-payload-secret".to_string(),
        };
        let debug = format!("{creds:?}");
        assert!(
            debug.contains("Oidc"),
            "control: the variant name must still be visible: {debug}"
        );
        assert!(
            !debug.contains("eyJ-a-very-real-looking-jwt-payload-secret"),
            "the id token must never appear in Debug output: {debug}"
        );
    }
}
