use crate::{
    engine::Decision, engine::PolicyEngine, AuthzRequest, Grant, PermissionSet, ResourceRef, Verb,
};
use sqlx::PgPool;

pub struct SqlPolicyEngine {
    pool: PgPool,
}

impl SqlPolicyEngine {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn verb_to_str(v: Verb) -> &'static str {
    match v {
        Verb::Invoke => "invoke",
        Verb::Read => "read",
        Verb::Admin => "admin",
    }
}

fn verb_from_str(s: &str) -> anyhow::Result<Verb> {
    match s {
        "invoke" => Ok(Verb::Invoke),
        "read" => Ok(Verb::Read),
        "admin" => Ok(Verb::Admin),
        other => anyhow::bail!("unknown verb {other:?} in role_permission row"),
    }
}

fn rows_to_permission_set(rows: Vec<(String, String)>) -> anyhow::Result<PermissionSet> {
    let mut grants = Vec::with_capacity(rows.len());
    for (verb, resource) in rows {
        grants.push(Grant {
            verb: verb_from_str(&verb)?,
            resource: ResourceRef(resource),
        });
    }
    Ok(PermissionSet(grants))
}

/// Gate-4 fix (turn.rs `originated_turn_fires_with_the_pinned_principal_
/// not_an_injected_one`): `schedule:<uuid>` is never an admin-bindable
/// capability -- `grant_schedule_invoke` (crates/store/src/schedule.rs)
/// is the only writer, it always grants exactly one freshly-created
/// schedule's own id to exactly the principal+channel pair that just
/// passed a FULLY CAPPED `authorize()` for `tool:kubeclaw/schedule_turn`
/// at creation time, and the role it writes to is `schedule-invoke-*`,
/// which `put_role`/the bind routes already refuse to let an admin touch
/// (`rbac::is_protected_role_name`). Intersecting THIS resource with
/// `unverified-ceiling` on top of that grants nothing new to an
/// unverified sender -- it only re-checks a permission the same cap
/// already vetted once -- but it does break every scheduled/originated
/// turn on an unverified channel outright, since the id is a random UUID
/// chosen at creation time and so can never be named in
/// `unverified-ceiling` ahead of time (U8(b)'s "widen it explicitly"
/// escape hatch is structurally impossible for a resource that doesn't
/// exist until the moment before it's needed). Evidence: a live e2e run
/// produced this `authz_audit` row: `deny | channel is unverified;
/// unverified-ceiling does not permit Invoke on schedule:<uuid> |
/// schedule:<uuid>`. U1's threat model (arch §4.5, §9 risk 2) is "an
/// unverified sender must not gain a capability via a wide bound role";
/// a schedule's own re-authorization token is not a capability in that
/// sense, so it is out of scope for the cap, not an exception to it.
///
/// Deliberately narrower than a bare `starts_with("schedule:")` (review
/// follow-up): `rbac::valid_resource_string` happily accepts
/// `"schedule:*"` too (`kind:*` is generically valid for every kind), and
/// `grant_schedule_invoke` is not the ONLY thing that can put a
/// `schedule:` permission into an ordinary, admin-created role -- nothing
/// stops an operator from `PUT`ting `{"verb":"invoke","resource":
/// "schedule:*"}` into a ROLE THEY NAME THEMSELVES and binding it to an
/// unverified channel's ceiling (that PUT/bind still goes through the
/// normal escalation-dominance guard, but U1's whole point is that
/// dominance is not the guarantee here -- the unverified cap is a SECOND,
/// independent restriction on top of it). A bare prefix match would treat
/// that wildcard as "the self-check," exempting it from the cap and
/// handing an unverified channel exactly the blanket
/// invoke-any-schedule capability U1 exists to prevent. Requiring the
/// remainder to parse as a `Uuid` restricts the exemption to the literal
/// shape `grant_schedule_invoke` ever writes -- a per-instance id that
/// only comes into being (and only gets bound to this exact
/// principal+channel pair) after ITS creation already passed the fully
/// capped `authorize()` for `tool:kubeclaw/schedule_turn`. A wildcard or
/// any other non-UUID `schedule:` resource is a distinguishable shape and
/// stays fully subject to the cap, same as `tool:*`/`credential:*` would.
fn is_schedule_self_resource(resource: &str) -> bool {
    resource
        .strip_prefix("schedule:")
        .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
}

