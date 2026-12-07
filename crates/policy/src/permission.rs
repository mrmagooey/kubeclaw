use crate::resource::{self, ResourceRef};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Verb {
    Invoke,
    Read,
    Admin,
}

impl Verb {
    /// Every verb (the unit test below ties it to an exhaustive `match`).
    pub const ALL: &'static [Verb] = &[Verb::Invoke, Verb::Read, Verb::Admin];
}

#[cfg(test)]
mod all_lists_verb {
    use super::*;

    /// Exhaustive on purpose: a new verb stops this compiling until `Verb::ALL` (and so the OpenAPI enum) is updated.
    fn index(v: Verb) -> usize {
        match v {
            Verb::Invoke => 0,
            Verb::Read => 1,
            Verb::Admin => 2,
        }
    }

    #[test]
    fn all_lists_every_verb_once_in_order() {
        let indexes: Vec<usize> = Verb::ALL.iter().map(|v| index(*v)).collect();
        assert_eq!(indexes, vec![0, 1, 2]);
    }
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
    /// nothing about `read` on that same resource. There is no deny
    /// primitive (spec §4.2) — this is a plain existence check over the
    /// grant list. The single exception (forgejo #13): `Admin` on a
    /// resource implies `Read` on the same resource (never the reverse,
    /// never `Invoke`), so a read-only operator holds `read admin:x` and an
    /// administrator needs no separate read grant.
    pub fn allows(&self, verb: Verb, resource: &str) -> bool {
        self.matching(verb, resource).is_some()
    }

    /// The first grant that makes `allows(verb, resource)` true (the rule of `allows`, which is defined by this), for a report
    /// that names the grant a decision rested on.
    pub fn matching(&self, verb: Verb, resource: &str) -> Option<&Grant> {
        self.0
            .iter()
            .find(|g| verb_covers(g.verb, verb) && g.resource.matches(resource))
    }

    /// Does any grant covering `verb` name a resource `capability:<capability>/...`? Read-only helper of the
    /// per-tool listing pre-check. A `capability:*` or `capability:<capability>` grant does NOT make this true.
    pub fn names_capability_tools(&self, verb: Verb, capability: &str) -> bool {
        let prefix = format!("capability:{capability}/");
        self.0
            .iter()
            .any(|g| verb_covers(g.verb, verb) && g.resource.0.starts_with(&prefix))
    }
}

/// True iff a grant of `held` satisfies a request for `wanted`: the same
/// verb, or `Admin` held for a `Read` request.
fn verb_covers(held: Verb, wanted: Verb) -> bool {
    held == wanted || (held == Verb::Admin && wanted == Verb::Read)
}

/// The one permission that dominates every verb and every kind (A11): the
/// bootstrap admin's own grant (`crates/store/src/seed.rs` mints exactly
/// this). Containment of this literal grant in an actor's effective set is
/// what lets a superuser mint the system's very first `invoke` grant --
/// without this carve-out, pure same-verb subsumption deadlocks the
/// bootstrap admin, which holds only `(Admin, "admin:*")`: verbs are
/// independent (see `allows`'s `g.verb == verb` check) and kinds never
/// cross (`resource::matches_pattern`), so no dominance check built only
/// on subsumption could ever let it grant an `invoke` permission to anyone,
/// including itself.
pub const SUPERUSER: (Verb, &str) = (Verb::Admin, "admin:*");

