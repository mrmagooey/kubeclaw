use crate::resource::{self, ResourceRef};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Verb {
    Invoke,
    Read,
    Admin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    pub verb: Verb,
    pub resource: ResourceRef,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PermissionSet(pub Vec<Grant>);

impl PermissionSet {
    /// The ceiling rule (spec §4.2):
    ///
    /// ```text
    /// effective = grants(user) ∪ grants(groups)   ∩   ceiling(channel)
    /// ```
    ///
    /// `user` here is *already* the union of the principal's own grants and
    /// their groups' grants — that union happens in the caller (a later
    /// task), because it requires a database lookup and this function must
    /// not do I/O. This function only does the intersection half.
    ///
    /// A channel is a ceiling, never a grantor: when `ceiling` is `Some`,
    /// the result can only be as permissive as the narrower of the two
    /// inputs, resource by resource, verb by verb. It is never wider than
    /// `user` alone. When `ceiling` is `None` (no channel context — e.g. a
    /// direct admin API call) the user's grants apply unnarrowed.
    ///
    /// Do NOT rewrite this as a union, and do NOT special-case an empty
    /// ceiling to mean "no restriction" for anything other than `None`
    /// itself — an *empty* `Some(PermissionSet(vec![]))` ceiling (a channel
    /// instance with no grants bound to it at all) must ceiling everyone
    /// down to nothing. `None` and `Some(empty)` are different states on
    /// purpose: no channel context vs. a channel that grants nothing.
    ///
    /// Why intersection and not union: being present in a channel must
    /// never be able to WIDEN what a principal may do, only narrow it. If
    /// this were a union, adding the bot to a permissive channel would let
    /// any member of that channel do anything the channel's own grants
    /// allow, regardless of what they were personally granted — a
    /// privilege-escalation-by-channel-membership primitive. Intersection
    /// guarantees `effective` is always a subset of both `user` and
    /// `ceiling`; there is no deny primitive anywhere else in the system,
    /// so this is the *only* place access gets narrowed, and it must stay
    /// an intersection for that narrowing to mean anything.
    pub fn effective(user: &PermissionSet, ceiling: Option<&PermissionSet>) -> PermissionSet {
        let Some(ceiling) = ceiling else {
            return user.clone();
        };
        let mut out = Vec::new();
        for ug in &user.0 {
            for cg in &ceiling.0 {
                if ug.verb != cg.verb {
                    continue;
                }
                if let Some(r) = resource::intersect(&ug.resource.0, &cg.resource.0) {
                    out.push(Grant {
                        verb: ug.verb,
                        resource: ResourceRef(r),
                    });
                }
            }
        }
        PermissionSet(out)
    }

    /// Verbs are independent: a grant of `invoke` on a resource says
    /// nothing about `read` on that same resource. There is no verb
    /// hierarchy and no deny primitive (spec §4.2) — this is a plain
    /// existence check over the grant list.
    pub fn allows(&self, verb: Verb, resource: &str) -> bool {
        self.0
            .iter()
            .any(|g| g.verb == verb && g.resource.matches(resource))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grants(pairs: &[(Verb, &str)]) -> PermissionSet {
        PermissionSet(
            pairs
                .iter()
                .map(|(v, r)| Grant {
                    verb: *v,
                    resource: ResourceRef(r.to_string()),
                })
                .collect(),
        )
    }

    #[test]
    fn ceiling_narrows_a_broader_user_grant() {
        let user = grants(&[(Verb::Invoke, "tool:*")]);
        let ceiling = grants(&[(Verb::Invoke, "tool:web_search")]);
        let effective = PermissionSet::effective(&user, Some(&ceiling));
        assert!(effective.allows(Verb::Invoke, "tool:web_search"));
        assert!(!effective.allows(Verb::Invoke, "tool:file_write"));
    }

    #[test]
    fn ceiling_cannot_widen_a_narrower_user_grant() {
        // The user was never granted tool:file_write. A permissive channel
        // granting tool:* must not hand it to them anyway — that would be
        // the exact privilege-escalation-by-channel-membership bug §4.2
        // exists to prevent.
        let user = grants(&[(Verb::Invoke, "tool:web_search")]);
        let ceiling = grants(&[(Verb::Invoke, "tool:*")]);
        let effective = PermissionSet::effective(&user, Some(&ceiling));
        assert!(effective.allows(Verb::Invoke, "tool:web_search"));
        assert!(!effective.allows(Verb::Invoke, "tool:file_write"));
    }

    #[test]
    fn wildcard_user_grant_narrowed_to_exact_ceiling_resource() {
        let user = grants(&[(Verb::Invoke, "tool:*")]);
        let ceiling = grants(&[(Verb::Invoke, "tool:web_search")]);
        let effective = PermissionSet::effective(&user, Some(&ceiling));
        assert_eq!(effective.0.len(), 1);
        assert_eq!(effective.0[0].resource.0, "tool:web_search");
    }

    #[test]
    fn intersection_is_symmetric_over_globs() {
        // Same as above with the wildcard and the concrete grant swapped
        // between user and ceiling — the result must be identical.
        let user = grants(&[(Verb::Invoke, "tool:web_search")]);
        let ceiling = grants(&[(Verb::Invoke, "tool:*")]);
        let effective = PermissionSet::effective(&user, Some(&ceiling));
        assert_eq!(effective.0.len(), 1);
        assert_eq!(effective.0[0].resource.0, "tool:web_search");
    }

    #[test]
    fn verbs_are_independent() {
        let user = grants(&[(Verb::Invoke, "tool:web_search")]);
        assert!(user.allows(Verb::Invoke, "tool:web_search"));
        assert!(!user.allows(Verb::Read, "tool:web_search"));
        assert!(!user.allows(Verb::Admin, "tool:web_search"));
    }

    #[test]
    fn glob_does_not_cross_kind_prefix_through_the_ceiling() {
        let user = grants(&[(Verb::Invoke, "tool:*")]);
        let ceiling = grants(&[(Verb::Invoke, "capability:rag")]);
        let effective = PermissionSet::effective(&user, Some(&ceiling));
        assert!(effective.0.is_empty());
        assert!(!effective.allows(Verb::Invoke, "capability:rag"));
        assert!(!effective.allows(Verb::Invoke, "tool:web_search"));
    }

    #[test]
    fn anonymous_gets_nothing_under_any_ceiling() {
        let anonymous = PermissionSet(vec![]);
        let permissive_ceiling = grants(&[(Verb::Invoke, "tool:*"), (Verb::Admin, "admin:*")]);
        let effective = PermissionSet::effective(&anonymous, Some(&permissive_ceiling));
        assert!(effective.0.is_empty());
        assert!(!effective.allows(Verb::Invoke, "tool:web_search"));

        let effective_no_channel = PermissionSet::effective(&anonymous, None);
        assert!(effective_no_channel.0.is_empty());
    }

    #[test]
    fn no_channel_context_leaves_grants_unchanged() {
        let user = grants(&[
            (Verb::Invoke, "tool:web_search"),
            (Verb::Read, "capability:rag"),
        ]);
        let effective = PermissionSet::effective(&user, None);
        assert_eq!(effective, user);
    }

    // Guards the kind-boundary property end to end through `effective()`,
    // not just in the `resource` helpers it calls. A user holding `tool:*`
    // sitting in a channel ceilinged to `tool_admin:x` (a different kind
    // that merely shares a string prefix with `tool`) must come out with
    // nothing for that grant — if the matcher ever degraded to a
    // `starts_with`/regex-style prefix check instead of exact kind
    // equality, this is the level at which that privilege escalation would
    // actually be exploitable, so it needs its own test here, not just at
    // the `resource` module level.
    #[test]
    fn effective_does_not_cross_a_shared_string_prefix_between_kinds() {
        let user = grants(&[(Verb::Invoke, "tool:*")]);
        let ceiling = grants(&[(Verb::Invoke, "tool_admin:x")]);
        let effective = PermissionSet::effective(&user, Some(&ceiling));
        assert!(effective.0.is_empty());
        assert!(!effective.allows(Verb::Invoke, "tool_admin:x"));
    }
}