/// Literal `(verb, resource)` string equality against `set`'s own grants --
/// deliberately NOT `PermissionSet::allows`/`resource::matches_pattern`,
/// which would also count a `schedule:*` (or any other wildcard) grant as
/// covering a concrete `schedule:<uuid>`. Used only to confirm the schedule
/// self-check exemption is backed by the exact, narrow grant
/// `grant_schedule_invoke` writes, never a broader one that happens to
/// dominate it.
///
/// Residual assumption (quality-review follow-up): this only checks that
/// SOME role bound to the channel's ceiling grants this exact literal
/// string -- it does not verify the grant actually came from
/// `grant_schedule_invoke`'s own `schedule-invoke-<id>-*` role. Nothing
/// here stops an admin from `PUT`ting `{"verb":"invoke","resource":
/// "schedule:<some-real-uuid>"}` into an ordinary, self-named role and
/// binding it to an unverified channel's ceiling by hand -- that would
/// satisfy both `is_schedule_self_resource` and this check exactly like a
/// real `grant_schedule_invoke` grant would. This is inert today, not
/// enforced: `authorize()` is called with a `schedule:`-kind resource from
/// exactly one call site in the whole codebase, `fire_one`
/// (crates/coordinator/src/schedule/mod.rs), and it always authorizes
/// `row.principal` -- the schedule's own pinned creator, never an
/// attacker/caller-supplied principal -- so there is no live path from
/// "controls an unverified channel" to "gets an arbitrary schedule fired"
/// even with such a hand-placed grant in the ceiling. If a second
/// `authorize()` call site for a `schedule:` resource is ever added,
/// re-check this: the safety argument lives in "nothing else calls
/// `authorize()` this way," not in anything `has_exact_grant`/
/// `is_schedule_self_resource` themselves verify.
fn has_exact_grant(set: &PermissionSet, verb: Verb, resource: &str) -> bool {
    set.0
        .iter()
        .any(|g| g.verb == verb && g.resource.0 == resource)
}

/// Three-state trust classification of a channel's `channel_manifest.verification` (docs/specs/2026-10-09-v2-device-bound-identity.md
/// section 4). Replaces the old boolean classifier, which is deliberately gone: a retained boolean would read `Attested` as
/// "not unverified", i.e. verified. Unknown strings classify `Unverified`, NEVER `Attested`: fail closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelTrust {
    /// A third party the coordinator itself consults vouches for the sender (oidc_jwt, matrix_event, signed_webhook): no cap.
    Verified,
    /// `adapter_attested`: the adapter asserts the sender; capped by the protected `attested-ceiling` role.
    Attested,
    /// `none`, missing, or anything unrecognised: capped by the protected `unverified-ceiling` role.
    Unverified,
}

pub const UNVERIFIED_CEILING_ROLE: &str = "unverified-ceiling";
pub const ATTESTED_CEILING_ROLE: &str = "attested-ceiling";

pub fn channel_trust(verification: Option<&str>) -> ChannelTrust {
    match verification {
        Some("oidc_jwt" | "matrix_event" | "signed_webhook") => ChannelTrust::Verified,
        Some("adapter_attested") => ChannelTrust::Attested,
        _ => ChannelTrust::Unverified,
    }
}

impl ChannelTrust {
    /// The protected cap role for this trust level; `None` for Verified.
    pub fn ceiling_role(self) -> Option<&'static str> {
        match self {
            ChannelTrust::Verified => None,
            ChannelTrust::Attested => Some(ATTESTED_CEILING_ROLE),
            ChannelTrust::Unverified => Some(UNVERIFIED_CEILING_ROLE),
        }
    }
    /// The claim string: "verified" | "attested" | "unverified".
    pub fn as_claim(self) -> &'static str {
        match self {
            ChannelTrust::Verified => "verified",
            ChannelTrust::Attested => "attested",
            ChannelTrust::Unverified => "unverified",
        }
    }
}

/// U6: the deny reason when the channel's own ceiling granted a permission but the trust cap removed it. Both texts contain
/// their role name, so `reason.contains("unverified-ceiling")` assertions elsewhere stay valid.
fn cap_denial(trust: ChannelTrust, role: &str, verb: Verb, resource: &str) -> String {
    match trust {
        ChannelTrust::Attested => {
            format!("channel is adapter-attested; {role} does not permit {verb:?} on {resource}")
        }
        _ => format!("channel is unverified; {role} does not permit {verb:?} on {resource}"),
    }
}

