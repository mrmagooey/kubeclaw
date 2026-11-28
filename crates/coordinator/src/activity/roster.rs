//! Conversation roster reports (docs/specs/2026-11-27-v2-activity.md section 10, errata E12-E15): an `adapter_attested`
//! adapter on a `group_policy: members` instance tells the coordinator who is in a group conversation. Every other
//! report is ignored and counted; a report never creates a conversation.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use kubeclaw_proto::channel::ConversationRoster;
use kubeclaw_store::roster::RosterReplace;
use kubeclaw_store::{GroupPolicy, PrincipalId, Verification};
use sqlx::PgPool;
use uuid::Uuid;

use super::access::MemberSource;
use super::ActivityHub;
use crate::channel::valid_native;

/// The most identities one report may carry.
pub const MAX_IDENTITIES: usize = 1024;

/// The roster-backed `MemberSource`: the conversations a principal is in the fresh roster of (reported within `max_age`, on an
/// `adapter_attested` instance whose `group_policy` is `members`). A database error propagates; the caller fails closed.
pub struct RosterMembers {
    pool: PgPool,
    max_age: Duration,
}

impl RosterMembers {
    pub fn new(pool: PgPool, max_age: Duration) -> Self {
        Self { pool, max_age }
    }
}

#[async_trait]
impl MemberSource for RosterMembers {
    async fn members_of(&self, principal: PrincipalId) -> anyhow::Result<HashSet<Uuid>> {
        kubeclaw_store::roster::member_conversations(&self.pool, principal.0, self.max_age.as_secs() as i64).await
    }
}

/// What became of one report: exactly the spec's seven outcomes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RosterOutcome {
    Ok,
    NotDeclared,
    NotAttested,
    NotGroup,
    NoConversation,
    TooLarge,
    Invalid,
}

impl RosterOutcome {
    const ALL: [RosterOutcome; 7] = [
        RosterOutcome::Ok,
        RosterOutcome::NotDeclared,
        RosterOutcome::NotAttested,
        RosterOutcome::NotGroup,
        RosterOutcome::NoConversation,
        RosterOutcome::TooLarge,
        RosterOutcome::Invalid,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            RosterOutcome::Ok => "ok",
            RosterOutcome::NotDeclared => "not_declared",
            RosterOutcome::NotAttested => "not_attested",
            RosterOutcome::NotGroup => "not_group",
            RosterOutcome::NoConversation => "no_conversation",
            RosterOutcome::TooLarge => "too_large",
            RosterOutcome::Invalid => "invalid",
        }
    }
}

static COUNTERS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

fn count(outcome: RosterOutcome) -> RosterOutcome {
    COUNTERS[outcome as usize].fetch_add(1, Ordering::Relaxed);
    outcome
}

/// `kubeclaw_roster_reports_total{outcome}` for all seven outcomes (zeros included), process-wide.
pub fn render() -> String {
    let mut out = String::from(
        "# HELP kubeclaw_roster_reports_total Conversation roster reports by outcome.\n\
         # TYPE kubeclaw_roster_reports_total counter\n",
    );
    for o in RosterOutcome::ALL {
        out.push_str(&format!(
            "kubeclaw_roster_reports_total{{outcome=\"{}\"}} {}\n",
            o.as_str(),
            COUNTERS[o as usize].load(Ordering::Relaxed)
        ));
    }
    out
}

/// Pure: the deduplicated identity list, or why the frame is refused. The count is checked first, then each identity
/// (`valid_native`: characters, not bytes).
pub fn validate(identities: &[String]) -> Result<Vec<&str>, RosterOutcome> {
    if identities.len() > MAX_IDENTITIES {
        return Err(RosterOutcome::TooLarge);
    }
    if !identities.iter().all(|i| valid_native(i)) {
        return Err(RosterOutcome::Invalid);
    }
    let mut seen = std::collections::HashSet::new();
    Ok(identities
        .iter()
        .map(String::as_str)
        .filter(|i| seen.insert(*i))
        .collect())
}

