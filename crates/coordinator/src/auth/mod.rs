//! Authentication seam for the coordinator's admin surface (architecture
//! §8): a local account (argon2 password) and OIDC (Task 3) both resolve to
//! the same `Principal`, so `admin/mod.rs`'s REST handlers never need to
//! know which credential type produced the caller they're authorizing.

pub mod local;
pub mod oidc;

pub use local::LocalAuthenticator;
pub use oidc::{OidcClaims, OidcVerifier};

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
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Credentials {
    Local { username: String, password: String },
    Oidc { id_token: String },
}

/// The pluggable seam between "a credential arrived" and "here is a
/// principal" -- `LocalAuthenticator` (this task) and an OIDC verifier
/// (Task 3) both implement this, so `admin/mod.rs` authenticates against a
/// `dyn Authenticator` and never branches on credential type itself.
#[async_trait::async_trait]
pub trait Authenticator: Send + Sync {
    async fn authenticate(&self, creds: &Credentials) -> anyhow::Result<Principal>;
}