/// The first grant in `target` that `actor` does NOT cover (A9/A10/A11),
/// or `None` if `actor` covers all of `target` -- i.e. `None` iff
/// `dominates(actor, target)` would be `true`. Named so a caller (the
/// admin routes' 403 body, A9) can report WHICH permission is missing,
/// not just that one is.
///
/// Two ways `actor` can cover `target` entirely (yielding `None`):
/// 1. **Superuser carve-out (A11):** `actor` holds the literal `SUPERUSER`
///    grant `(Admin, "admin:*")`. Covers everything, including another
///    superuser's grants -- by construction: `target` holding the literal
///    `SUPERUSER` grant can only be matched by `actor` ALSO holding it
///    literally (`resource::matches_pattern("admin:*", "admin:*")`
///    requires the pattern's own name to be exactly `"*"`, which only the
///    literal grant supplies), so "a superuser target is dominated only by
///    a superuser" falls out of the general rule below with no special
///    case.
/// 2. **Same-verb, same-kind subsumption (A9/A10) otherwise:** every
///    `(verb, resource)` grant `target` holds must be covered by some
///    `actor` grant of the SAME verb whose resource pattern subsumes it,
///    via the existing `resource::matches_pattern(actor_pattern,
///    target_pattern)` -- treating `target`'s pattern as the "concrete"
///    side is exactly right: `matches_pattern` only ever compares kind
///    equality and `actor_name == "*" || actor_name == target_name`, which
///    is precisely "does `actor`'s pattern subsume `target`'s".
///
/// An empty `target` (e.g. a brand-new user, or a role with no permissions
/// yet) is trivially covered by anything -- iterating zero elements never
/// finds an uncovered one, matching A10's "user create needs no guard: a
/// new user has zero grants."
///
/// This carve-out applies ONLY here, not to `authorize()` or
/// `PermissionSet::effective`/`allows`: holding `SUPERUSER` still grants no
/// `invoke` on any tool through the ordinary turn path.
pub fn first_uncovered<'a>(actor: &PermissionSet, target: &'a PermissionSet) -> Option<&'a Grant> {
    let actor_is_superuser = actor
        .0
        .iter()
        .any(|g| g.verb == SUPERUSER.0 && g.resource.0 == SUPERUSER.1);
    if actor_is_superuser {
        return None;
    }
    target.0.iter().find(|t| {
        !actor.0.iter().any(|a| {
            verb_covers(a.verb, t.verb) && resource::matches_pattern(&a.resource.0, &t.resource.0)
        })
    })
}

/// True iff `actor`'s effective grants "dominate" `target`'s (A9/A10/A11):
/// every administration-widening action this project guards (a role's
/// permission set, a target user's grants) requires this to hold before
/// the actor may act. The single rule lives in `first_uncovered` above;
/// this is just its yes/no projection, kept so call sites that only need
/// the boolean (not which grant is missing) don't have to spell out
/// `.is_none()` themselves.
pub fn dominates(actor: &PermissionSet, target: &PermissionSet) -> bool {
    first_uncovered(actor, target).is_none()
}

#[cfg(test)]
mod dominates_tests {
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

    /// Positive control for the carve-out itself.
    #[test]
    fn superuser_dominates_an_unrelated_invoke_grant() {
        let actor = grants(&[SUPERUSER]);
        let target = grants(&[(Verb::Invoke, "tool:x")]);
        assert!(dominates(&actor, &target));
    }

    /// A11 defines the carve-out as CONTAINMENT of the literal `SUPERUSER`
    /// grant, not set equality against the actor's whole grant list --
    /// holding SUPERUSER plus other, unrelated grants must still dominate
    /// everything. Mutation that must make this fail: tighten the
    /// `actor_is_superuser` check from containment (`.any(...)`) to set
    /// equality, e.g. `actor.0.len() == 1 && actor.0[0] == Grant { verb:
    /// SUPERUSER.0, resource: ResourceRef(SUPERUSER.1.to_string()) }`.
    #[test]
    fn superuser_dominates_even_with_an_extra_unrelated_grant() {
        let actor = grants(&[SUPERUSER, (Verb::Invoke, "tool:y")]);
        let target = grants(&[(Verb::Invoke, "tool:x")]);
        assert!(dominates(&actor, &target));

        let admin_target = grants(&[(Verb::Admin, "admin:roles")]);
        assert!(dominates(&actor, &admin_target));
    }

