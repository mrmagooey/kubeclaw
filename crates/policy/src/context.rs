//! One decision's inputs, loaded once, and THE decision over them.
//!
//! `SqlPolicyEngine::decide` (the single decision `authorize` audits and a dry run reports) is "load a [`DecisionContext`], then
//! [`DecisionContext::evaluate`]". A listing that asks the same principal and channel about many resources loads the context once
//! (`PolicyEngine::decision_context`) and evaluates each candidate in memory with this very code: matching, ceiling intersection, the
//! trust cap and the schedule self-resource exemption cannot differ between a single decision and a batch.

use crate::engine::{CeilingEvaluation, Decision, Evaluation, Outcome};
use crate::sql::{cap_denial, has_exact_grant, is_schedule_self_resource, ChannelTrust};
use crate::{PermissionSet, Verb};

/// A channel's ceiling as `authorize` uses it.
pub(crate) struct ResolvedCeiling {
    /// Every permission of a role bound to the instance.
    pub raw: PermissionSet,
    /// `raw`, narrowed by the trust cap when one applies.
    pub capped: PermissionSet,
    /// The trust level and the cap role, when the cap applies.
    pub cap: Option<(ChannelTrust, String)>,
}

/// A channel's ceiling inputs: the raw ceiling and, for a channel whose trust is not verified, the cap role with its permissions.
pub(crate) struct CeilingParts {
    pub raw: PermissionSet,
    pub cap: Option<(ChannelTrust, String, PermissionSet)>,
}

impl CeilingParts {
    /// The ceiling as `authorize` composes it. `exempt_for` is the request the schedule self-check exemption is judged against (`None`
    /// for a report that decides no request: nothing is exempt). The exemption applies ONLY when the raw channel ceiling holds an EXACT
    /// (non-wildcard) grant for THIS precise `schedule:<uuid>` (see `is_schedule_self_resource`), never merely because the REQUESTED
    /// resource looks like one.
    pub fn resolve(&self, exempt_for: Option<(Verb, &str)>) -> ResolvedCeiling {
        let exempt = exempt_for.is_some_and(|(verb, resource)| {
            is_schedule_self_resource(resource) && has_exact_grant(&self.raw, verb, resource)
        });
        match &self.cap {
            Some((trust, role, restricted)) if !exempt => ResolvedCeiling {
                raw: self.raw.clone(),
                capped: PermissionSet::effective(&self.raw, Some(restricted)),
                cap: Some((*trust, role.clone())),
            },
            _ => ResolvedCeiling {
                capped: self.raw.clone(),
                raw: self.raw.clone(),
                cap: None,
            },
        }
    }
}

/// What deciding any number of requests of one principal on one channel needs.
pub struct DecisionContext {
    principal_active: bool,
    user_grants: PermissionSet,
    /// `None` when the requests name no channel.
    channel: Option<CeilingParts>,
}

impl DecisionContext {
    pub(crate) fn new(user_grants: PermissionSet, channel: Option<CeilingParts>) -> Self {
        Self {
            principal_active: true,
            user_grants,
            channel,
        }
    }

    /// A disabled, erased or unknown principal: every request is `UserInactive`.
    pub(crate) fn inactive() -> Self {
        Self {
            principal_active: false,
            user_grants: PermissionSet(Vec::new()),
            channel: None,
        }
    }

    /// The decision for `verb` on `resource`, with its reason: exactly what `authorize` answers (and audits) for a request of the
    /// principal and channel this context was loaded for.
    pub fn evaluate(&self, verb: Verb, resource: &str) -> Evaluation {
        if !self.principal_active {
            return Evaluation {
                decision: Decision::Deny {
                    reason: "principal is disabled or does not exist".to_string(),
                },
                outcome: Outcome::UserInactive,
                principal_active: false,
                matched: None,
                ceiling: None,
            };
        }
        let user_grants = &self.user_grants;
        let resolved = self
            .channel
            .as_ref()
            .map(|c| c.resolve(Some((verb, resource))));
        let effective = PermissionSet::effective(user_grants, resolved.as_ref().map(|r| &r.capped));
        let user_match = user_grants.matching(verb, resource).cloned();
        let (decision, outcome) = if effective.allows(verb, resource) {
            (Decision::Allow, Outcome::Allowed)
        } else if user_match.is_none() {
            (
                Decision::Deny {
                    reason: format!("principal has no grant for {verb:?} on {resource}"),
                },
                Outcome::NoGrant,
            )
        } else {
            // U6: distinguish "the channel's OWN ceiling never granted this" from "the channel's ceiling granted it, but the unverified-
            // channel cap removed it": recompute the decision WITHOUT the cap, against the pre-cap ceiling.
            let cap_removed = resolved.as_ref().and_then(|r| {
                let (trust, role) = r.cap.as_ref()?;
                PermissionSet::effective(user_grants, Some(&r.raw))
                    .allows(verb, resource)
                    .then(|| cap_denial(*trust, role, verb, resource))
            });
            match cap_removed {
                Some(reason) => (Decision::Deny { reason }, Outcome::CapDenied),
                None => (
                    Decision::Deny {
                        reason: format!("channel ceiling does not permit {verb:?} on {resource}"),
                    },
                    Outcome::CeilingDenied,
                ),
            }
        };
        Evaluation {
            decision,
            outcome,
            principal_active: true,
            matched: user_match,
            ceiling: resolved.map(|r| CeilingEvaluation {
                allowed: PermissionSet::effective(user_grants, Some(&r.capped))
                    .allows(verb, resource),
                cap_role: r.cap.map(|(_, role)| role),
            }),
        }
    }
}