impl SqlPolicyEngine {
    /// grants(user) ∪ grants(user's groups) — the union half of §4.2's
    /// composition rule. Done here, in SQL plus one pure merge, because it
    /// requires the database; `PermissionSet::effective` (Task 7) only
    /// receives the already-unioned result.
    async fn load_user_and_group_grants(
        &self,
        principal_id: &str,
    ) -> anyhow::Result<PermissionSet> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            r#"
            WITH user_groups AS (
                SELECT group_id::text AS gid
                FROM group_member
                WHERE user_id = $1::uuid
            )
            SELECT rp.verb, rp.resource
            FROM role_permission rp
            JOIN role_binding rb ON rb.role_id = rp.role_id
            WHERE (rb.subject_kind = 'user' AND rb.subject_id = $1)
               OR (rb.subject_kind = 'group' AND rb.subject_id IN (SELECT gid FROM user_groups))
            "#,
        )
        .bind(principal_id)
        .fetch_all(&self.pool)
        .await?;
        rows_to_permission_set(rows)
    }

    /// D4 U1/U3, spec delta 1: `verification` not in `{oidc_jwt,
    /// matrix_event}` is unverified -- including `None`, i.e. no
    /// `channel_manifest` row joins to this instance at all (a stale id,
    /// or a synthetic one). Fail closed: an unknown state is never read
    /// as "no restriction," the same rule U4 applies to a missing
    /// `unverified-ceiling` role row.
    async fn load_channel_verification(&self, channel_id: &str) -> anyhow::Result<Option<String>> {
        sqlx::query_scalar(
            r#"
            SELECT cm.verification
            FROM channel_instance ci
            JOIN channel_manifest cm ON cm.type = ci.type
            WHERE ci.id = $1
            "#,
        )
        .bind(channel_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(Into::into)
    }

    /// Forgejo #5: the instance's own `ceiling_role` override (migration
    /// 0041), `None` when unset or the instance is unknown.
    async fn load_channel_ceiling_override(
        &self,
        channel_id: &str,
    ) -> anyhow::Result<Option<String>> {
        let role: Option<Option<String>> =
            sqlx::query_scalar("SELECT ceiling_role FROM channel_instance WHERE id = $1")
                .bind(channel_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(role.flatten())
    }

    /// U1/U4: the named cap role's (`unverified-ceiling` / `attested-ceiling`) own permissions, read by name
    /// (never via `role_binding`). Zero rows -- whether because the role
    /// was never widened (U3's seeded default) or, contrary to U4's
    /// protection, is somehow missing entirely -- yields an empty
    /// `PermissionSet` either way: fail closed, not "no restriction."
    async fn load_ceiling_role(&self, role: &str) -> anyhow::Result<PermissionSet> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            r#"
            SELECT rp.verb, rp.resource
            FROM role_permission rp
            JOIN role r ON r.id = rp.role_id
            WHERE r.name = $1
            "#,
        )
        .bind(role)
        .fetch_all(&self.pool)
        .await?;
        rows_to_permission_set(rows)
    }

    /// ceiling(channel_instance) — the right-hand side of §4.2's
    /// composition rule. A channel instance with no role_binding rows at
    /// all yields an empty (not `None`) PermissionSet: it ceilings every
    /// principal down to nothing, which is the correct behavior for a
    /// channel nobody has configured any grants for.
    async fn load_channel_ceiling(&self, channel_id: &str) -> anyhow::Result<PermissionSet> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            r#"
            SELECT rp.verb, rp.resource
            FROM role_permission rp
            JOIN role_binding rb ON rb.role_id = rp.role_id
            WHERE rb.subject_kind = 'channel_instance' AND rb.subject_id = $1
            "#,
        )
        .bind(channel_id)
        .fetch_all(&self.pool)
        .await?;
        rows_to_permission_set(rows)
    }

    /// Every decision, allow or deny, gets exactly one audit row (spec
    /// §4.3). `turn_id` is left NULL: `AuthzRequest` has no turn context to
    /// give it yet in this milestone.
    ///
    /// Writes against `crates/store/migrations/0004_audit_quota.sql`: the
    /// column is `principal` (a UUID), and `reason TEXT NOT NULL` means every
    /// row, allow or deny, carries a non-empty human-readable reason.
    #[allow(clippy::too_many_arguments)]
    async fn write_audit(
        &self,
        principal_id: uuid::Uuid,
        verb: Verb,
        resource: &str,
        verdict: &str,
        reason: &str,
        via: Option<&str>,
        rationale: Option<&str>,
        agent_run: Option<uuid::Uuid>,
    ) -> anyhow::Result<()> {
        kubeclaw_store::audit::insert_audit_full(
            &self.pool,
            &kubeclaw_store::audit::AuditInsert {
                principal: principal_id,
                verb: verb_to_str(verb),
                resource,
                verdict,
                reason,
                via,
                rationale,
                agent_run,
            },
        )
        .await
    }
}

