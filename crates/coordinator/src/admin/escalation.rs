//! The shared escalation-guard machinery (A9/A10/A11): "does the actor's
//! effective grant set dominate a target permission set" is the one check
//! `role_routes.rs`'s PUT/DELETE, `binding_routes.rs`'s POST/DELETE, and now
//! `user_routes.rs`'s set-password route (plus `admin::mod`'s
//! `/admin/identities` link/unlink) all need -- extracted here (Task 15,
//! controller ruling) once a third call site made the previous
//! per-file-duplicated copies (each file's own doc comment said so
//! explicitly) worth collapsing into one. No behavior change from the
//! extraction itself: every caller's 403 body, downcast type, and control
//! flow is unchanged, just sourced from here.

use kubeclaw_policy::{first_uncovered, Grant, PermissionSet, ResourceRef, Verb};
use kubeclaw_store::rbac::Permission;

/// `role_permission.verb`'s CHECK constraint allows exactly these three
/// strings (0002_rbac.sql); every caller has already confirmed `verb` is
/// one of them (`rbac::valid_verb`, or the fixed set `Permission` rows are
/// ever constructed from) before this is ever called, so the wildcard arm
/// is genuinely unreachable, not a silent default.
pub(crate) fn parse_verb(verb: &str) -> Verb {
    match verb {
        "invoke" => Verb::Invoke,
        "read" => Verb::Read,
        "admin" => Verb::Admin,
        other => unreachable!("valid_verb already rejected {other:?}"),
    }
}

/// Inverse of `parse_verb`, for rendering a `Grant` named by
/// `kubeclaw_policy::first_uncovered` back into the wire vocabulary (a 403
/// body names the missing permission as `"{verb} {resource}"`, e.g. `"invoke
/// tool:y"` -- the same strings the request body itself uses).
pub(crate) fn verb_str(verb: Verb) -> &'static str {
    match verb {
        Verb::Invoke => "invoke",
        Verb::Read => "read",
        Verb::Admin => "admin",
    }
}

pub(crate) fn to_permission_set(permissions: &[Permission]) -> PermissionSet {
    PermissionSet(
        permissions
            .iter()
            .map(|p| Grant {
                verb: parse_verb(&p.verb),
                resource: ResourceRef(p.resource.clone()),
            })
            .collect(),
    )
}

/// The escalation guard's own error. Distinct from every `rbac::` error
/// type so a caller's `match` can tell "the store refused this" apart from
/// "the dominance guard refused this". `missing_grant` is the specific
/// `"{verb} {resource}"` pair the actor does not hold (e.g. `"invoke
/// tool:y"`) -- both `Display`'s 403-body sentence and `log_refusal`'s
/// (W1) structured `missing_grant` field are built from this one value, so
/// they can never drift apart.
#[derive(Debug)]
pub(crate) struct NotDominated {
    pub(crate) missing_grant: String,
}

impl std::fmt::Display for NotDominated {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "actor does not hold {}", self.missing_grant)
    }
}
impl std::error::Error for NotDominated {}

/// The shared rule (A9/A10/A11): `Some(NotDominated { .. })` naming the
/// first grant in `target` that `actor` does not cover, via
/// `first_uncovered` (which already applies the `SUPERUSER` containment
/// carve-out); `None` iff `actor` dominates `target` entirely. Every
/// escalation guard in this crate goes through this one function so the
/// 403 message is worded identically everywhere.
pub(crate) fn not_dominated(actor: &PermissionSet, target: &PermissionSet) -> Option<NotDominated> {
    first_uncovered(actor, target).map(|missing| NotDominated {
        missing_grant: format!("{} {}", verb_str(missing.verb), missing.resource.0),
    })
}

/// What acting as user `target` gives (the "target" side of every user-target guard: set-password, disable/enable/approve,
/// erase, an API key for another user, identity link/unlink/clear-relink, the integration flag): the user's nominal role grants
/// (`effective_grants`, never zeroed for a disabled user) PLUS, for every scope of every grant the user holds IN FORCE as a delegate
/// (`access_grant::in_force_scopes_as_delegate`, dormant ones included, since enable or un-flagging revives them), the install-wide
/// operator right that scope needs at creation (`delegation::operator_right`). So an actor who could not have granted that reach
/// cannot take it over by impersonating the delegate (docs/reviews/2026-12-06-rbac-review-triage.md F1).
pub(crate) async fn user_reach(
    state: &super::AdminState,
    target: kubeclaw_store::PrincipalId,
) -> anyhow::Result<PermissionSet> {
    let mut reach = state.policy.effective_grants(target).await?;
    for scope in
        kubeclaw_store::access_grant::in_force_scopes_as_delegate(&state.pool, target.0).await?
    {
        let (verb, resource) = crate::delegation::operator_right(scope);
        reach.0.push(Grant {
            verb,
            resource: ResourceRef(resource.to_string()),
        });
    }
    Ok(reach)
}

