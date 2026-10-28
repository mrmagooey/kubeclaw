//! The coordinator's single admission point for a verified OIDC identity (spec R1, R14, R15).
//! Both OIDC callers (the channel path and the admin login) go through `admit`, so neither can forget the policy,
//! the status check, or the audit row. Everything that is not "admitted" is `Admission::Refused`: one generic outcome
//! on the wire; the reason lives in `authz_audit` only.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use kubeclaw_store::audit::{insert_identity_audit, scrub_audit_text};
use kubeclaw_store::identity::{resolve_or_provision_oidc, ProvisionOutcome, ProvisionedAs, VerifiedOidcIdentity};
use kubeclaw_store::PrincipalId;
use sqlx::PgPool;
use uuid::Uuid;

use crate::auth::OidcClaims;

pub const REGISTRATION_PENDING: &str = "registration_pending";
pub const USER_PENDING: &str = "user_pending";
pub const USER_DISABLED: &str = "user_disabled";
pub const USER_STATUS_UNKNOWN: &str = "user_status_unknown";

pub const AUDIT_WINDOW: Duration = Duration::from_secs(60);
const LIMITER_CAP: usize = 10_000;
const KEY_MAX_CHARS: usize = 300;

/// At most one audit row per key per window, in memory and per process (the coordinator is single-replica); documented as approximate.
pub struct Limiter {
    window: Duration,
    cap: usize,
    seen: Mutex<HashMap<String, Instant>>,
}

impl Limiter {
    pub fn new(window: Duration, cap: usize) -> Self {
        Self { window, cap, seen: Mutex::new(HashMap::new()) }
    }

    /// `true` when a row may be written for `key` at `now`; records the attempt. At capacity, expired keys are dropped
    /// first, then the oldest key is evicted, so memory stays bounded under a flood of distinct subjects.
    pub fn allow(&self, key: &str, now: Instant) -> bool {
        let mut seen = self.seen.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(t) = seen.get(key) {
            if now.saturating_duration_since(*t) < self.window {
                return false;
            }
        }
        if seen.len() >= self.cap && !seen.contains_key(key) {
            let window = self.window;
            seen.retain(|_, t| now.saturating_duration_since(*t) < window);
            if seen.len() >= self.cap {
                if let Some(oldest) = seen.iter().min_by_key(|(_, t)| **t).map(|(k, _)| k.clone()) {
                    seen.remove(&oldest);
                }
            }
        }
        seen.insert(key.to_string(), now);
        true
    }

    /// Releases `key`'s slot (the row it reserved was never written), so the next attempt may write it.
    pub fn forget(&self, key: &str) {
        self.seen.lock().unwrap_or_else(|p| p.into_inner()).remove(key);
    }
}

fn global_limiter() -> &'static Limiter {
    static L: OnceLock<Limiter> = OnceLock::new();
    L.get_or_init(|| Limiter::new(AUDIT_WINDOW, LIMITER_CAP))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    Admitted(PrincipalId),
    Refused,
}

pub async fn admit(pool: &PgPool, claims: &OidcClaims, via: &str) -> anyhow::Result<Admission> {
    admit_with(pool, claims, via, global_limiter()).await
}

