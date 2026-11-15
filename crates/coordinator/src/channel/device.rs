//! G7 key-change handling for weak-scheme (none, adapter_attested) channels: fingerprint comparison, `IdentityEvent`, the dequeue
//! re-check and the per-instance event limiter. Adapter-asserted inputs throughout: nothing here is cryptographic.
use kubeclaw_proto::channel::{IdentityEvent, IdentityEventKind};
use kubeclaw_store::audit::insert_identity_audit;
use kubeclaw_store::identity::{apply_fingerprint, mark_needs_relink, FpOutcome, Marked};
use kubeclaw_store::PrincipalId;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub(super) const EVENT_RATE_PER_MINUTE: u32 = 30;
const WINDOW: Duration = Duration::from_secs(60);
pub(super) const MAX_NATIVE_IDENTITY_CHARS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Admit {
    Yes,
    DeniedFirst,
    Denied,
}

struct Window {
    start: Instant,
    count: u32,
    reported: bool,
}

/// Per-instance fixed-window limiter (default 30 per minute). The same budget bounds `IdentityEvent`s and fingerprint-mismatch flags,
/// so a compromised adapter cannot mass-flag identities (risk 245). Clock injected for tests.
pub(super) struct EventLimiter {
    per_minute: u32,
    state: Mutex<HashMap<String, Window>>,
}

impl EventLimiter {
    pub(super) fn new(per_minute: u32) -> Self {
        EventLimiter {
            per_minute,
            state: Mutex::new(HashMap::new()),
        }
    }
    pub(super) fn check(&self, instance: &str, now: Instant) -> Admit {
        let mut m = self.state.lock().unwrap();
        let w = m.entry(instance.to_string()).or_insert(Window {
            start: now,
            count: 0,
            reported: false,
        });
        if now.duration_since(w.start) >= WINDOW {
            *w = Window {
                start: now,
                count: 0,
                reported: false,
            };
        }
        if w.count < self.per_minute {
            w.count += 1;
            Admit::Yes
        } else if !w.reported {
            w.reported = true;
            Admit::DeniedFirst
        } else {
            Admit::Denied
        }
    }
}

/// ponytail: process-global, keyed by instance id (Ruling 3): the coordinator is a single replica, and adding a `TurnDeps` field would
/// touch ~40 struct literals. The ceiling: a second replica would double the budget.
pub(super) fn limiter() -> &'static EventLimiter {
    static L: OnceLock<EventLimiter> = OnceLock::new();
    L.get_or_init(|| EventLimiter::new(EVENT_RATE_PER_MINUTE))
}

fn via(instance_id: &str) -> String {
    format!("channel:{instance_id}")
}

/// Compares the Inbound's fingerprint with the pinned one (one row-locked transaction) and audits what happened. `true` = proceed
/// as the linked principal; `false` = the identity is (or just became) `needs_relink`: this message is anonymous.
pub(super) async fn check_fingerprint(
    pool: &PgPool,
    instance_id: &str,
    provider: &str,
    native: &str,
    presented: &str,
    user: PrincipalId,
) -> anyhow::Result<bool> {
    let mut declined: Option<Admit> = None;
    let outcome = apply_fingerprint(pool, provider, native, presented, || {
        let a = limiter().check(instance_id, Instant::now());
        if a != Admit::Yes {
            declined = Some(a);
        }
        a == Admit::Yes
    })
    .await?;
    let v = via(instance_id);
    match outcome {
        FpOutcome::Unprotected => {
            if presented.is_empty() {
                tracing::debug!(instance_id = %instance_id, "weak sender asserted no fingerprint: processed unprotected");
            }
            Ok(true)
        }
        FpOutcome::Same => Ok(true),
        FpOutcome::Pinned => {
            insert_identity_audit(
                pool,
                Some(user.0),
                "identity:key",
                "allow",
                &format!("tofu_pinned;instance={instance_id}"),
                Some(&v),
            )
            .await?;
            Ok(true)
        }
        FpOutcome::Flagged { persisted } => {
            if persisted {
                insert_identity_audit(
                    pool,
                    Some(user.0),
                    "identity:key",
                    "allow",
                    "needs_relink_set;via=fingerprint",
                    Some(&v),
                )
                .await?;
            } else if declined == Some(Admit::DeniedFirst) {
                insert_identity_audit(
                    pool,
                    None,
                    "identity:key",
                    "deny",
                    "event_rate_limited",
                    Some(&v),
                )
                .await?;
            }
            Ok(false)
        }
    }
}