/// W1 (review follow-up): every escalation-guard refusal must leave a
/// trace. Before this, the 403s from `not_dominated`/`NotDominated` in role
/// PUT/DELETE, binding create/delete, set-password, and identity
/// link/unlink emitted no log line at all -- `authz_audit` only records the
/// coarse per-route `admin:<resource>` grant allow (the access middleware's) (did the actor hold
/// `admin:roles`/`admin:users`?), which says nothing about a refused
/// escalation ATTEMPT. This is the one place that warning is written, so
/// every one of those six call sites goes through it instead of each
/// inventing its own log line (and risking one being forgotten).
///
/// Fields: `actor` (the principal who was refused), `kind` (the resource
/// family -- `"role"`/`"binding"`/`"user"`), `target` (the role name, the
/// `role/subject_kind/subject` binding triple, or the target username the
/// actor tried to act on), `action` (`"put"`/`"delete"`/`"create"`/
/// `"set_password"`/`"link_identity"`/`"unlink_identity"`), and
/// `missing_grant` (the specific `"{verb} {resource}"` the actor does not
/// hold). NEVER pass a password or credential as any argument here -- none
/// of today's six call sites have one in scope at the point they call
/// this.
///
/// (fu-e1, review follow-up -- BLOCKING log injection): `kind` and `action`
/// are always a fixed literal chosen by the caller, but `target` is not --
/// `binding_routes.rs`'s two call sites build it as `"{role}/{subject_kind}
/// /{subject}"`, and `subject` is attacker-controlled free text that the
/// dominance check refuses on BEFORE `rbac::create_binding`/
/// `delete_binding` ever validate it (see those functions' own doc
/// comments: the `check` closure runs before the subject lookup). A
/// `subject` containing a raw newline or a forged `key="value"` fragment
/// would previously reach this line verbatim (logged with `%`, i.e.
/// `Display`), letting it inject a fake second log line or fake fields.
/// `?` (`Debug`) escapes quotes and control characters instead of passing
/// them through, and is applied to EVERY caller-supplied string here --
/// `kind`/`action` too, even though today's call sites only ever pass a
/// fixed literal for those, purely so this stays safe if a future call
/// site ever passes something less trusted. `target` is additionally
/// truncated (`truncate_for_log`) before formatting, so a refusal can never
/// write an unbounded amount of attacker-chosen text into the log either.
///
/// F3 (docs/reviews/2026-12-06-rbac-review-triage.md): the refusal also writes one `authz_audit` deny row (principal the actor, verb
/// `admin`, resource `<kind>:<target>`, reason naming the action and the missing grant, via `admin`). Best effort: the request is
/// refused either way, and a failed write is logged.
pub(crate) async fn log_refusal(
    pool: &sqlx::PgPool,
    actor: kubeclaw_store::PrincipalId,
    kind: &str,
    target: &str,
    action: &str,
    err: &NotDominated,
) {
    let target = truncate_for_log(target, 256);
    tracing::warn!(
        actor = %actor.0,
        kind = ?kind,
        target = ?target,
        action = ?action,
        missing_grant = %err.missing_grant,
        "admin escalation guard refused"
    );
    let reason = format!(
        "escalation refused: action={action} missing={}",
        err.missing_grant
    );
    let resource = format!("{kind}:{target}");
    if let Err(e) =
        kubeclaw_store::audit::insert_admin_refusal(pool, actor.0, &resource, &reason).await
    {
        tracing::error!(error = %e, "writing an escalation refusal audit row failed");
    }
}

/// Truncates `s` to at most `max_chars` `char`s (not bytes -- slicing on a
/// byte offset could land inside a multi-byte UTF-8 codepoint and panic),
/// appending `"…"` when truncation actually happened. `log_refusal`'s
/// `target` has no length ceiling of its own before reaching this point --
/// a refused request could otherwise write an arbitrarily large log line.
fn truncate_for_log(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut truncated: String = s.chars().take(max_chars).collect();
        truncated.push('…');
        truncated
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// (fu-e1) `truncate_for_log` leaves a short string untouched and
    /// truncates a long one to exactly `max_chars` characters plus the `…`
    /// marker -- `chars().count()`, not `len()`, so this also holds for
    /// multi-byte input (a boundary a byte-based `s[..n]` slice could panic
    /// on).
    #[test]
    fn truncate_for_log_leaves_short_input_untouched_and_caps_long_input() {
        assert_eq!(truncate_for_log("short", 256), "short");
        let long = "x".repeat(300);
        let truncated = truncate_for_log(&long, 256);
        assert_eq!(truncated.chars().count(), 257);
        assert!(truncated.ends_with('…'));

        let multibyte = "é".repeat(10);
        assert_eq!(truncate_for_log(&multibyte, 5).chars().count(), 6);
    }
}
