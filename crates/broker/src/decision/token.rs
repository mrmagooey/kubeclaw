//! Capability-token verification as a decision: the one implementation `proxy::verify_capability_token` also wraps.

use axum::http::{HeaderMap, StatusCode};
use kubeclaw_proto::TOKEN_HEADER;

use super::Deny;
use crate::egress_report::{Actor, Reason};
use crate::token::{Claims, KeyRing};

/// A refused token: the refusal and the identity to audit it with. `actor` is `Some` only for "verified but does not
/// name this entry's credential".
#[derive(Debug)]
pub(crate) struct TokenDeny {
    pub deny: Deny,
    pub actor: Option<Actor>,
}

/// Reads `TOKEN_HEADER`, verifies it with `keyring.verify` (a capability token, never a tunnel token) and confirms
/// the claims name `entry_id`. Same statuses, bodies, log lines and metrics as the handlers always had.
pub(crate) fn verify_capability(
    headers: &HeaderMap,
    keyring: &KeyRing,
    entry_id: &str,
) -> Result<Claims, Box<TokenDeny>> {
    let Some(token) = headers.get(TOKEN_HEADER).and_then(|v| v.to_str().ok()) else {
        return Err(Box::new(TokenDeny {
            deny: Deny::text(
                StatusCode::UNAUTHORIZED,
                "missing capability token",
                Reason::NoCredential,
            ),
            actor: None,
        }));
    };
    let claims = match keyring.verify(token) {
        Ok(c) => c,
        Err(e) => {
            crate::metrics::token_rejected(&e);
            return Err(Box::new(TokenDeny {
                deny: Deny::opaque(
                    StatusCode::UNAUTHORIZED,
                    format!("token verification failed: {e}"),
                    "invalid token",
                    Reason::InvalidToken,
                ),
                actor: None,
            }));
        }
    };
    // Fail closed: a valid token must also name this catalog entry's credential id.
    if !claims.creds.iter().any(|c| c == entry_id) {
        crate::metrics::token_rejected_with("not_authorized");
        return Err(Box::new(TokenDeny {
            deny: Deny::opaque(
                StatusCode::FORBIDDEN,
                format!(
                    "token for workload '{}' does not authorize credential '{}'",
                    claims.workload, entry_id
                ),
                "credential not authorized",
                Reason::NotAdmitted,
            ),
            actor: Some(Actor::of(&claims)),
        }));
    }
    Ok(claims)
}