/// Dequeue re-check (spec section 9): `true` = END this queued message. Only a flagged row (or a failed lookup: fail closed) ends it; a
/// missing row proceeds (ownership is fixed at acceptance and is never re-decided here).
pub(super) async fn owner_needs_relink(
    pool: &PgPool,
    instance_id: &str,
    weak_sender: Option<&str>,
) -> bool {
    let Some(native) = weak_sender else {
        return false;
    };
    let r: Result<Option<bool>, _> = sqlx::query_scalar(
        "SELECT needs_relink FROM identity WHERE provider = $1 AND subject = $2",
    )
    .bind(format!("channel:{instance_id}"))
    .bind(native)
    .fetch_optional(pool)
    .await;
    match r {
        Ok(row) => row == Some(true),
        Err(e) => {
            tracing::error!(error = %e, instance_id = %instance_id, "dequeue identity re-check failed; ending the message (fail closed)");
            true
        }
    }
}

/// Only an adapter that explicitly says `Direct` is in a DM; `Unspecified`, `Group` and unknown values are not (fail closed).
pub(crate) fn conversation_is_direct(raw: i32) -> bool {
    raw == kubeclaw_proto::channel::ConversationKind::Direct as i32
}

/// Only an adapter that explicitly says `Group` is in a group conversation; every other number is not.
pub(crate) fn conversation_is_group(raw: i32) -> bool {
    raw == kubeclaw_proto::channel::ConversationKind::Group as i32
}

/// ONE rule for a native identity string (non-empty, <= 256 chars, no control character); `identity_link::declared_identity_ok` adds only the
/// `channel:` prefix refusal on top of it.
pub(crate) fn valid_native(s: &str) -> bool {
    !s.is_empty()
        && s.chars().count() <= MAX_NATIVE_IDENTITY_CHARS
        && !s.chars().any(char::is_control)
}