/// Applies one report. Every outcome except `Ok` changes nothing. Counts the outcome; on `Ok` broadcasts `roster_changed`
/// after the commit. A database error is logged at warn and returned as `Err` (not counted: the seven outcomes are the
/// spec's); the session continues.
pub async fn handle_report(
    pool: &PgPool,
    hub: &ActivityHub,
    instance: &str,
    declared: bool,
    report: ConversationRoster,
) -> anyhow::Result<RosterOutcome> {
    if !declared {
        return Ok(count(RosterOutcome::NotDeclared));
    }
    let ids = match validate(&report.native_identities) {
        Ok(ids) => ids,
        Err(o) => return Ok(count(o)),
    };
    let attested = match tokio::try_join!(
        kubeclaw_store::channel_verification(pool, instance),
        kubeclaw_store::channel_group_policy(pool, instance),
    ) {
        Ok((v, p)) => v == Verification::AdapterAttested && p == GroupPolicy::Members,
        Err(e) => {
            tracing::warn!(error = %e, instance, "roster report: reading verification or group policy failed; refusing");
            false
        }
    };
    if !attested {
        return Ok(count(RosterOutcome::NotAttested));
    }
    let ids: Vec<String> = ids.into_iter().map(str::to_owned).collect();
    let principals = match kubeclaw_store::resolve_principals(
        pool,
        &format!("channel:{instance}"),
        &ids,
    )
    .await
    {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(error = %e, instance, "roster report: resolving identities failed");
            return Err(e);
        }
    };
    let principals: Vec<uuid::Uuid> = principals
        .into_iter()
        .map(|p| p.0)
        .filter(|p| *p != kubeclaw_store::ANONYMOUS_PRINCIPAL)
        .collect();
    match kubeclaw_store::roster::replace_roster(
        pool,
        instance,
        &report.conversation_ref,
        &principals,
    )
    .await
    {
        Ok(RosterReplace::Replaced {
            conversation_id, ..
        }) => {
            hub.notify_roster_changed(conversation_id);
            Ok(count(RosterOutcome::Ok))
        }
        Ok(RosterReplace::NoConversation) => Ok(count(RosterOutcome::NoConversation)),
        Ok(RosterReplace::NotGroup) => Ok(count(RosterOutcome::NotGroup)),
        Err(e) => {
            tracing::warn!(error = %e, instance, "roster report: storing the roster failed");
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn validate_accepts_1024_and_rejects_1025() {
        let ok: Vec<String> = (0..1024).map(|i| format!("id{i}")).collect();
        assert_eq!(validate(&ok).unwrap().len(), 1024);
        let mut big: Vec<String> = (0..1025).map(|i| format!("id{i}")).collect();
        assert_eq!(validate(&big), Err(RosterOutcome::TooLarge));
        big[0] = String::new();
        assert_eq!(
            validate(&big),
            Err(RosterOutcome::TooLarge),
            "the count is checked before the identities"
        );
    }

    #[test]
    fn validate_counts_chars_not_bytes() {
        assert!(validate(&["é".repeat(256)]).is_ok());
        assert_eq!(validate(&["a".repeat(257)]), Err(RosterOutcome::Invalid));
    }

    #[test]
    fn validate_rejects_empty_and_control_characters() {
        for bad in ["", "a\0b", "a\nb", "\u{7f}"] {
            assert_eq!(validate(&s(&[bad])), Err(RosterOutcome::Invalid), "{bad:?}");
        }
    }

    #[test]
    fn validate_dedupes() {
        assert_eq!(validate(&s(&["a", "a", "b"])).unwrap(), vec!["a", "b"]);
    }

    #[test]
    fn validate_empty_list_is_ok() {
        assert_eq!(validate(&[]), Ok(vec![]));
    }

    #[test]
    fn outcome_labels_are_the_seven_spec_names() {
        let got: Vec<&str> = RosterOutcome::ALL.iter().map(|o| o.as_str()).collect();
        assert_eq!(
            got,
            [
                "ok",
                "not_declared",
                "not_attested",
                "not_group",
                "no_conversation",
                "too_large",
                "invalid"
            ]
        );
    }

    #[test]
    fn render_lists_every_outcome_even_at_zero() {
        let r = render();
        assert_eq!(r.matches("# HELP kubeclaw_roster_reports_total").count(), 1);
        assert_eq!(r.matches("# TYPE kubeclaw_roster_reports_total").count(), 1);
        for o in RosterOutcome::ALL {
            assert!(
                r.contains(&format!(
                    "kubeclaw_roster_reports_total{{outcome=\"{}\"}} ",
                    o.as_str()
                )),
                "{o:?}"
            );
        }
    }
}