pub async fn admit_with(
    pool: &PgPool,
    claims: &OidcClaims,
    via: &str,
    limiter: &Limiter,
) -> anyhow::Result<Admission> {
    let identity = VerifiedOidcIdentity {
        issuer: claims.issuer.clone(),
        subject: claims.subject.clone(),
        email: claims.email.clone(),
        groups: claims.groups.clone(),
        email_verified: claims.email_verified,
    };
    let (principal, how) = match resolve_or_provision_oidc(pool, &identity).await? {
        ProvisionOutcome::Refused(reason) => {
            record(pool, limiter, &identity, via, None, reason.code(), false).await;
            return Ok(Admission::Refused);
        }
        ProvisionOutcome::Resolved(p, how) => (p, how),
    };
    // Exact-match on the three known values; anything else (unknown status, vanished row) is a refusal, never an admission.
    let status: Option<String> = sqlx::query_scalar(r#"SELECT status FROM "user" WHERE id = $1"#)
        .bind(principal.0)
        .fetch_optional(pool)
        .await?;
    match status.as_deref() {
        Some("active") => Ok(Admission::Admitted(principal)),
        Some("pending") => {
            if how == ProvisionedAs::NewPending {
                record(pool, limiter, &identity, via, Some(principal.0), REGISTRATION_PENDING, true).await;
            } else {
                record(pool, limiter, &identity, via, Some(principal.0), USER_PENDING, false).await;
            }
            Ok(Admission::Refused)
        }
        Some("disabled") => {
            record(pool, limiter, &identity, via, Some(principal.0), USER_DISABLED, false).await;
            Ok(Admission::Refused)
        }
        other => {
            tracing::error!(status = ?other, user = %principal.0, "resolved OIDC principal has an unusable status; refusing");
            record(pool, limiter, &identity, via, Some(principal.0), USER_STATUS_UNKNOWN, false).await;
            Ok(Admission::Refused)
        }
    }
}

/// The key includes `via` (a channel refusal must not suppress the admin_login row for the same subject within the
/// window). The unbounded username goes last so the 300-char truncation can never drop `code` or `via`.
fn limiter_key(code: &str, via: &str, username: &str) -> String {
    format!("{code}|{via}|{username}").chars().take(KEY_MAX_CHARS).collect()
}

/// Writes one rate-limited `authz_audit` row. An audit failure is logged and never changes the (already refusing) outcome.
async fn record(
    pool: &PgPool,
    limiter: &Limiter,
    id: &VerifiedOidcIdentity,
    via: &str,
    principal: Option<Uuid>,
    code: &str,
    allow: bool,
) {
    let username = format!("oidc:{}:{}", id.issuer, id.subject);
    let key = limiter_key(code, via, &username);
    if !limiter.allow(&key, Instant::now()) {
        return;
    }
    let reason = scrub_audit_text(&format!("{code};user={username}"), 512);
    let resource = scrub_audit_text(&format!("registration:oidc:{}", id.issuer), 512);
    let verdict = if allow { "allow" } else { "deny" };
    if let Err(e) = insert_identity_audit(pool, principal, &resource, verdict, &reason, Some(via)).await {
        tracing::error!(error = %e, code, "writing the registration audit row failed");
        // The slot was reserved but no row exists: release it so the next attempt can write one.
        limiter.forget(&key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_limiter_allows_one_per_key_per_window_and_a_different_key_independently() {
        let l = Limiter::new(Duration::from_secs(60), 100);
        let t0 = Instant::now();
        assert!(l.allow("a", t0));
        assert!(!l.allow("a", t0 + Duration::from_secs(59)));
        assert!(l.allow("b", t0 + Duration::from_secs(1)));
        assert!(l.allow("a", t0 + Duration::from_secs(61)), "the window elapsed");
    }

    #[test]
    fn the_limiter_stays_bounded_by_evicting_the_oldest_key() {
        let l = Limiter::new(Duration::from_secs(60), 2);
        let t0 = Instant::now();
        assert!(l.allow("a", t0));
        assert!(l.allow("b", t0 + Duration::from_secs(1)));
        assert!(l.allow("c", t0 + Duration::from_secs(2)), "a new key is admitted at capacity");
        assert_eq!(l.seen.lock().unwrap().len(), 2);
        assert!(l.allow("a", t0 + Duration::from_secs(3)), "a was the oldest and was evicted, so it may write again");
    }

    #[test]
    fn forget_releases_the_slot() {
        let l = Limiter::new(Duration::from_secs(60), 100);
        let t0 = Instant::now();
        assert!(l.allow("a", t0));
        l.forget("a");
        assert!(l.allow("a", t0 + Duration::from_secs(1)), "a forgotten key may write again inside the window");
    }

    #[test]
    fn a_long_username_never_truncates_away_code_or_via() {
        let long = "x".repeat(1000);
        let a = limiter_key("user_pending", "channel", &long);
        let b = limiter_key("user_pending", "admin_login", &long);
        assert!(a.len() <= KEY_MAX_CHARS && a.starts_with("user_pending|channel|"));
        assert_ne!(a, b, "via distinguishes keys even for an over-long subject");
    }
}