/// Applies one `IdentityEvent`. The instance is the SESSION's instance, never a payload field. Every outcome is audited; nothing is
/// ever reported back to the adapter (the stream carries only turn messages).
pub(super) async fn handle_identity_event(pool: &PgPool, instance_id: &str, ev: IdentityEvent) {
    let v = via(instance_id);
    let audit = |principal: Option<uuid::Uuid>, verdict: &'static str, reason: String| {
        let (pool, v) = (pool.clone(), v.clone());
        async move {
            if let Err(e) =
                insert_identity_audit(&pool, principal, "identity:key", verdict, &reason, Some(&v))
                    .await
            {
                tracing::error!(error = %e, "writing an identity audit row failed");
            }
        }
    };
    match limiter().check(instance_id, Instant::now()) {
        Admit::Yes => {}
        Admit::DeniedFirst => {
            audit(None, "deny", "event_rate_limited".into()).await;
            return;
        }
        Admit::Denied => return,
    }
    let verification = match kubeclaw_store::channel_verification(pool, instance_id).await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(error = %e, instance_id = %instance_id, "identity event: scheme lookup failed; ignoring");
            return;
        }
    };
    if !matches!(
        verification,
        kubeclaw_store::Verification::None | kubeclaw_store::Verification::AdapterAttested
    ) {
        audit(None, "deny", "scheme_not_supported".into()).await;
        return;
    }
    let kind = match IdentityEventKind::try_from(ev.kind) {
        Ok(IdentityEventKind::Unspecified) | Err(_) => {
            // debug, not warn: any adapter can send arbitrary values, so this must not be a log-flooding lever.
            tracing::debug!(instance_id = %instance_id, kind = ev.kind, "refusing an identity event of unknown kind");
            audit(None, "deny", format!("unknown_kind;instance={instance_id}")).await;
            return;
        }
        Ok(k) => k,
    };
    if !valid_native(&ev.native_identity) {
        tracing::debug!(instance_id = %instance_id, "dropping an identity event with a malformed native_identity");
        return;
    }
    let provider = format!("channel:{instance_id}");
    match kind {
        IdentityEventKind::KeyChanged => {
            match mark_needs_relink(pool, &provider, &ev.native_identity).await {
                // ponytail: the 5 s timeout around this handler can cancel it between the two audit rows below (the flag is already
                // committed; the pair is best effort). A single multi-row insert would remove the window.
                Ok(Marked::NewlySet(u)) => {
                    audit(
                        Some(u),
                        "allow",
                        format!("key_changed;instance={instance_id};linked=1"),
                    )
                    .await;
                    audit(Some(u), "allow", "needs_relink_set;via=event".into()).await;
                }
                Ok(Marked::AlreadySet(u)) => {
                    audit(
                        Some(u),
                        "allow",
                        format!("key_changed;instance={instance_id};linked=1"),
                    )
                    .await
                }
                Ok(Marked::NoSuchRow) => {
                    audit(
                        None,
                        "allow",
                        format!("key_changed;instance={instance_id};linked=0"),
                    )
                    .await
                }
                Err(e) => {
                    tracing::error!(error = %e, instance_id = %instance_id, "identity event: marking needs_relink failed")
                }
            }
        }
        IdentityEventKind::DeviceAdded | IdentityEventKind::DeviceRemoved => {
            let name = if kind == IdentityEventKind::DeviceAdded {
                "device_added"
            } else {
                "device_removed"
            };
            match kubeclaw_store::identity::get_row(pool, &provider, &ev.native_identity).await {
                Ok(row) => {
                    audit(
                        row.as_ref().map(|r| r.user_id),
                        "allow",
                        format!(
                            "{name};instance={instance_id};linked={}",
                            u8::from(row.is_some())
                        ),
                    )
                    .await
                }
                Err(e) => {
                    tracing::error!(error = %e, instance_id = %instance_id, "identity event: lookup failed")
                }
            }
        }
        IdentityEventKind::Unspecified => unreachable!("handled above"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_limiter_admits_thirty_reports_the_first_denial_once_and_resets_after_a_minute() {
        let l = EventLimiter::new(30);
        let t0 = Instant::now();
        for i in 0..30 {
            assert_eq!(l.check("a", t0), Admit::Yes, "{i}");
        }
        assert_eq!(l.check("a", t0), Admit::DeniedFirst);
        for _ in 0..5 {
            assert_eq!(l.check("a", t0), Admit::Denied, "one report per window");
        }
        assert_eq!(
            l.check("b", t0),
            Admit::Yes,
            "instances are independent (positive control)"
        );
        assert_eq!(
            l.check("a", t0 + Duration::from_secs(61)),
            Admit::Yes,
            "a new window"
        );
    }

    #[test]
    fn a_native_identity_is_bounded_and_control_free() {
        assert!(valid_native("0b1c2d3e-0000-4000-8000-00000000000a"));
        assert!(!valid_native("") && !valid_native(&"a".repeat(257)) && !valid_native("a\nb"));
        assert!(valid_native(&"a".repeat(256)));
    }
}

#[cfg(test)]
mod direct_tests {
    use super::conversation_is_direct;

    #[test]
    fn only_the_direct_kind_is_direct() {
        assert!(conversation_is_direct(1));
        for raw in [0, 2, 3, -1, i32::MAX] {
            assert!(!conversation_is_direct(raw), "{raw}");
        }
    }
}