#[async_trait::async_trait]
impl PolicyEngine for SqlPolicyEngine {
    async fn authorize(&self, req: &AuthzRequest) -> anyhow::Result<Decision> {
        let principal_id = req.principal.0.to_string();
        let resource = req.resource.0.as_str();

        // S3-T4: a disabled (or deleted) principal is denied unconditionally,
        // before any grant is even loaded -- this is the one chokepoint
        // every tool invocation, capability, hook, admin route
        // (`require_admin_grant`), and channel-access check already funnels
        // through, so gating it here covers all of them with no per-caller
        // change. Deliberately NOT implemented by zeroing `effective_grants`
        // for a disabled principal (its own doc comment above explains why:
        // the admin surface's escalation guards -- set-password, the
        // disable/enable routes themselves, role/binding/group routes --
        // call `effective_grants` directly to reason about a target's
        // NOMINAL permission set regardless of whether they are currently
        // active. Zeroing it here would make every one of those guards
        // trivially pass against a disabled target, which is exactly
        // backwards for `/admin/users/:username/enable`: a narrow admin
        // re-enabling a disabled superadmin must still fail dominance.
        let active: Option<bool> =
            sqlx::query_scalar(r#"SELECT status = 'active' FROM "user" WHERE id = $1::uuid"#)
                .bind(&principal_id)
                .fetch_optional(&self.pool)
                .await?;
        if active != Some(true) {
            let reason = "principal is disabled or does not exist".to_string();
            self.write_audit(
                req.principal.0,
                req.verb,
                resource,
                "deny",
                &reason,
                req.via.as_deref(),
                req.rationale.as_deref(),
                req.agent_run,
            )
            .await?;
            return Ok(Decision::Deny { reason });
        }

        let user_grants = self.effective_grants(req.principal).await?;

        // D4 U1/U2: an unverified channel's ceiling is additionally
        // capped by role `unverified-ceiling`'s own permissions, computed
        // right here -- the ONE chokepoint every write path that can
        // widen a channel's ceiling (a bind, a role PUT after the bind
        // already exists, or a verification downgrade on the channel
        // type) funnels through, so none of those routes needs its own
        // guard (design-input.md §4 option (d)). `capped_from` carries
        // the PRE-cap channel ceiling only when the cap actually applied,
        // so the decision branch below can tell U6's distinct reason
        // apart from the ordinary one. Gate-4 fix: `schedule:<uuid>`
        // fire-time re-checks are exempt (`is_schedule_self_resource`,
        // doc comment above has the full reasoning + evidence) -- they
        // are not a bindable capability, so they are out of U1's scope.
        // ponytail: `load_channel_ceiling`/`load_channel_verification`/
        // `load_ceiling_role` below are three separate statements
        // with no shared snapshot (no transaction), so a concurrent write
        // between them could see a torn mix of old and new state; accepted
        // because it self-corrects on the very next `authorize()` call --
        // add a snapshotting transaction if that window ever needs closing.
        let (ceiling, capped_from) = if let Some(channel) = &req.channel {
            let raw = self.load_channel_ceiling(&channel.0).await?;
            let verification = self.load_channel_verification(&channel.0).await?;
            // The schedule self-check is exempt from the cap ONLY when the
            // raw channel ceiling holds an EXACT (non-wildcard) grant for
            // THIS precise `schedule:<uuid>` -- never merely because the
            // REQUESTED resource looks like one. `has_exact_grant` is a
            // literal string comparison, not `resource::matches_pattern`,
            // so a channel ceiling holding `schedule:*` (a syntactically
            // valid, ordinary admin-bound permission -- see
            // `is_schedule_self_resource`'s doc comment) never satisfies
            // it: that wildcard stays fully capped, exactly like
            // `tool:*`/`credential:*` would. Only the literal shape
            // `grant_schedule_invoke` writes -- one exact resource string
            // per schedule, bound to exactly the creating channel --
            // exempts.
            let exempt =
                is_schedule_self_resource(resource) && has_exact_grant(&raw, req.verb, resource);
            let trust = channel_trust(verification.as_deref());
            match trust.ceiling_role() {
                Some(install_wide) if !exempt => {
                    // Per-instance override applies exactly where the
                    // install-wide cap does (none / adapter_attested);
                    // Verified channels never reach this arm.
                    let role = self
                        .load_channel_ceiling_override(&channel.0)
                        .await?
                        .unwrap_or_else(|| install_wide.to_string());
                    let restricted = self.load_ceiling_role(&role).await?;
                    let capped = PermissionSet::effective(&raw, Some(&restricted));
                    (Some(capped), Some((raw, trust, role)))
                }
                _ => (Some(raw), None),
            }
        } else {
            (None, None)
        };

        let effective = PermissionSet::effective(&user_grants, ceiling.as_ref());
        let decision = if effective.allows(req.verb, resource) {
            Decision::Allow
        } else if !user_grants.allows(req.verb, resource) {
            Decision::Deny {
                reason: format!("principal has no grant for {:?} on {resource}", req.verb),
            }
        } else if let Some((raw_ceiling, trust, cap_role)) = &capped_from {
            // U6: distinguish "the channel's OWN ceiling never granted
            // this" from "the channel's ceiling granted it, but the
            // unverified-channel cap removed it" -- recompute what the
            // decision would have been WITHOUT the cap, against the
            // pre-cap ceiling this branch only has when the cap applied.
            let pre_cap_effective = PermissionSet::effective(&user_grants, Some(raw_ceiling));
            if pre_cap_effective.allows(req.verb, resource) {
                Decision::Deny {
                    reason: cap_denial(*trust, cap_role, req.verb, resource),
                }
            } else {
                Decision::Deny {
                    reason: format!(
                        "channel ceiling does not permit {:?} on {resource}",
                        req.verb
                    ),
                }
            }
        } else {
            Decision::Deny {
                reason: format!(
                    "channel ceiling does not permit {:?} on {resource}",
                    req.verb
                ),
            }
        };

        let (verdict, reason) = match &decision {
            Decision::Allow => (
                "allow",
                format!(
                    "principal has an effective grant for {:?} on {resource}",
                    req.verb
                ),
            ),
            Decision::Deny { reason } => ("deny", reason.clone()),
        };
        self.write_audit(
            req.principal.0,
            req.verb,
            resource,
            verdict,
            &reason,
            req.via.as_deref(),
            req.rationale.as_deref(),
            req.agent_run,
        )
        .await?;

        Ok(decision)
    }

    /// No audit row: this is a read used by administration guards (A9/A10),
    /// not an authorization decision (`authorize` is the only call site
    /// that writes `authz_audit`).
    ///
    /// (S3-T4) Deliberately NOT filtered by `"user".status`: it reports the
    /// principal's NOMINAL grants (what they hold via `role_binding`,
    /// active or not), which is what a dominance guard needs to reason
    /// about -- including `/admin/users/:username/enable`'s own guard,
    /// which by definition runs against a currently-disabled target.
    /// `authorize` (above) is the one place `"user".status` is enforced.
    async fn effective_grants(
        &self,
        principal: kubeclaw_store::PrincipalId,
    ) -> anyhow::Result<PermissionSet> {
        self.load_user_and_group_grants(&principal.0.to_string())
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_trust_classifies_the_five_known_values() {
        for v in ["oidc_jwt", "matrix_event", "signed_webhook"] {
            assert_eq!(channel_trust(Some(v)), ChannelTrust::Verified, "{v}");
        }
        assert_eq!(
            channel_trust(Some("adapter_attested")),
            ChannelTrust::Attested
        );
        assert_eq!(channel_trust(Some("none")), ChannelTrust::Unverified);
        assert_eq!(channel_trust(None), ChannelTrust::Unverified);
    }

    /// Guards against a typo/case mismatch silently being read as a STRONGER state: `channel_manifest.verification`'s CHECK
    /// only allows the five lowercase values, but this function has no such constraint of its own to lean on. Never Attested,
    /// never Verified.
    #[test]
    fn unknown_strings_and_case_variants_are_unverified_never_attested() {
        for v in [
            "ADAPTER_ATTESTED",
            "Adapter_Attested",
            "adapter-attested",
            "attested",
            "",
            " adapter_attested",
            "adapter_attested ",
            "adapter_attested\0",
            "OIDC_JWT",
            "matrix",
            "signed-webhook",
        ] {
            assert_eq!(channel_trust(Some(v)), ChannelTrust::Unverified, "{v:?}");
        }
    }

    #[test]
    fn each_trust_level_names_its_own_cap_role_and_claim() {
        assert_eq!(ChannelTrust::Verified.ceiling_role(), None);
        assert_eq!(
            ChannelTrust::Attested.ceiling_role(),
            Some("attested-ceiling")
        );
        assert_eq!(
            ChannelTrust::Unverified.ceiling_role(),
            Some("unverified-ceiling")
        );
        assert_eq!(
            (
                ChannelTrust::Verified.as_claim(),
                ChannelTrust::Attested.as_claim(),
                ChannelTrust::Unverified.as_claim()
            ),
            ("verified", "attested", "unverified")
        );
    }

    #[test]
    fn the_deny_text_names_the_cap_role_that_removed_the_grant() {
        let a = cap_denial(
            ChannelTrust::Attested,
            "attested-ceiling",
            Verb::Invoke,
            "tool:x",
        );
        assert_eq!(
            a,
            "channel is adapter-attested; attested-ceiling does not permit Invoke on tool:x"
        );
        let u = cap_denial(
            ChannelTrust::Unverified,
            "unverified-ceiling",
            Verb::Invoke,
            "tool:x",
        );
        assert_eq!(
            u,
            "channel is unverified; unverified-ceiling does not permit Invoke on tool:x"
        );
        assert!(a.contains("attested-ceiling") && !a.contains("unverified-ceiling"));
    }

    /// Gate-4 regression: only a literal `schedule:<uuid>` is exempt from
    /// the unverified-channel cap -- the exact shape `grant_schedule_invoke`
    /// ever writes. A resource that merely CONTAINS "schedule:" past its
    /// own kind prefix (e.g. a maliciously-named tool) must not slip
    /// through via a substring match.
    #[test]
    fn is_schedule_self_resource_matches_only_a_literal_schedule_uuid() {
        assert!(is_schedule_self_resource(
            "schedule:ea3f5f65-1bbe-4f65-ba5b-e3f505cdf776"
        ));
        assert!(!is_schedule_self_resource("tool:schedule:evil"));
        assert!(!is_schedule_self_resource("tool:kubeclaw/schedule_turn"));
        assert!(!is_schedule_self_resource("credential:schedule-x"));
    }

    /// Review follow-up: `"schedule:*"` (and any other non-UUID
    /// `schedule:`-kind resource) is a DISTINCT, distinguishable shape from
    /// what `grant_schedule_invoke` ever writes, and `rbac::
    /// valid_resource_string` accepts it as a syntactically valid
    /// permission an ordinary admin-created role could name -- so it must
    /// stay fully subject to the unverified-channel cap, never treated as
    /// the self-check exemption. A bare `starts_with("schedule:")` would
    /// have wrongly exempted every one of these, handing an unverified
    /// channel a blanket "invoke any schedule" grant the moment any role
    /// bound to its ceiling held it.
    #[test]
    fn is_schedule_self_resource_rejects_the_schedule_wildcard_and_non_uuid_names() {
        assert!(!is_schedule_self_resource("schedule:*"));
        assert!(!is_schedule_self_resource("schedule:"));
        assert!(!is_schedule_self_resource("schedule:not-a-uuid"));
        assert!(!is_schedule_self_resource("schedule:123"));
    }

    /// Quality-review follow-up: `Uuid::parse_str` is more lenient than the
    /// one canonical (lowercase, hyphenated, `Display`-formatted) shape
    /// `grant_schedule_invoke` ever writes -- it also accepts uppercase hex
    /// and a braced form (among others). Recorded here as an explicit fact,
    /// not left as an unverified claim in prose: this is harmless because
    /// `has_exact_grant` is plain string equality against `raw`, and the
    /// only writer of a `schedule:` permission today always builds it via
    /// `format!("schedule:{}", schedule_id.0)` on a `Uuid`, whose `Display`
    /// is always canonical -- so `raw` can never contain one of these
    /// looser forms unless an admin hand-placed it (the same residual
    /// provenance assumption `has_exact_grant`'s own doc comment names).
    #[test]
    fn is_schedule_self_resource_is_lenient_about_uuid_formatting_like_uuid_parse_str_is() {
        assert!(is_schedule_self_resource(
            "schedule:AAAAAAAA-AAAA-AAAA-AAAA-AAAAAAAAAAAA"
        ));
        assert!(is_schedule_self_resource(
            "schedule:{ea3f5f65-1bbe-4f65-ba5b-e3f505cdf776}"
        ));
    }
}