    /// A11's own named mutation (spec §5): replace the `SUPERUSER`
    /// containment check with pure same-verb subsumption -- i.e. delete
    /// the `if actor_is_superuser { return true; }` early return and fall
    /// straight into the subsumption loop. Under that mutation, the
    /// bootstrap admin (holding ONLY `(Admin, "admin:*")`) can no longer
    /// dominate an `Invoke` target of any kind, because `Admin` and
    /// `Invoke` are different verbs and the subsumption loop requires
    /// `a.verb == t.verb` -- so this exact positive control (the bootstrap
    /// admin minting its own first `invoke` grant) is what must start
    /// failing. This test asserts the CURRENT (correct) behavior; running
    /// it against the mutated code is the verification step, not
    /// something this test file can assert on itself.
    #[test]
    fn the_bootstrap_admin_dominates_an_invoke_target_only_because_of_the_carve_out() {
        let bootstrap_admin = grants(&[SUPERUSER]); // (Admin, "admin:*") -- seed_admin's own grant.
        let first_invoke_grant = grants(&[(Verb::Invoke, "tool:dod_probe")]);
        assert!(
            dominates(&bootstrap_admin, &first_invoke_grant),
            "the bootstrap admin must be able to mint the system's first invoke grant"
        );
    }

    /// The property under test: `admin:roles` (a delegated, non-superuser
    /// admin grant) does NOT dominate a grant of a different verb/resource
    /// it doesn't itself hold. Mutation that must make this fail: widen
    /// `dominates`'s subsumption arm to ignore `verb` (match on resource
    /// pattern alone).
    #[test]
    fn a_non_superuser_admin_grant_does_not_dominate_an_unrelated_grant() {
        let actor = grants(&[(Verb::Admin, "admin:roles")]);
        let target = grants(&[(Verb::Invoke, "tool:x")]);
        assert!(!dominates(&actor, &target));
    }

    /// The property under test: a superuser TARGET can only be dominated
    /// by another superuser -- a non-superuser actor, even one holding a
    /// broad-looking `admin:*`-shaped-but-different grant, must not
    /// dominate it. Mutation that must make this fail: replace the
    /// `SUPERUSER` containment check with a broader admin-kind check (e.g.
    /// `g.verb == Verb::Admin && g.resource.0.starts_with("admin:")`).
    #[test]
    fn a_superuser_target_is_dominated_only_by_a_superuser() {
        let target = grants(&[SUPERUSER]);

        let non_superuser_admin = grants(&[(Verb::Admin, "admin:roles")]);
        assert!(!dominates(&non_superuser_admin, &target));

        let another_superuser = grants(&[SUPERUSER]);
        assert!(dominates(&another_superuser, &target));
    }

    /// Subsumption: wildcard vs. concrete, both directions.
    #[test]
    fn wildcard_subsumes_concrete_but_not_the_reverse() {
        let wildcard_actor = grants(&[(Verb::Invoke, "tool:*")]);
        let concrete_target = grants(&[(Verb::Invoke, "tool:x")]);
        assert!(dominates(&wildcard_actor, &concrete_target));

        let concrete_actor = grants(&[(Verb::Invoke, "tool:x")]);
        let wildcard_target = grants(&[(Verb::Invoke, "tool:*")]);
        assert!(
            !dominates(&concrete_actor, &wildcard_target),
            "a concrete grant must never be treated as if it covered a wildcard"
        );
    }

    /// Cross-kind never crosses, even with two wildcards.
    #[test]
    fn a_wildcard_never_crosses_kinds() {
        let actor = grants(&[(Verb::Invoke, "tool:*")]);
        let target = grants(&[(Verb::Invoke, "capability:*")]);
        assert!(!dominates(&actor, &target));
    }

    /// Same property, but with a kind that merely shares a string prefix
    /// with the actor's kind (`tool` vs. `tool_admin`) rather than a wholly
    /// disjoint one -- this is the case that would actually catch a kind
    /// comparison degraded from exact equality to `starts_with`, which
    /// `a_wildcard_never_crosses_kinds` above cannot (`"capability"` does
    /// not start with `"tool"` either way).
    #[test]
    fn a_wildcard_never_crosses_a_kind_that_merely_shares_a_string_prefix() {
        let actor = grants(&[(Verb::Invoke, "tool:*")]);
        let target = grants(&[(Verb::Invoke, "tool_admin:x")]);
        assert!(!dominates(&actor, &target));
    }

    /// An empty target (a brand-new user, or a role with no permissions
    /// yet) is dominated by anything, including an actor with no grants at
    /// all -- A10's "user create needs no guard".
    #[test]
    fn an_empty_target_is_dominated_by_anything() {
        let actor = grants(&[]);
        let target = grants(&[]);
        assert!(dominates(&actor, &target));
    }

    /// The carve-out is scoped to `dominates` only: holding `SUPERUSER`
    /// must not let `PermissionSet::allows`/`effective` (the ordinary
    /// `authorize()` path) grant an `invoke` it was never literally given.
    /// This is the A11 boundary made concrete at the `PermissionSet` level
    /// that `dominates` itself is built on top of, not a duplicate of the
    /// `sql.rs` integration test.
    #[test]
    fn superuser_grant_alone_does_not_allow_invoke_through_the_ordinary_path() {
        let superuser = grants(&[SUPERUSER]);
        assert!(!superuser.allows(Verb::Invoke, "tool:x"));
    }

    /// `first_uncovered` is `dominates`'s single implementation, exposed so
    /// a caller (the admin routes' 403 body, A9) can name which permission
    /// is missing. A superuser actor covers everything -- `None`, same as
    /// `dominates` returning `true`.
    #[test]
    fn first_uncovered_is_none_for_a_superuser_actor() {
        let actor = grants(&[SUPERUSER]);
        let target = grants(&[(Verb::Invoke, "tool:x"), (Verb::Admin, "admin:roles")]);
        assert_eq!(first_uncovered(&actor, &target), None);
    }

    /// A fully covered (non-superuser) target also yields `None`.
    #[test]
    fn first_uncovered_is_none_when_the_actor_covers_the_whole_target() {
        let actor = grants(&[(Verb::Invoke, "tool:*")]);
        let target = grants(&[(Verb::Invoke, "tool:x")]);
        assert_eq!(first_uncovered(&actor, &target), None);
    }

    /// Exactly one uncovered grant, out of a target with more than one
    /// entry: the covered one is skipped, the uncovered one is returned.
    #[test]
    fn first_uncovered_returns_the_one_grant_the_actor_does_not_cover() {
        let actor = grants(&[(Verb::Invoke, "tool:x")]);
        let target = grants(&[(Verb::Invoke, "tool:x"), (Verb::Invoke, "tool:y")]);
        let uncovered = first_uncovered(&actor, &target).expect("tool:y must be uncovered");
        assert_eq!(uncovered.verb, Verb::Invoke);
        assert_eq!(uncovered.resource.0, "tool:y");
    }

    /// On a target that is a strict superset of what the actor holds, the
    /// SPECIFIC uncovered grant is named, not just "something is missing".
    /// Mutation this guards against: `first_uncovered` returning the first
    /// element of `target` unconditionally, rather than the first one that
    /// actually fails the coverage check.
    #[test]
    fn first_uncovered_names_the_specific_grant_on_a_superset_target() {
        let actor = grants(&[(Verb::Admin, "admin:roles")]);
        let target = grants(&[
            (Verb::Admin, "admin:roles"),
            (Verb::Admin, "admin:*"), // the one actor does not hold
        ]);
        let uncovered = first_uncovered(&actor, &target).expect("admin:* must be uncovered");
        assert_eq!(uncovered.verb, Verb::Admin);
        assert_eq!(uncovered.resource.0, "admin:*");
    }

    #[test]
    fn a_tool_holder_cannot_grant_the_capability() {
        // Mutation that must make this fail: let `capability:rag/query` match `capability:rag`.
        let cap = grants(&[(Verb::Invoke, "capability:rag")]);
        let tool = grants(&[(Verb::Invoke, "capability:rag/query")]);
        let star = grants(&[(Verb::Invoke, "capability:*")]);
        assert!(
            dominates(&cap, &tool),
            "the capability holder may grant one of its tools"
        );
        assert!(
            !dominates(&tool, &cap),
            "a tool holder may not grant the capability"
        );
        assert_eq!(
            first_uncovered(&tool, &cap).unwrap().resource.0,
            "capability:rag"
        );
        assert!(dominates(&star, &tool) && dominates(&star, &cap));
        assert!(!dominates(&cap, &star) && !dominates(&tool, &star));
        let sibling = grants(&[(Verb::Invoke, "capability:rag/ingest")]);
        assert!(
            !dominates(&tool, &sibling),
            "a tool grant never covers a sibling tool"
        );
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

    /// D4 U1/U2: the cap `SqlPolicyEngine::authorize()` applies is nothing
    /// but a SECOND `PermissionSet::effective` call -- the channel's own
    /// ceiling intersected against `unverified-ceiling`'s permissions,
    /// before that result is intersected against the user's grants. This
    /// test exercises exactly that composition, at the pure level, with no
    /// database involved.
    #[test]
    fn unverified_cap_narrows_a_wide_channel_ceiling_to_the_restricted_set() {
        let user = grants(&[(Verb::Invoke, "tool:*")]);
        let channel_ceiling = grants(&[(Verb::Invoke, "tool:*")]);
        let unverified_ceiling = grants(&[(Verb::Invoke, "tool:a")]);

        let capped_ceiling = PermissionSet::effective(&channel_ceiling, Some(&unverified_ceiling));
        let effective = PermissionSet::effective(&user, Some(&capped_ceiling));

        assert!(effective.allows(Verb::Invoke, "tool:a"));
        assert!(!effective.allows(Verb::Invoke, "tool:b"));
    }

    /// U3: an empty restricted set (the migration's own seeded default)
    /// yields an empty effective set no matter how wide the channel's own
    /// ceiling is.
    #[test]
    fn an_empty_restricted_set_yields_an_empty_effective_set_even_with_a_wide_channel_ceiling() {
        let user = grants(&[(Verb::Invoke, "tool:*")]);
        let channel_ceiling = grants(&[(Verb::Invoke, "tool:*")]);
        let unverified_ceiling = PermissionSet(vec![]);

        let capped_ceiling = PermissionSet::effective(&channel_ceiling, Some(&unverified_ceiling));
        let effective = PermissionSet::effective(&user, Some(&capped_ceiling));

        assert!(effective.0.is_empty());
        assert!(!effective.allows(Verb::Invoke, "tool:a"));
    }

    /// Positive control for the two tests above: a grant present in BOTH
    /// the channel's own ceiling and the restricted set survives -- proves
    /// the cap is a real intersection, not something that always empties
    /// the result regardless of overlap.
    #[test]
    fn unverified_cap_does_not_shrink_a_grant_the_restricted_set_also_allows() {
        let user = grants(&[(Verb::Invoke, "tool:a")]);
        let channel_ceiling = grants(&[(Verb::Invoke, "tool:a")]);
        let unverified_ceiling = grants(&[(Verb::Invoke, "tool:a")]);

        let capped_ceiling = PermissionSet::effective(&channel_ceiling, Some(&unverified_ceiling));
        let effective = PermissionSet::effective(&user, Some(&capped_ceiling));

        assert!(effective.allows(Verb::Invoke, "tool:a"));
    }

    /// U7: holding the literal SUPERUSER grant does not exempt a principal
    /// from the unverified cap -- `dominates`'s carve-out (permission.rs's
    /// own doc comment above `SUPERUSER`) applies ONLY inside `dominates`/
    /// `first_uncovered`, never inside `effective`/`allows`, which is the
    /// ordinary turn/authorize() path this cap is part of.
    #[test]
    fn a_superuser_grant_is_still_capped_by_the_unverified_restriction() {
        let user = PermissionSet(vec![
            Grant {
                verb: SUPERUSER.0,
                resource: ResourceRef(SUPERUSER.1.to_string()),
            },
            Grant {
                verb: Verb::Invoke,
                resource: ResourceRef("tool:x".to_string()),
            },
        ]);
        let channel_ceiling = grants(&[(Verb::Invoke, "tool:*")]);
        let unverified_ceiling = grants(&[(Verb::Invoke, "tool:y")]); // deliberately NOT tool:x

        let capped_ceiling = PermissionSet::effective(&channel_ceiling, Some(&unverified_ceiling));
        let effective = PermissionSet::effective(&user, Some(&capped_ceiling));

        assert!(
            !effective.allows(Verb::Invoke, "tool:x"),
            "SUPERUSER must not exempt a principal from the unverified-channel cap"
        );
        assert!(effective.0.is_empty());
    }

    #[test]
    fn effective_narrows_a_capability_grant_to_a_tool_ceiling() {
        let user = grants(&[(Verb::Invoke, "capability:*")]);
        let ceiling = grants(&[(Verb::Invoke, "capability:rag/query")]);
        let effective = PermissionSet::effective(&user, Some(&ceiling));
        assert!(effective.allows(Verb::Invoke, "capability:rag/query"));
        assert!(!effective.allows(Verb::Invoke, "capability:rag/ingest"));
        assert!(!effective.allows(Verb::Invoke, "capability:rag"));
        // A tool-level user grant under a capability-level ceiling keeps only the tool.
        let user = grants(&[(Verb::Invoke, "capability:rag/query")]);
        let ceiling = grants(&[(Verb::Invoke, "capability:rag")]);
        let effective = PermissionSet::effective(&user, Some(&ceiling));
        assert!(effective.allows(Verb::Invoke, "capability:rag/query"));
        assert!(!effective.allows(Verb::Invoke, "capability:rag/ingest"));
    }

    #[test]
    fn names_capability_tools_table() {
        // `capability:*` plus a tool grant: true only for the capability the tool grant names (M8).
        let mix = grants(&[
            (Verb::Invoke, "capability:*"),
            (Verb::Invoke, "capability:c/t"),
        ]);
        assert!(mix.names_capability_tools(Verb::Invoke, "c"));
        assert!(!mix.names_capability_tools(Verb::Invoke, "d"));
        // Wildcard and capability-level grants alone do not name tools.
        assert!(
            !grants(&[(Verb::Invoke, "capability:*")]).names_capability_tools(Verb::Invoke, "c")
        );
        assert!(
            !grants(&[(Verb::Invoke, "capability:c")]).names_capability_tools(Verb::Invoke, "c")
        );
        // A tool grant of another capability, or a string-prefix sibling, does not count.
        let other = grants(&[(Verb::Invoke, "capability:d/t")]);
        assert!(!other.names_capability_tools(Verb::Invoke, "c"));
        let sibling = grants(&[(Verb::Invoke, "capability:c2/t")]);
        assert!(!sibling.names_capability_tools(Verb::Invoke, "c"));
        // Kind boundary.
        assert!(!grants(&[(Verb::Invoke, "tool:c/t")]).names_capability_tools(Verb::Invoke, "c"));
        // Verbs: invoke does not satisfy read; admin implies read.
        let g = grants(&[(Verb::Invoke, "capability:c/t")]);
        assert!(g.names_capability_tools(Verb::Invoke, "c"));
        assert!(!g.names_capability_tools(Verb::Read, "c"));
        let admin = grants(&[(Verb::Admin, "capability:c/t")]);
        assert!(admin.names_capability_tools(Verb::Read, "c"));
    }
}

#[cfg(test)]
mod verb_implication_tests {
    use super::*;

    fn set(pairs: &[(Verb, &str)]) -> PermissionSet {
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
    fn admin_implies_read_on_the_same_resource() {
        let s = set(&[(Verb::Admin, "admin:roles")]);
        assert!(s.allows(Verb::Read, "admin:roles"));
        assert!(s.allows(Verb::Admin, "admin:roles"));
        assert!(!s.allows(Verb::Read, "admin:users"), "other resource");
        assert!(!s.allows(Verb::Invoke, "admin:roles"), "never invoke");
    }

    #[test]
    fn read_does_not_imply_admin() {
        let s = set(&[(Verb::Read, "admin:roles")]);
        assert!(s.allows(Verb::Read, "admin:roles"));
        assert!(!s.allows(Verb::Admin, "admin:roles"));
    }

    #[test]
    fn an_admin_actor_dominates_a_read_target_but_not_vice_versa() {
        let admin = set(&[(Verb::Admin, "admin:roles")]);
        let read = set(&[(Verb::Read, "admin:roles")]);
        assert!(dominates(&admin, &read));
        assert!(!dominates(&read, &admin));
    }
}
