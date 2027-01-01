//! Semantic checks a JSON Schema cannot express, run by the
//! registry routes (`registry_routes.rs`) AFTER `kubeclaw_proto::validate`
//! and BEFORE any database write. Pure functions with no I/O, so each is
//! unit-tested directly here, independent of the HTTP layer and independent
//! of whatever the JSON Schema also happens to catch.

use crate::gateway::credentials::CREDENTIAL_CAP;
use kubeclaw_broker::{Catalog, Destination};
use kubeclaw_policy::{PermissionSet, Verb};
use kubeclaw_proto::GATEWAY_CATALOG_ID;
use kubeclaw_store::registry::{CapabilityManifest, GroupsForm, IdentityClaimsDecl, Upstream, Uses, WorkloadDecl};

/// Names/types reserved for the coordinator's own namespace. Ruling
/// (docs/plans/2026-09-24-v2-registry-manifests.md): the manifest name
/// charsets (`^[a-z0-9_]+$` for tool/capability names, `^[a-z0-9-]+$` for
/// channel type) can never contain '/', so a literal `kubeclaw/` prefix
/// check would be dead code -- the coordinator's own built-ins use that
/// separator precisely because manifests cannot (`kubeclaw/schedule_turn`,
/// `kubeclaw/on_turn_pre`). This checks the separators manifests CAN use
/// instead, closing the adjacent gap the schema's charset leaves open.
pub fn is_reserved_name(name: &str) -> bool {
    name == "kubeclaw" || name.starts_with("kubeclaw_") || name.starts_with("kubeclaw-")
}

/// Every credential id a tool/capability manifest declares must exist in
/// the broker catalog this coordinator loaded at startup -- fails
/// closed and catches a typo before it ever reaches a turn. Returns every
/// id that does NOT resolve, in the order given; empty means valid.
/// `channel_manifest` has no `credentials` column, so this is never called
/// for a channel manifest.
pub fn unknown_credential_ids(credentials: &[String], catalog: &Catalog) -> Vec<String> {
    credentials
        .iter()
        .filter(|id| !catalog.entries.iter().any(|e| &e.id == *id))
        .cloned()
        .collect()
}

/// `unknown_credential_ids` for a manifest whose `credentials` may also name an OPERATOR service (spec 5.1): a name in `service_names`
/// is known. The service itself is resolved (status, scope, key) at dispatch; registration checks only that it exists.
pub fn unknown_credential_ids_excluding_services(
    credentials: &[String],
    catalog: &Catalog,
    service_names: &std::collections::HashSet<String>,
) -> Vec<String> {
    unknown_credential_ids(credentials, catalog)
        .into_iter()
        .filter(|id| !service_names.contains(id))
        .collect()
}

/// `user_services: true` requires the tool's own `args_json_schema` to declare a string parameter `service` (spec 5.1): the model
/// picks the service through it and the coordinator reads `arguments.service` at dispatch.
pub fn user_services_schema_error(args_json_schema: &serde_json::Value) -> Option<&'static str> {
    let ty = args_json_schema
        .get("properties")
        .and_then(|p| p.get("service"))
        .and_then(|s| s.get("type"))
        .and_then(|t| t.as_str());
    (ty != Some("string")).then_some(
        "user_services: true requires args_json_schema.properties.service.type to be \"string\"",
    )
}

/// Spec §4.2, the pure half of `uses` validation: the list must not name the
/// manifest's own name (self-use) or any reserved name. Returns one message
/// per offending entry; empty means valid. The DB half (referenced
/// capability is registered) lives in `registry_routes.rs`.
pub fn uses_name_errors(own_name: &str, uses: &Uses) -> Vec<String> {
    let mut errs = Vec::new();
    if uses.capabilities.len() > kubeclaw_store::registry::MAX_USES_CAPABILITIES {
        errs.push(format!(
            "uses.capabilities lists {} capabilities, at most {} are allowed",
            uses.capabilities.len(),
            kubeclaw_store::registry::MAX_USES_CAPABILITIES
        ));
    }
    for name in &uses.capabilities {
        if name == own_name {
            errs.push("uses.capabilities names the manifest's own name".to_string());
        }
        if is_reserved_name(name) {
            errs.push("uses.capabilities names an entry which uses the reserved 'kubeclaw' namespace".to_string());
        }
    }
    if uses.agents.len() > kubeclaw_store::registry::MAX_USES_AGENTS {
        errs.push(format!(
            "uses.agents lists {} profiles, at most {} are allowed",
            uses.agents.len(),
            kubeclaw_store::registry::MAX_USES_AGENTS
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    for entry in &uses.agents {
        if !valid_agent_profile_name(entry.profile()) {
            errs.push("uses.agents names an entry which is not an agent profile name (lower-case letters, digits and single underscores, at most 61)".to_string());
        }
        if !seen.insert(entry.profile()) {
            errs.push("uses.agents names an entry more than once".to_string());
        }
        if let Some(tools) = entry.ceiling() {
            agent_ceiling_errors(tools, &mut errs);
        } else if matches!(entry, kubeclaw_store::registry::AgentUse::Scoped(_)) && !entry.approvals() && !entry.scoped() {
            errs.push("uses.agents object entries must set tools, approvals: true, scoped: true or a combination".to_string());
        }
    }
    task_budget_errors(uses, &mut errs);
    if uses.nested_calls_per_task.is_some_and(|n| !nested_calls_in_range(n)) {
        errs.push("uses.nested_calls_per_task must be an integer from 1 to 100000".to_string());
    }
    errs
}

/// `uses.nested_calls_per_task` range: 1 to 100000.
fn nested_calls_in_range(n: u32) -> bool {
    (1..=100_000).contains(&n)
}

/// `uses.task_budget` (spec TQ3): at least one member, each from 1 to 1000000000000.
fn task_budget_errors(uses: &Uses, errs: &mut Vec<String>) {
    let Some(b) = &uses.task_budget else { return };
    if b.tokens.is_none() && b.cost_microusd.is_none() {
        errs.push("uses.task_budget must set tokens, cost_microusd or both".to_string());
    }
    if !b.tokens_valid() {
        errs.push("uses.task_budget tokens must be an integer from 1 to 1000000000000".to_string());
    }
    if !b.cost_valid() {
        errs.push("uses.task_budget cost_microusd must be an integer from 1 to 1000000000000".to_string());
    }
}

use crate::agent_names::valid_agent_profile_name;

/// A `uses.agents` ceiling holds 1 to 64 distinct tool patterns, each shaped like a profile `tools` item. A pattern
/// that matches no registered tool is not an error.
fn agent_ceiling_errors(tools: &[String], errs: &mut Vec<String>) {
    let distinct = tools.iter().collect::<std::collections::BTreeSet<_>>().len();
    if tools.is_empty() || tools.len() > 64 || distinct != tools.len() {
        errs.push("uses.agents tools must hold 1 to 64 distinct tool patterns".to_string());
    }
    if tools.iter().any(|t| !agent_tool_item_ok(t)) {
        errs.push("uses.agents tools names an entry which is not a tool pattern".to_string());
    }
}

/// Spec R15 (tools only, EVERY tool, matching the run-time guard in `K8sJobRunner`): a tool may
/// not declare a credential whose catalog entry's `base_url_envs` sets a name the coordinator
/// reserves on the Job (`RESERVED_DELEGATION_ENVS`). Returns the colliding names (sorted, deduped).
pub fn reserved_env_collisions(credentials: &[String], catalog: &Catalog) -> Vec<String> {
    let mut keys: Vec<String> = credentials
        .iter()
        .filter_map(|id| catalog.entries.iter().find(|e| &e.id == id))
        .flat_map(|e| e.base_url_envs.keys())
        .filter(|k| crate::jobs::RESERVED_DELEGATION_ENVS.contains(&k.as_str()))
        .cloned()
        .collect();
    keys.sort();
    keys.dedup();
    keys
}

/// Spec §4.2 (tools only): when `uses.llm` is true, a declared credential's
/// `base_url_envs` must not set an env var the `kubeclaw-gateway` entry also
/// sets -- `resolve_base_url_envs` folds both into one map, so a collision
/// would silently pick one. Returns the colliding keys (sorted, deduped).
/// No `kubeclaw-gateway` entry at all returns empty: that is a call-time
/// failure (`tool_job_failed`), not a registration error.
pub fn gateway_env_collisions(
    credentials: &[String],
    uses: &Uses,
    catalog: &Catalog,
) -> Vec<String> {
    if !uses.llm {
        return Vec::new();
    }
    let Some(gateway) = catalog.entries.iter().find(|e| e.id == GATEWAY_CATALOG_ID) else {
        return Vec::new();
    };
    let mut keys: Vec<String> = credentials
        .iter()
        .filter_map(|id| catalog.entries.iter().find(|e| &e.id == id))
        .flat_map(|e| e.base_url_envs.keys())
        .filter(|k| gateway.base_url_envs.contains_key(*k))
        .cloned()
        .collect();
    keys.sort();
    keys.dedup();
    keys
}

/// Spec §4.6: shown to the admin when a declaration discloses every group.
pub const IDENTITY_CLAIMS_UNFILTERED_WARNING: &str =
    "identity_claims.groups is unfiltered; principals in many groups may exceed the token budget";

/// Spec §4.5, the semantic half of `identity_claims` validation (the JSON Schema
/// already rejects the shape errors): an empty `groups` object is refused.
pub fn identity_claims_errors(decl: Option<&IdentityClaimsDecl>) -> Vec<String> {
    use kubeclaw_store::registry::GroupsDecl;
    let mut errs = Vec::new();
    if let Some(IdentityClaimsDecl {
        groups: Some(GroupsDecl::Filter(f)),
        ..
    }) = decl
    {
        if f.prefixes.is_none() && f.sources.is_none() {
            errs.push(
                "identity_claims.groups is an object with neither prefixes nor sources; use true for an unfiltered declaration"
                    .to_string(),
            );
        }
    }
    errs
}

/// One filter dimension is wider when it was removed (absent = unrestricted) or
/// gained an element the old set did not have. A dimension ADDED is narrower.
/// Deliberately conservative: a replaced prefix counts as widened.
fn dimension_wider(
    old: &Option<std::collections::BTreeSet<String>>,
    new: &Option<std::collections::BTreeSet<String>>,
) -> bool {
    match (old, new) {
        (None, _) => false,
        (Some(_), None) => true,
        (Some(o), Some(n)) => !n.is_subset(o),
    }
}

fn groups_wider(old: &GroupsForm, new: &GroupsForm) -> bool {
    match (old, new) {
        (_, GroupsForm::None) => false,
        (GroupsForm::None, _) => true,
        (GroupsForm::All, _) => false,
        (GroupsForm::Filtered { .. }, GroupsForm::All) => true,
        (
            GroupsForm::Filtered {
                prefixes: op,
                sources: os,
            },
            GroupsForm::Filtered {
                prefixes: np,
                sources: ns,
            },
        ) => dimension_wider(op, np) || dimension_wider(os, ns),
    }
}

/// Spec §4.6: the claim NAMES `new` discloses that `old` did not (an absent
/// declaration discloses nothing). Empty = not wider = no audit line.
pub fn widened_identity_claims(
    old: Option<&IdentityClaimsDecl>,
    new: Option<&IdentityClaimsDecl>,
) -> Vec<&'static str> {
    let none = IdentityClaimsDecl::default();
    let old = old.unwrap_or(&none);
    let Some(new) = new else {
        return Vec::new();
    };
    let mut added = Vec::new();
    if new.username && !old.username {
        added.push("username");
    }
    if new.email && !old.email {
        added.push("email");
    }
    if groups_wider(&old.groups_form(), &new.groups_form()) {
        added.push("groups");
    }
    added
}

/// Spec §4.4: the turn hooks (pre, reply, then post) for which `new` turns `include_text` on where `old` had it off or absent
/// (a new capability has no `old`). Disclosure only widens; turning it off or leaving it on is not an event.
pub fn widened_include_text(
    old: Option<&std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>>,
    new: &std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>,
) -> Vec<kubeclaw_store::hook_names::HookKind> {
    use kubeclaw_store::hook_config::include_text_for;
    use kubeclaw_store::hook_names::HookKind;
    [
        HookKind::OnTurnPre,
        HookKind::OnTurnReply,
        HookKind::OnTurnPost,
    ]
    .into_iter()
    .filter(|&k| include_text_for(new, k) && !old.is_some_and(|o| include_text_for(o, k)))
    .collect()
}

/// `[OnTurnPost]` when `new` turns `include_metadata` on where `old` had it off or absent (a new capability has no `old`). Disclosure
/// only widens; turning it off or leaving it on is not an event.
pub fn widened_include_metadata(
    old: Option<&std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>>,
    new: &std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>,
) -> Vec<kubeclaw_store::hook_names::HookKind> {
    use kubeclaw_store::hook_config::include_metadata_for;
    use kubeclaw_store::hook_names::HookKind;
    [HookKind::OnTurnPost]
        .into_iter()
        .filter(|&k| {
            include_metadata_for(new, k) && !old.is_some_and(|o| include_metadata_for(o, k))
        })
        .collect()
}

/// Guard hooks: `[OnToolResult]` when `new` turns `include_content` on where `old` had it off or absent (a new capability has no
/// `old`). Disclosure only widens; turning it off or leaving it on is not an event.
pub fn widened_include_content(
    old: Option<&std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>>,
    new: &std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>,
) -> Vec<kubeclaw_store::hook_names::HookKind> {
    use kubeclaw_store::hook_config::include_content_for;
    use kubeclaw_store::hook_names::HookKind;
    [HookKind::OnToolResult]
        .into_iter()
        .filter(|&k| include_content_for(new, k) && !old.is_some_and(|o| include_content_for(o, k)))
        .collect()
}

/// Guard hooks: `[OnTurnReply]` when `new` turns `include_rich` on where `old` had it off or absent (a new capability has no `old`).
/// Disclosure only widens; turning it off or leaving it on is not an event.
pub fn widened_include_rich(
    old: Option<&std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>>,
    new: &std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>,
) -> Vec<kubeclaw_store::hook_names::HookKind> {
    use kubeclaw_store::hook_config::include_rich_for;
    use kubeclaw_store::hook_names::HookKind;
    [HookKind::OnTurnReply]
        .into_iter()
        .filter(|&k| include_rich_for(new, k) && !old.is_some_and(|o| include_rich_for(o, k)))
        .collect()
}

/// True when `new_hooks` declares `kubeclaw.on_tool_call` (either spelling) and `old_hooks` (the stored manifest, if any) did
/// not. Respelling, re-declaring and narrowing are not events: the capability only STARTS receiving tool arguments once.
pub fn newly_declares_on_tool_call(old_hooks: Option<&[String]>, new_hooks: &[String]) -> bool {
    use kubeclaw_store::hook_names::{declared_spelling, HookKind};
    declared_spelling(new_hooks, HookKind::OnToolCall).is_some()
        && !old_hooks.is_some_and(|o| declared_spelling(o, HookKind::OnToolCall).is_some())
}

/// The PUT warning for a capability that newly declares `kubeclaw.on_tool_call` (declaring it is the disclosure opt-in, D13).
pub fn on_tool_call_warnings(name: &str, old_hooks: Option<&[String]>, new_hooks: &[String]) -> Vec<String> {
    if newly_declares_on_tool_call(old_hooks, new_hooks) {
        vec![format!(
            "capability {name} now receives tool arguments: kubeclaw.on_tool_call sees every tool call's validated arguments before the approval prompt"
        )]
    } else {
        Vec::new()
    }
}

/// `[OnAttachment]` when `new` turns `by_handle` on where `old` had it off or absent (a new capability has no `old`). Disclosure only
/// widens (the capability starts receiving large attachments by handle); turning it off or leaving it on is not an event.
pub fn widened_by_handle(
    old: Option<&std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>>,
    new: &std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>,
) -> Vec<kubeclaw_store::hook_names::HookKind> {
    use kubeclaw_store::hook_config::by_handle_for;
    use kubeclaw_store::hook_names::HookKind;
    [HookKind::OnAttachment]
        .into_iter()
        .filter(|&k| by_handle_for(new, k) && !old.is_some_and(|o| by_handle_for(o, k)))
        .collect()
}

/// `[OnAttachment]` when `new` turns `retain` on where `old` had it off or absent (a new capability has no `old`). The write widens
/// (the capability starts having text it derives stored in the database); turning it off or leaving it on is not an event.
pub fn widened_retain(
    old: Option<&std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>>,
    new: &std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>,
) -> Vec<kubeclaw_store::hook_names::HookKind> {
    use kubeclaw_store::hook_config::retain_for;
    use kubeclaw_store::hook_names::HookKind;
    [HookKind::OnAttachment]
        .into_iter()
        .filter(|&k| retain_for(new, k) && !old.is_some_and(|o| retain_for(o, k)))
        .collect()
}

/// `[OnTaskComplete]` when `new` turns `include_result` on where `old` had it off or absent (a new capability has no `old`). Disclosure
/// only widens; turning it off or leaving it on is not an event.
pub fn widened_include_result(
    old: Option<&std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>>,
    new: &std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>,
) -> Vec<kubeclaw_store::hook_names::HookKind> {
    use kubeclaw_store::hook_config::include_result_for;
    use kubeclaw_store::hook_names::HookKind;
    [HookKind::OnTaskComplete]
        .into_iter()
        .filter(|&k| include_result_for(new, k) && !old.is_some_and(|o| include_result_for(o, k)))
        .collect()
}

/// Spec §4.6: non-fatal warnings returned in the put response body.
pub fn identity_claims_warnings(new: Option<&IdentityClaimsDecl>) -> Vec<String> {
    match new.map(IdentityClaimsDecl::groups_form) {
        Some(GroupsForm::All) => vec![IDENTITY_CLAIMS_UNFILTERED_WARNING.to_string()],
        _ => Vec::new(),
    }
}

/// T13(i), first gate: every credential id a tool/capability manifest
/// declares that resolves to a `Destination::Tunnel` OR `Destination::Verify`
/// catalog entry -- checked at registration by both `validate_tool_manifest`
/// and `validate_capability_manifest` (registry_routes.rs). A tool or
/// capability may never hold a tunnel entry or a verify-only entry:
/// T13(ii)'s TYP_TUNNEL requirement and `jobs::credential_ids`'s own
/// second-gate refusal (risk 97 gap-closure) already make both structurally
/// unreachable at connect/dispatch time, but registration is refused here
/// too, so the mismatch is caught at the operator-facing surface rather than
/// only ever surfacing as a silent refusal the first time something tries
/// to use it. Generalised from the original tunnel-only check (same
/// function, widened match arm) rather than duplicated, so this one site
/// stays the single place that classifies "a tool/capability may never hold
/// this destination kind". An id absent from the catalog entirely is
/// `unknown_credential_ids`'s concern, not this one's -- this function only
/// speaks to ids that DO resolve.
pub fn tunnel_or_verify_credential_ids(credentials: &[String], catalog: &Catalog) -> Vec<String> {
    credentials
        .iter()
        .filter(|id| {
            catalog.entries.iter().any(|e| {
                &e.id == *id
                    && matches!(
                        e.destination,
                        Destination::Tunnel { .. } | Destination::Verify { .. }
                    )
            })
        })
        .cloned()
        .collect()
}

/// Returns every hook name in `hooks` that is NOT one of the twenty accepted names (the ten hooks, each as `kubeclaw/on_x` or
/// `kubeclaw.on_x`, see `kubeclaw_store::hook_names`); empty means valid. The manifest JSON Schema's own `hooks[].enum` already
/// rejects an unknown hook; this is belt-and-braces, exercised directly by its own unit test.
pub fn unknown_hooks(hooks: &[String]) -> Vec<String> {
    hooks
        .iter()
        .filter(|h| kubeclaw_store::hook_names::canonical(h).is_none())
        .cloned()
        .collect()
}

/// Hooks declared in both spellings in one manifest (a 400: say which you mean). Returned as the dotted names.
pub fn doubly_declared_hooks(hooks: &[String]) -> Vec<&'static str> {
    kubeclaw_store::hook_names::doubly_declared(hooks)
        .into_iter()
        .map(|k| k.dotted())
        .collect()
}

/// B4, first gate: every `allowed_entries` id a channel manifest declares
/// that is not present in the broker catalog this coordinator loaded at
/// startup. Mirrors `unknown_credential_ids` exactly -- same fail-closed,
/// same "every id in the order given, no dedup" behaviour. Also reused by
/// Task 3's `POST /admin/channel-tokens` mint route for its mint-time
/// freshness re-check against the live catalog (B9).
pub fn unknown_allowed_entries(allowed_entries: &[String], catalog: &Catalog) -> Vec<String> {
    allowed_entries
        .iter()
        .filter(|id| !catalog.entries.iter().any(|e| &e.id == *id))
        .cloned()
        .collect()
}

/// B4, second gate: every `allowed_entries` id that DOES resolve but names
/// the wrong `Destination` kind for `credential_mode` -- a `local` channel
/// naming a non-Tunnel (credentialled) entry, or a `brokered` channel
/// naming a Tunnel entry. An id absent from the catalog entirely is
/// `unknown_allowed_entries`'s concern, not this one's (mirrors
/// `tunnel_or_verify_credential_ids`/`unknown_credential_ids`'s division of
/// labour).
/// An unknown `credential_mode` value fails closed -- every resolving id is
/// reported as mismatched rather than treated as permissive, even though
/// the JSON Schema's own `enum` already prevents `credential_mode` from
/// ever being anything but `"local"`/`"brokered"` by the time this runs.
/// Also reused by Task 3's mint route for its own freshness re-check (B9).
pub fn mode_mismatched_allowed_entries(
    allowed_entries: &[String],
    credential_mode: &str,
    catalog: &Catalog,
) -> Vec<String> {
    allowed_entries
        .iter()
        .filter(|id| {
            catalog.entries.iter().any(|e| {
                if &e.id != *id {
                    return false;
                }
                let is_tunnel = matches!(e.destination, Destination::Tunnel { .. });
                match credential_mode {
                    "local" => !is_tunnel,
                    "brokered" => is_tunnel,
                    _ => true, // unknown credential_mode fails closed: every resolving id is a mismatch
                }
            })
        })
        .cloned()
        .collect()
}

/// An update logs the old and new credential sets ONLY when they
/// differ (order-sensitive -- a manifest's `credentials` is meaningful in
/// the order an operator wrote it, and re-ordering-only is still a real
/// change to what a diff would show). Returns `None` for a `put` that
/// created a fresh row (nothing to diff against) or left the set
/// unchanged.
pub fn credential_diff_for_log(
    old: Option<&[String]>,
    new: &[String],
) -> Option<(Vec<String>, Vec<String>)> {
    let old = old?;
    if old == new {
        return None;
    }
    Some((old.to_vec(), new.to_vec()))
}

/// The old/new pair for a channel manifest's two security-relevant fields,
/// returned by `channel_security_posture_diff_for_log` only when at least
/// one actually changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelSecurityPostureDiff {
    pub old_credential_mode: String,
    pub new_credential_mode: String,
    pub old_verification: String,
    pub new_verification: String,
}

/// A channel PUT that updates an existing row changes `credential_mode`
/// and/or `verification` for every existing `channel_instance` of that type
/// on the very next turn (`kubeclaw_store::registry::ChannelPutOutcome::
/// Updated`'s own doc comment) -- security-relevant enough that a change
/// deserves its own log line, mirroring `credential_diff_for_log`'s "log
/// only when something actually changed" rule for tool/capability
/// credential sets. Returns `None` when both fields are unchanged.
pub fn channel_security_posture_diff_for_log(
    old_credential_mode: &str,
    old_verification: &str,
    new_credential_mode: &str,
    new_verification: &str,
) -> Option<ChannelSecurityPostureDiff> {
    if old_credential_mode == new_credential_mode && old_verification == new_verification {
        return None;
    }
    Some(ChannelSecurityPostureDiff {
        old_credential_mode: old_credential_mode.to_string(),
        new_credential_mode: new_credential_mode.to_string(),
        old_verification: old_verification.to_string(),
        new_verification: new_verification.to_string(),
    })
}

/// S3-T1 (quota administration): `PUT`/`DELETE /admin/quota`'s subject must
/// name exactly one of `user`/`channel_instance` -- neither is a 400
/// ("no subject given"), both is a 400 too ("ambiguous, pick one"), same
/// posture as `mode_mismatched_allowed_entries`'s "fail closed on anything
/// unexpected" above. Returns the message for a 400 response, `None` when
/// exactly one is given.
pub fn quota_subject_error(
    user: Option<&str>,
    channel_instance: Option<&str>,
) -> Option<&'static str> {
    match (user.is_some(), channel_instance.is_some()) {
        (true, true) => {
            Some("subject must name exactly one of \"user\" or \"channel_instance\", not both")
        }
        (false, false) => Some("subject must name exactly one of \"user\" or \"channel_instance\""),
        _ => None,
    }
}

/// S3-T1: `capacity` must be finite and strictly positive -- a zero or
/// negative capacity bucket can never hold a token to consume, which is
/// not what an operator asking for a *quota* meant (that's what deleting
/// the bucket entirely already does, per the admin route's own doc comment
/// on unrestricted-vs-denied). `NaN` fails closed via the `>` comparison
/// itself (`NaN > 0.0` is `false`), but `+Infinity` does NOT (`f64::INFINITY
/// > 0.0` is `true` in IEEE 754) -- a JSON body naming a huge-exponent
/// literal (e.g. `"capacity": 1e400`) deserializes to `f64::INFINITY`
/// without a parse error, and Postgres's `numeric` type happily stores
/// `Infinity`, so without the explicit `.is_finite()` check below an
/// `admin:quota` holder could silently provision an unbounded bucket.
pub fn quota_capacity_error(capacity: f64) -> Option<&'static str> {
    if capacity.is_finite() && capacity > 0.0 {
        None
    } else {
        Some("capacity must be a finite number greater than 0")
    }
}

/// S3-T1: `refill_per_second` must be zero or positive and finite -- a
/// negative rate has no sane token-bucket meaning, and `check_and_consume`'s
/// own `refill`/`retry_after_secs` math (crate::quota) assumes a
/// non-negative, finite rate.
pub fn quota_refill_error(refill_per_second: f64) -> Option<&'static str> {
    if refill_per_second.is_finite() && refill_per_second >= 0.0 {
        None
    } else {
        Some("refill_per_second must be a finite number >= 0")
    }
}

/// S3-T3 (audit read surface): `GET /admin/audit/authz`'s `verdict` filter
/// must be exactly `"allow"` or `"deny"` when given -- these are the only
/// two values `authz_audit.verdict`'s own CHECK constraint ever allows
/// (migration `0004_audit_quota.sql`), so an unrecognized value is a client
/// typo, not a valid third state. Rejecting it here (rather than binding it
/// straight into the `WHERE verdict = $2` filter) keeps a typo like
/// `"alow"` from silently returning zero rows forever instead of an error.
pub fn audit_verdict_error(verdict: Option<&str>) -> Option<&'static str> {
    match verdict {
        None | Some("allow") | Some("deny") => None,
        Some(_) => Some("verdict must be \"allow\" or \"deny\""),
    }
}

pub const BACKGROUND_TIMEOUT_IGNORED_WARNING: &str =
    "timeout_seconds is ignored for background tools (the Job runs for background.deadline_seconds)";

pub fn background_warnings(
    bg: Option<&kubeclaw_store::registry::BackgroundDecl>,
    ceiling: u64,
) -> Vec<String> {
    let Some(bg) = bg else { return Vec::new() };
    let mut warnings = vec![BACKGROUND_TIMEOUT_IGNORED_WARNING.to_string()];
    if u64::from(bg.deadline_seconds) > ceiling {
        warnings.push(format!(
            "background.deadline_seconds {} exceeds the operator ceiling {ceiling}; tasks will run for at most {ceiling} seconds",
            bg.deadline_seconds
        ));
    }
    warnings
}

pub const PARALLEL_SAFE_APPROVAL_WARNING: &str =
    "parallel_safe has no effect while requires_approval is true (approval-gated calls run alone)";
pub const PARALLEL_SAFE_BACKGROUND_WARNING: &str =
    "parallel_safe has no effect for a background tool (its start returns at once and tasks are created in call order)";

/// `parallel_safe` next to `requires_approval` or `background` is stored as submitted but never takes effect: the runtime rule
/// (docs/specs/2026-11-08-v2-parallel-tool-calls.md D5) keeps such a call a barrier. Both warnings can appear, approval first.
pub fn parallel_safe_warnings(m: &kubeclaw_store::registry::ToolManifest) -> Vec<String> {
    let mut warnings = Vec::new();
    if m.parallel_safe && m.requires_approval {
        warnings.push(PARALLEL_SAFE_APPROVAL_WARNING.to_string());
    }
    if m.parallel_safe && m.background.is_some() {
        warnings.push(PARALLEL_SAFE_BACKGROUND_WARNING.to_string());
    }
    warnings
}

/// One warning per `parallel_tools` item that `approval_tools` also gates: `"*"` in `approval_tools` gates every item; a named
/// `approval_tools` item gates the same named item only. An item `"*"` beside specific `approval_tools` items is a normal pattern.
pub fn parallel_tools_warnings(m: &kubeclaw_store::registry::CapabilityManifest) -> Vec<String> {
    m.parallel_tools
        .iter()
        .filter(|p| kubeclaw_store::registry::approval_list_gates(&m.approval_tools, p))
        .map(|p| format!("parallel_tools item {p} is also in approval_tools; gated calls run alone"))
        .collect()
}

/// Admin PUT checks for `tools` (docs/specs/2026-11-09-v2-capability-tools.md section 4): the FIRST problem in the spec's order, or
/// `None`. Wire-shape violations (including duplicate `allow` entries) are the schema's. With an `allow` present, `pins` and
/// `descriptions` may name only listed tools; with no `allow` the three members are orthogonal.
pub fn tools_errors(manifest: &CapabilityManifest) -> Option<String> {
    let policy = manifest.tools.as_ref()?;
    let allow = policy.allow.as_ref()?;
    if let Some(name) = policy.pins.keys().find(|n| !allow.contains(n)) {
        return Some(format!("tools.pins names {name}, which tools.allow does not list"));
    }
    policy
        .descriptions
        .keys()
        .find(|n| !allow.contains(n))
        .map(|name| format!("tools.descriptions names {name}, which tools.allow does not list"))
}

/// Admin PUT check for `tool_timeouts` (docs/specs/2026-12-24-v2-long-running-tools.md section 7): with an `allow` present, the
/// FIRST key (in name order) that `allow` omits is the error; with no `allow` there is nothing to check against.
pub fn tool_timeouts_errors(manifest: &CapabilityManifest) -> Option<String> {
    let allow = manifest.tools.as_ref()?.allow.as_ref()?;
    manifest
        .tool_timeouts
        .keys()
        .find(|n| !allow.contains(n))
        .map(|name| format!("tool_timeouts names {name}, which tools.allow does not list"))
}

/// Warnings for `tool_timeouts`, per name in name order: a value above the operator `ceiling_secs` (stored as submitted, clamped
/// at dispatch) and a name the stored `surface` does not contain (none when the surface is absent or partial, as
/// `tools_surface_warnings`); then, once, the upstream-routed note when any timeout is declared.
pub fn tool_timeouts_warnings(
    manifest: &CapabilityManifest,
    ceiling_secs: u64,
    surface: Option<&crate::capability::tool_policy::ToolSurface>,
) -> Vec<String> {
    let mut out = Vec::new();
    let known_surface = surface.filter(|s| !s.partial);
    for (name, value) in &manifest.tool_timeouts {
        if u64::from(*value) > ceiling_secs {
            out.push(format!(
                "tool_timeouts.{name} is {value} s, above the operator ceiling {ceiling_secs} s; calls are limited to {ceiling_secs} s"
            ));
        }
        if known_surface.is_some_and(|s| !s.contains(name)) {
            out.push(format!("tool_timeouts.{name} names a tool the last listing does not contain"));
        }
    }
    if manifest.upstream.is_some() && !manifest.tool_timeouts.is_empty() {
        out.push(
            "tool_timeouts on an upstream capability: the broker cuts a call that sends no data for 60 s; send progress notifications at least that often"
                .to_string(),
        );
    }
    out
}

/// Always-on warnings (no surface needed): an `approval_tools` or `parallel_tools` item that `allow` excludes can never apply.
pub fn tools_allow_warnings(manifest: &CapabilityManifest) -> Vec<String> {
    let Some(allow) = manifest.tools.as_ref().and_then(|p| p.allow.as_ref()) else { return Vec::new() };
    let excluded = |items: &[String], field: &str| -> Vec<String> {
        items
            .iter()
            .filter(|i| i.as_str() != "*" && !allow.contains(i))
            .map(|i| format!("{field} item {i} names a tool that tools.allow excludes"))
            .collect()
    };
    let mut out = excluded(&manifest.approval_tools, "approval_tools");
    out.extend(excluded(&manifest.parallel_tools, "parallel_tools"));
    out
}

/// Warnings computed against the surface stored BEFORE the put; none when the surface is absent or `partial` (a partial listing
/// cannot prove a tool is missing). An entry of any status (a dropped one included) counts as contained.
pub fn tools_surface_warnings(
    policy: Option<&kubeclaw_store::registry::ToolPolicy>,
    surface: Option<&crate::capability::tool_policy::ToolSurface>,
) -> Vec<String> {
    let (Some(policy), Some(surface)) = (policy, surface) else { return Vec::new() };
    if surface.partial {
        return Vec::new();
    }
    let mut out = Vec::new();
    for name in policy.allow.iter().flatten().filter(|n| !surface.contains(n)) {
        out.push(format!("tools.allow names {name}, which the last listing does not contain"));
    }
    for (name, pin) in &policy.pins {
        if !surface.contains(name) {
            out.push(format!("tools.pins.{name} names a tool the last listing does not contain"));
        } else if let Some(entry) = surface.primary(name) {
            if &entry.sha256 != pin {
                out.push(format!("tools.pins.{name} does not match the last listing ({})", entry.sha256));
            }
        }
    }
    for name in policy.descriptions.keys().filter(|n| !surface.contains(n)) {
        out.push(format!("tools.descriptions.{name} names a tool the last listing does not contain"));
    }
    out
}

/// `scratch_mib` above the operator ceiling is stored as submitted and clamped at dispatch.
pub fn scratch_warnings(scratch_mib: Option<u32>, ceiling: u32) -> Vec<String> {
    match scratch_mib {
        Some(n) if n > ceiling => vec![format!(
            "scratch_mib {n} exceeds the operator ceiling {ceiling}; the tool will get {ceiling} MiB"
        )],
        _ => Vec::new(),
    }
}

pub const SHM_NO_MEMORY_LIMIT_WARNING: &str =
    "shm_mib is set but resources.limits.memory is not; /dev/shm pages count against the pod's memory and are bounded only by the node";

/// `shm_mib` above the operator ceiling is stored as submitted and clamped at dispatch; `shm_mib` with no
/// `resources.limits.memory` is bounded only by the node (docs/specs/2026-10-27-v2-tool-pod-small.md M7).
/// A presence check on `/limits/memory` (absent or null), with no quantity parsing: `resources` is free-form.
pub fn shm_warnings(shm_mib: Option<u32>, resources: &serde_json::Value, ceiling: u32) -> Vec<String> {
    let Some(n) = shm_mib else { return Vec::new() };
    let mut warnings = Vec::new();
    if n > ceiling {
        warnings.push(format!("shm_mib {n} exceeds the operator ceiling {ceiling}; the tool will get {ceiling} MiB"));
    }
    if matches!(resources.pointer("/limits/memory"), None | Some(serde_json::Value::Null)) {
        warnings.push(SHM_NO_MEMORY_LIMIT_WARNING.to_string());
    }
    warnings
}

/// P10: `PUT /admin/registry/tools/:name` for a name the operator's egress profiles bind, but with a different
/// image, is stored as submitted and warned: calls would fail the P9 image check. The bound image equal = no warning. A tool that
/// declares `network: "profile"` and that no binding names is stored and warned too: its calls are refused until one does.
pub fn egress_profile_warnings(
    tool: &str,
    image: &str,
    network: Option<kubeclaw_store::registry::ToolNetwork>,
    profiles: &crate::egress::EgressProfiles,
) -> Vec<String> {
    match profiles.binding_for(tool) {
        None if network == Some(kubeclaw_store::registry::ToolNetwork::Profile) => vec![format!(
            "network is profile but no egress profile binds tool '{tool}'; calls will be refused until one does"
        )],
        Some((p, b)) if !b.binds(image) => vec![format!(
            "tool '{tool}' is bound to egress profile '{}' with {}; this registration's image differs, so \
             calls fail with an image-mismatch error until the registration matches the operator's binding (or the \
             operator updates the profiles file; a running coordinator picks it up within about a minute)",
            p.name,
            b.describe()
        )],
        _ => Vec::new(),
    }
}

/// G6a (spec §5): the endpoint rules, evaluated on PUT only (a stored manifest is never re-validated at load, R216).
/// An unparsable URL yields `endpoint is not a valid URL` and nothing else. Otherwise a scheme other than http or https
/// is reported (every put, SD5). Without a `workload` that is all. With one, userinfo is refused, as is an IP literal
/// or a missing host, and the host must be exactly `<service>.<workload.namespace>.svc.cluster.local`, compared
/// label-wise (a suffix match is spoofable and the coordinator's `dnsConfig` has no search domains, so a short name
/// never resolves). Port, path and query are not constrained.
pub fn endpoint_errors(endpoint: &str, workload: Option<&WorkloadDecl>) -> Vec<String> {
    let Ok(url) = reqwest::Url::parse(endpoint) else {
        return vec!["endpoint is not a valid URL".to_string()];
    };
    let mut errs = Vec::new();
    if !matches!(url.scheme(), "http" | "https") {
        errs.push("endpoint scheme must be http or https".to_string());
    }
    let Some(w) = workload else {
        return errs;
    };
    if !url.username().is_empty() || url.password().is_some() {
        errs.push("endpoint must not contain userinfo".to_string());
    }
    // `domain()` is None for an IP literal and for a URL with no host.
    let Some(host) = url.domain() else {
        errs.push("endpoint host must be the service's DNS name, not an IP address".to_string());
        return errs;
    };
    let host_ok = kubeclaw_broker::cluster_local_service_parts(host)
        .is_some_and(|(_service, namespace)| namespace == w.namespace);
    if !host_ok {
        errs.push(format!(
            "endpoint host must be exactly <service>.{}.svc.cluster.local",
            w.namespace
        ));
    }
    errs
}

/// #133: a capability name is joined to a tool name as `<name>__<tool>` (at most 64 characters), so a name may not contain
/// `__`, start or end with `_`, or exceed 61 characters (leaving room for `__` and a one-character tool name). Checked on PUT
/// only; stored manifests are never re-validated. The charset itself is the schema's job.
pub fn capability_name_errors(name: &str) -> Vec<String> {
    let mut errs = Vec::new();
    if name.contains("__") {
        errs.push("capability name must not contain \"__\" (it separates the name from the tool name)".to_string());
    }
    if name.starts_with('_') || name.ends_with('_') {
        errs.push("capability name must not start or end with \"_\"".to_string());
    }
    if name.len() > MAX_CAPABILITY_NAME_LEN {
        errs.push(format!(
            "capability name must be at most {MAX_CAPABILITY_NAME_LEN} characters so \"<name>__<tool>\" fits 64"
        ));
    }
    errs
}

/// 64 (model tool-name limit) - 2 (`__`) - 1 (a one-character tool name).
const MAX_CAPABILITY_NAME_LEN: usize = 61;

/// #136: the identity and delegation tokens cross the network to a plain `http` endpoint unencrypted. Accepted (in-cluster
/// plaintext is the documented default), but the put response says so. An unparsable URL is `endpoint_errors`' business.
pub fn endpoint_warnings(endpoint: &str) -> Vec<String> {
    match reqwest::Url::parse(endpoint) {
        Ok(url) if url.scheme() == "http" => vec![
            "endpoint uses plain http; the identity and delegation tokens travel unencrypted (use https, or a service mesh, unless the endpoint is in-cluster)".to_string(),
        ],
        _ => Vec::new(),
    }
}

/// The kind word in "is a <kind> entry" for the refusal of a non-`Host` catalog entry.
fn destination_kind(d: &Destination) -> &'static str {
    match d {
        Destination::Host { .. } => "host",
        Destination::Range { .. } => "range",
        Destination::Tunnel { .. } => "tunnel",
        Destination::Verify { .. } => "verify",
        Destination::Public { .. } => "public",
        Destination::Tcp { .. } => "tcp",
    }
}

/// Admin PUT checks for `upstream` (docs/specs/2026-11-09-v2-capability-upstream.md section 4): the FIRST problem, in the spec's
/// order, or `None`. `None` also when the manifest declares no `upstream`. The endpoint must name exactly the catalog Host entry's
/// scheme, host and port (port defaulting by scheme), so the broker route `<entry>/<endpoint path>` reaches the server the
/// endpoint names and the stamped credential can only go where the operator pointed it.
pub fn upstream_errors(manifest: &CapabilityManifest, catalog: &Catalog) -> Option<String> {
    let up = manifest.upstream.as_ref()?;
    let id = &up.credential;
    let Some(entry) = catalog.entries.iter().find(|e| &e.id == id) else {
        return Some(format!("upstream credential {id} is not in the broker catalog"));
    };
    let Destination::Host { host, port } = &entry.destination else {
        return Some(format!(
            "upstream credential {id} is a {} entry; upstream needs a host entry",
            destination_kind(&entry.destination)
        ));
    };
    let Ok(url) = reqwest::Url::parse(&manifest.endpoint) else {
        return Some("endpoint is not a valid URL".to_string());
    };
    let (e_scheme, e_host, e_port) = (
        url.scheme(),
        url.host_str().unwrap_or(""),
        url.port_or_known_default().unwrap_or(0),
    );
    let entry_scheme = entry.scheme.to_string();
    if e_scheme != entry_scheme || !e_host.eq_ignore_ascii_case(host) || e_port != *port {
        return Some(format!(
            "endpoint {e_scheme}://{e_host}:{e_port} does not match upstream credential {id} ({entry_scheme}://{host}:{port})"
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Some("endpoint must not contain userinfo".to_string());
    }
    if url.fragment().is_some() {
        return Some("endpoint must not contain a fragment".to_string());
    }
    let companions: [(&str, bool); 6] = [
        ("hooks", !manifest.hooks.is_empty()),
        ("user_credentials", !manifest.user_credentials.is_empty()),
        ("credentials", !manifest.credentials.is_empty()),
        ("uses", !manifest.uses.is_empty()),
        ("identity_claims", manifest.identity_claims.is_some()),
        ("workload", manifest.workload.is_some()),
    ];
    companions
        .iter()
        .find(|(_, present)| *present)
        .map(|(field, _)| format!("upstream cannot be combined with {field}"))
}

fn is_dns_label_name(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 63
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        && b[0] != b'-'
        && b[b.len() - 1] != b'-'
}

/// A host the coordinator reaches as an in-cluster Service: `<svc>.<ns>.svc.cluster.local`, `<svc>.<ns>.svc`, `<svc>.<ns>` or one DNS label.
fn is_cluster_service_name(host: &str) -> bool {
    let labels: Vec<&str> = host.split('.').collect();
    match labels.as_slice() {
        [one] => is_dns_label_name(one),
        [a, b] => is_dns_label_name(a) && is_dns_label_name(b),
        [a, b, "svc"] => is_dns_label_name(a) && is_dns_label_name(b),
        _ => kubeclaw_broker::cluster_local_service_parts(host).is_some(),
    }
}

/// The warning for a capability with neither `workload` nor `upstream` whose endpoint host is not a cluster service name or is an
/// IP literal: the coordinator sends it the KubeClaw identity token. A warning, not a refusal (existing deployments). An
/// unparsable URL is `endpoint_errors`' business.
pub fn external_endpoint_warnings(
    endpoint: &str,
    workload: Option<&WorkloadDecl>,
    upstream: Option<&Upstream>,
) -> Vec<String> {
    if workload.is_some() || upstream.is_some() {
        return Vec::new();
    }
    let Ok(url) = reqwest::Url::parse(endpoint) else {
        return Vec::new();
    };
    let Some(host) = url.host_str() else {
        return Vec::new();
    };
    // `domain()` is None for an IP literal (IPv4 or bracketed IPv6), which is never a cluster service name.
    let cluster = url.domain().is_some_and(is_cluster_service_name);
    if cluster {
        return Vec::new();
    }
    vec![format!(
        "endpoint host {host} is not a cluster service name: the KubeClaw identity token for this capability is sent to it; register an external server with upstream"
    )]
}

/// G6a SD8: a put never re-enables a principal; a `disabled` one (e.g. retired by an earlier capability delete) is
/// reported in the put response so the operator knows the capability cannot exchange yet.
pub fn workload_warnings(capability: &str, principal_status: Option<&str>) -> Vec<String> {
    match principal_status {
        Some("active") | None => Vec::new(),
        Some("disabled") => vec![format!(
            "service principal svc:{capability} is disabled; run `kubeclaw-admin user enable svc:{capability}` before the capability can exchange"
        )],
        // Only `disabled` exists today; never claim it (or prescribe `user enable`) for a status this code does not know.
        Some(other) => vec![format!(
            "service principal svc:{capability} has status {other:?}, not active; the capability cannot exchange until it is active"
        )],
    }
}

/// G6b SD11: one message per declared credential id (sorted, deduped, at most `CREDENTIAL_CAP`) that the service
/// principal does not hold `invoke credential:<id>` for. Informational only: a manifest confers nothing, the role and
/// binding routes do (spec §10, decision 1).
pub fn ungranted_credential_warnings(
    capability: &str,
    declared: &[String],
    grants: &PermissionSet,
) -> Vec<String> {
    let mut ids: Vec<&str> = declared.iter().map(String::as_str).collect();
    ids.sort_unstable();
    ids.dedup();
    ids.into_iter()
        .take(CREDENTIAL_CAP)
        .filter(|id| !grants.allows(Verb::Invoke, &format!("credential:{id}")))
        .map(|id| {
            format!("credential {id:?} is declared but svc:{capability} holds no credential:{id} grant; the capability gets no broker token for it until an operator binds a role granting it")
        })
        .collect()
}

/// R1 (docs/specs/2026-12-02-v2-runtime-safety.md section 5): one warning per declared credential id that is one of the coordinator's
/// own model credentials (`llm_ids`: the `anthropic` catalog entry and the configured gateway upstream ids), sorted and deduped.
/// A call a tool or capability makes through such a credential is not metered. Advisory: the registration is stored either way.
/// Each match also logs one INFO audit line (`kind` is `tool` or `capability`).
pub fn llm_credential_warnings(kind: &str, name: &str, declared: &[String], llm_ids: &[String]) -> Vec<String> {
    let mut ids: Vec<&str> = declared.iter().map(String::as_str).filter(|d| llm_ids.iter().any(|l| l == d)).collect();
    ids.sort_unstable();
    ids.dedup();
    ids.into_iter()
        .map(|id| {
            tracing::info!(kind, name = %name, credential = %id, "manifest declares the coordinator's model credential");
            format!(
                "credential {id} is the coordinator's model credential: calls made through it bypass usage accounting and budgets; use uses.llm and the workload gateway instead"
            )
        })
        .collect()
}

/// `user_credentials` semantic validation (the schema only checks the shape): each name must be a valid service name and
/// the DISTINCT names may not exceed `MAX_SVC_DESCRIPTORS` (one broker token carries them all). Repeats are deduplicated at
/// resolve time and do not count. Names are NOT looked up: a template may be created after the capability.
pub fn user_credentials_errors(names: &[String]) -> Vec<String> {
    use crate::secrets::service_spec::valid_service_name;
    let mut errs = Vec::new();
    let distinct: std::collections::BTreeSet<&str> = names.iter().map(String::as_str).collect();
    let max = kubeclaw_broker::MAX_SVC_DESCRIPTORS;
    if distinct.len() > max {
        errs.push(format!(
            "user_credentials names {} distinct services; at most {max} are allowed",
            distinct.len()
        ));
    }
    for name in &distinct {
        if !valid_service_name(name) {
            errs.push("a user_credentials entry is not a valid service name (^[a-z0-9][a-z0-9-]{0,62}$)".to_string());
        }
    }
    errs
}

/// `hook_config` semantic validation (the schema checks the shape and the 1..=120 / 1..=16 bounds; forgejo #122 #123): every key
/// must canonicalise to a hook the manifest declares and no two keys may canonicalise to the same hook; `budget_secs` only on the
/// five turn-path hooks (pre, post, attachment, tool_result, reply) and `on_task_complete`; `include_result` only on
/// `on_task_complete`; `on_error` (open|closed) only on `on_turn_pre`,
/// `on_turn_reply` and `on_tool_result`; `include_content` only on `on_tool_result`; `include_metadata` only on `on_turn_post`; `include_rich` only on `on_turn_reply`; `by_handle` only on
/// `on_attachment`; `retain` only on `on_attachment`; `mime` only on `on_attachment`, each entry `type/*` or `type/subtype` (lowercase, no whitespace, no
/// parameters, not `*/*`); `scope` (`granted`|`all`|`own_runs`) only on the four guard hooks (`on_turn_pre`, `on_turn_reply`, `on_tool_result`,
/// `on_tool_call`), `own_runs` only on `on_tool_call` and `on_tool_result`. Duplicate MIME entries are accepted (see `dedupe_hook_mime`).
pub fn hook_config_errors(
    hooks: &[String],
    config: &std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>,
) -> Vec<String> {
    use kubeclaw_store::hook_config::{
        mime_entry_error, MAX_BUDGET_SECS, MAX_MIME_ENTRIES, MIN_BUDGET_SECS,
    };
    use kubeclaw_store::hook_names::{canonical, declared_spelling, HookKind};
    let mut errs = Vec::new();
    let mut seen: Vec<HookKind> = Vec::new();
    for (key, c) in config {
        let Some(kind) = canonical(key) else {
            errs.push("a hook_config key is not a hook name".to_string());
            continue;
        };
        if seen.contains(&kind) {
            errs.push(format!(
                "hook_config configures {} twice (once per spelling); configure each hook once",
                kind.dotted()
            ));
            continue;
        }
        seen.push(kind);
        if declared_spelling(hooks, kind).is_none() {
            errs.push(format!(
                "hook_config configures {}, which `hooks` does not declare",
                kind.dotted()
            ));
        }
        // `budget_secs` is allowed on the five turn hooks and on `on_task_complete`; the lifecycle hooks have no budget.
        let budgeted = matches!(
            kind,
            HookKind::OnTurnPre
                | HookKind::OnTurnPost
                | HookKind::OnAttachment
                | HookKind::OnToolResult
                | HookKind::OnTurnReply
                | HookKind::OnTaskComplete
                | HookKind::OnToolCall
        );
        if let Some(b) = c.budget_secs {
            if !budgeted {
                errs.push(format!(
                    "hook_config budget_secs is only allowed on the turn hooks and {}, not {}",
                    HookKind::OnTaskComplete.dotted(),
                    kind.dotted()
                ));
            } else if !(MIN_BUDGET_SECS..=MAX_BUDGET_SECS).contains(&b) {
                errs.push(format!(
                    "hook_config budget_secs for {} must be {MIN_BUDGET_SECS}..={MAX_BUDGET_SECS}",
                    kind.dotted()
                ));
            }
        }
        if c.include_text.is_some()
            && !matches!(
                kind,
                HookKind::OnTurnPre | HookKind::OnTurnReply | HookKind::OnTurnPost
            )
        {
            errs.push(format!(
                "hook_config include_text is only allowed on {}, {} and {}, not {}",
                HookKind::OnTurnPre.dotted(),
                HookKind::OnTurnReply.dotted(),
                HookKind::OnTurnPost.dotted(),
                kind.dotted()
            ));
        }
        if c.on_error.is_some() {
            if !matches!(
                kind,
                HookKind::OnTurnPre
                    | HookKind::OnTurnReply
                    | HookKind::OnToolResult
                    | HookKind::OnToolCall
            ) {
                errs.push(format!(
                    "hook_config on_error is only allowed on {}, {}, {} and {}, not {}",
                    HookKind::OnTurnPre.dotted(),
                    HookKind::OnTurnReply.dotted(),
                    HookKind::OnToolResult.dotted(),
                    HookKind::OnToolCall.dotted(),
                    kind.dotted()
                ));
            } else if !matches!(c.on_error.as_deref(), Some("open" | "closed")) {
                errs.push("hook_config on_error must be \"open\" or \"closed\"".to_string());
            }
        }
        if let Some(scope) = &c.scope {
            if !kind.is_guard() {
                errs.push(format!(
                    "hook_config scope is only allowed on {}, {}, {} and {}, not {}",
                    HookKind::OnTurnPre.dotted(),
                    HookKind::OnTurnReply.dotted(),
                    HookKind::OnToolResult.dotted(),
                    HookKind::OnToolCall.dotted(),
                    kind.dotted()
                ));
            } else if scope == "own_runs" && !matches!(kind, HookKind::OnToolCall | HookKind::OnToolResult) {
                errs.push(format!(
                    "hook_config scope own_runs is only allowed on {} and {}, not {}",
                    HookKind::OnToolCall.dotted(),
                    HookKind::OnToolResult.dotted(),
                    kind.dotted()
                ));
            } else if !matches!(scope.as_str(), "granted" | "all" | "own_runs") {
                errs.push("hook_config scope must be \"granted\", \"all\" or \"own_runs\"".to_string());
            }
        }
        if c.include_metadata.is_some() && kind != HookKind::OnTurnPost {
            errs.push(format!(
                "hook_config include_metadata is only allowed on {}, not {}",
                HookKind::OnTurnPost.dotted(),
                kind.dotted()
            ));
        }
        if c.include_content.is_some() && kind != HookKind::OnToolResult {
            errs.push(format!(
                "hook_config include_content is only allowed on {}, not {}",
                HookKind::OnToolResult.dotted(),
                kind.dotted()
            ));
        }
        if c.include_rich.is_some() && kind != HookKind::OnTurnReply {
            errs.push(format!(
                "hook_config include_rich is only allowed on {}, not {}",
                HookKind::OnTurnReply.dotted(),
                kind.dotted()
            ));
        }
        if c.include_result.is_some() && kind != HookKind::OnTaskComplete {
            errs.push(format!(
                "hook_config include_result is only allowed on {}, not {}",
                HookKind::OnTaskComplete.dotted(),
                kind.dotted()
            ));
        }
        if c.by_handle.is_some() && kind != HookKind::OnAttachment {
            errs.push(format!(
                "hook_config by_handle is only allowed on {}, not {}",
                HookKind::OnAttachment.dotted(),
                kind.dotted()
            ));
        }
        if c.retain.is_some() && kind != HookKind::OnAttachment {
            errs.push(format!(
                "hook_config retain is only allowed on {}, not {}",
                HookKind::OnAttachment.dotted(),
                kind.dotted()
            ));
        }
        if let Some(mime) = &c.mime {
            if kind != HookKind::OnAttachment {
                errs.push(format!(
                    "hook_config mime is only allowed on {}, not {}",
                    HookKind::OnAttachment.dotted(),
                    kind.dotted()
                ));
            } else if mime.is_empty() || mime.len() > MAX_MIME_ENTRIES {
                errs.push(format!(
                    "hook_config mime must list 1..={MAX_MIME_ENTRIES} entries (omit it for images and audio only; list `application/*`, `text/*` or exact types to receive documents)"
                ));
            } else {
                for e in mime {
                    if let Some(why) = mime_entry_error(e) {
                        errs.push(format!("a hook_config mime entry {why}"));
                    }
                }
            }
        }
    }
    errs
}

/// Drops repeated `mime` entries (first occurrence wins) so what is stored and returned by GET is already deduplicated.
pub fn dedupe_hook_mime(
    config: &mut std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>,
) {
    for c in config.values_mut() {
        if let Some(m) = &mut c.mime {
            let mut seen = std::collections::HashSet::new();
            m.retain(|e| seen.insert(e.clone()));
        }
    }
}

/// D6 (docs/specs/2026-10-30-v2-mandatory-hook-coverage.md): a manifest that declares `user_credentials` together with ANY effective
/// `all` guard hook is refused (400 `mandatory_guard_user_credentials`, field `user_credentials`): a mandatory guard never receives
/// user credentials. Returns the message.
pub fn mandatory_user_credentials_conflict(
    name: &str,
    hooks: &[String],
    config: &std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>,
    user_credentials: &[String],
) -> Option<String> {
    (!user_credentials.is_empty() && !kubeclaw_store::hook_config::mandatory_guard_hooks(hooks, config).is_empty()).then(|| {
        format!(
            "capability {name} declares user_credentials and a mandatory (scope all) guard hook; a mandatory guard never receives user credentials"
        )
    })
}

/// The PUT warnings for a manifest with effective `all` guard hooks (dotted names; emitted on every PUT, they describe a standing
/// condition and never block): the coverage line per hook, the identity-claims disclosure line when `identity_claims` declares
/// anything, and the service-principal line when `uses` is non-empty.
pub fn mandatory_scope_warnings(
    name: &str,
    hooks: &[String],
    config: &std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>,
    identity_claims: Option<&kubeclaw_store::registry::IdentityClaimsDecl>,
    uses: &kubeclaw_store::registry::Uses,
) -> Vec<String> {
    let mut out = Vec::new();
    for hook in kubeclaw_store::hook_config::mandatory_guard_hooks(hooks, config) {
        let hook = hook.dotted();
        out.push(format!(
            "hook {hook} is mandatory for all principals, including anonymous and unverified-channel senders"
        ));
        if identity_claims.is_some_and(|d| d.reads_principal_attributes()) {
            out.push(format!(
                "identity_claims disclose the declared username/email/groups of all principals on verified channels to capability {name} (hook {hook} has scope all)"
            ));
        }
        if !uses.is_empty() {
            out.push(format!(
                "hook {hook} is mandatory and capability {name} declares uses: its own gateway calls run as svc:{name}, which must exist and be active or the guard fails per its on_error"
            ));
        }
    }
    out
}

/// The PUT warning for a reply guard whose attachments-and-links review is not switched on (docs/specs/2026-11-10-v2-reply-guard-rich.md
/// section 3): emitted on every PUT of a manifest that declares `kubeclaw.on_turn_reply` without `include_rich: true`.
pub const REPLY_RICH_UNREVIEWED_WARNING: &str =
    "on_turn_reply without include_rich: attachments and links in replies are delivered without this guard's review";
/// The same, for a mandatory (`scope: "all"`) reply guard.
pub const REPLY_RICH_MANDATORY_UNREVIEWED_WARNING: &str =
    "mandatory on_turn_reply without include_rich: attachments and links in replies bypass this mandatory review";

/// Zero or one warning: see [`REPLY_RICH_UNREVIEWED_WARNING`]. A standing condition, so an identical re-put repeats it.
pub fn reply_rich_warnings(
    hooks: &[String],
    config: &std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>,
) -> Vec<String> {
    use kubeclaw_store::hook_config::{include_rich_for, scope_for, HookScope};
    use kubeclaw_store::hook_names::{declared_spelling, HookKind};
    if declared_spelling(hooks, HookKind::OnTurnReply).is_none() || include_rich_for(config, HookKind::OnTurnReply) {
        return Vec::new();
    }
    let text = if scope_for(config, HookKind::OnTurnReply) == HookScope::All {
        REPLY_RICH_MANDATORY_UNREVIEWED_WARNING
    } else {
        REPLY_RICH_UNREVIEWED_WARNING
    };
    vec![text.to_string()]
}

/// The hooks a PUT newly makes mandatory (effective `all` now, not before): the `admin registry hook scope all set` log events.
/// `old` is the stored manifest's `(hooks, hook_config)`, if any. Respelling, an identical re-put and narrowing are not events.
pub fn newly_mandatory_hooks(
    old: Option<(&[String], &std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>)>,
    new_hooks: &[String],
    new_config: &std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>,
) -> Vec<kubeclaw_store::hook_names::HookKind> {
    use kubeclaw_store::hook_config::mandatory_guard_hooks;
    let before = old.map(|(h, c)| mandatory_guard_hooks(h, c)).unwrap_or_default();
    mandatory_guard_hooks(new_hooks, new_config).into_iter().filter(|k| !before.contains(k)).collect()
}

/// The operator limits an agent profile is checked against: the coordinator's configured model and output-token ceiling
/// (`KUBECLAW_MODEL`, `KUBECLAW_MAX_OUTPUT_TOKENS`) and the allowed models (`KUBECLAW_GATEWAY_ALLOWED_MODELS` plus the routed models of
/// `KUBECLAW_MODEL_ROUTES`, `CoordinatorConfig::profile_allowed_models`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentLimits {
    pub coordinator_model: String,
    pub allowed_models: Vec<String>,
    pub max_output_tokens: u32,
    /// The parsed deployment thinking budget (`KUBECLAW_THINKING_BUDGET_TOKENS`); `None` = thinking off.
    pub thinking_budget_tokens: Option<u32>,
    /// `KUBECLAW_AGENT_MAX_ITERATIONS` (`1..=100`): the ceiling of a profile's `max_iterations`.
    pub max_iterations: u32,
}

impl AgentLimits {
    /// For test fixtures only (not compiled into a shipped binary). Placeholder values for `AdminState::new` (tests): model `coordinator-model`, no extra allowed models, 4096 tokens.
    #[cfg(any(test, feature = "test-fakes"))]
    pub fn default_for_tests() -> Self {
        Self { coordinator_model: "coordinator-model".to_string(), allowed_models: Vec::new(), max_output_tokens: 4096, thinking_budget_tokens: None, max_iterations: 25 }
    }
}

/// The put-time warning for a profile that inherits a deployment thinking budget its output limit cannot hold.
pub const INHERITED_THINKING_WARNING: &str =
    "this profile inherits a thinking budget that does not fit its max_output_tokens; its runs will not think";

/// A profile's effective output limit from its validated `max_output_tokens` (a positive integer or absent): that value min the deployment
/// limit, else the deployment limit. For valid input this equals the run's rule (`max_output_tokens.map_or(deployment, |n| n.min(deployment))`);
/// an invalid value (reported on its own field) falls back to the deployment limit. The one helper behind validation and the put-time warning.
fn effective_max_output_tokens(own: Option<i64>, deployment: u32) -> u32 {
    own.and_then(|n| u32::try_from(n).ok()).filter(|n| *n >= 1).map_or(deployment, |n| n.min(deployment))
}

/// Put-time warning: the profile inherits (`thinking_budget_tokens` null), the deployment budget is set, and it is not below the
/// profile's effective max output tokens (so its runs will not think). `max_output_tokens` is the profile's stored value.
pub fn agent_profile_thinking_warnings(thinking_budget_tokens: Option<i32>, max_output_tokens: Option<i32>, limits: &AgentLimits) -> Vec<String> {
    let effective = effective_max_output_tokens(max_output_tokens.map(i64::from), limits.max_output_tokens);
    match (thinking_budget_tokens, limits.thinking_budget_tokens) {
        (None, Some(b)) if b >= effective => vec![INHERITED_THINKING_WARNING.to_string()],
        _ => Vec::new(),
    }
}

pub(crate) const AGENT_PROFILE_FIELDS: &[&str] = &[
    "name",
    "description",
    "system_prompt",
    "model",
    "tools",
    "max_iterations",
    "max_output_tokens",
    "timeout_secs",
    "default_deadline_secs",
    "modes",
    "thinking_budget_tokens",
];

/// Spec section 4.2: every field rule of an agent profile PUT body, as `(field, message)` pairs (empty = valid).
/// `description`, `system_prompt` and `tools` are required. The numeric fields, `model` and `modes` are optional (the
/// defaults are applied by the route); present-but-wrong-typed values are errors, never silently defaulted. The
/// description rules mirror the table CHECK (no U+0000-1F, U+007F-9F, U+2028/2029; not blank) so a client gets a
/// field-named 400, never a database error. A `name` in the body must equal the URL name (`url_name`), which is checked
/// with the capability-name rules plus the charset.
pub fn agent_profile_errors(url_name: &str, body: &serde_json::Value, limits: &AgentLimits) -> Vec<(&'static str, String)> {
    use serde_json::Value;
    let mut errs: Vec<(&'static str, String)> = Vec::new();
    let Some(obj) = body.as_object() else {
        errs.push(("body", "the body must be a JSON object".to_string()));
        return errs;
    };
    for key in obj.keys() {
        if !AGENT_PROFILE_FIELDS.contains(&key.as_str()) {
            errs.push(("body", "the body has a field this route does not take".to_string()));
        }
    }

    let mut name_errs = capability_name_errors(url_name);
    if url_name.is_empty() || !url_name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_') {
        name_errs.push("agent profile name must be lower-case letters, digits and single underscores".to_string());
    }
    if !name_errs.is_empty() {
        errs.push(("name", name_errs.join("; ")));
    }
    if let Some(n) = obj.get("name") {
        if n.as_str() != Some(url_name) {
            errs.push(("name", "the body name does not match the URL name".to_string()));
        }
    }

    match obj.get("description") {
        Some(Value::String(d)) => {
            let n = d.chars().count();
            if !(1..=300).contains(&n) {
                errs.push(("description", "description must be 1 to 300 characters".to_string()));
            } else if d.trim().is_empty() {
                errs.push(("description", "description must not be blank".to_string()));
            } else if d
                .chars()
                .any(|c| matches!(c, '\u{0}'..='\u{1f}' | '\u{7f}'..='\u{9f}' | '\u{2028}' | '\u{2029}'))
            {
                errs.push(("description", "description must not contain control characters".to_string()));
            }
        }
        _ => errs.push(("description", "description is required and must be a string".to_string())),
    }

    match obj.get("system_prompt") {
        Some(Value::String(p)) => {
            if !(1..=32000).contains(&p.chars().count()) {
                errs.push(("system_prompt", "system_prompt must be 1 to 32000 characters".to_string()));
            } else if p.contains('\0') {
                errs.push(("system_prompt", "system_prompt must not contain NUL".to_string()));
            }
        }
        _ => errs.push(("system_prompt", "system_prompt is required and must be a string".to_string())),
    }

    match obj.get("model") {
        None | Some(Value::Null) => {}
        Some(Value::String(m)) => {
            if *m != limits.coordinator_model && !limits.allowed_models.contains(m) {
                errs.push((
                    "model",
                    "model is neither the coordinator model, nor in KUBECLAW_GATEWAY_ALLOWED_MODELS, nor routed in KUBECLAW_MODEL_ROUTES, nor named in KUBECLAW_MODEL_FALLBACKS".to_string(),
                ));
            }
        }
        Some(_) => errs.push(("model", "model must be a string or null".to_string())),
    }

    match obj.get("tools") {
        Some(Value::Array(items)) => {
            if items.len() > 128 {
                errs.push(("tools", "tools must have at most 128 items".to_string()));
            }
            let mut seen = std::collections::HashSet::new();
            for t in items {
                match t.as_str() {
                    Some(s) if agent_tool_item_ok(s) => {
                        if !seen.insert(s) {
                            errs.push(("tools", "tools lists an item twice".to_string()));
                        }
                    }
                    _ => errs.push((
                        "tools",
                        "every tools item must be \"*\", a tool name, \"<capability>__<tool>\", \"<capability>__*\", \"kubeclaw/run_agent\" or \"kubeclaw/sandbox_exec\": 1 to 128 characters of A-Z, a-z, 0-9, _ and -".to_string(),
                    )),
                }
            }
        }
        _ => errs.push(("tools", "tools is required and must be an array of strings".to_string())),
    }

    let int_field = |field: &'static str, lo: i64, hi: i64, errs: &mut Vec<(&'static str, String)>| match obj.get(field) {
        None => {}
        Some(v) => match v.as_i64() {
            Some(n) if (lo..=hi).contains(&n) => {}
            _ => errs.push((field, format!("{field} must be an integer from {lo} to {hi}"))),
        },
    };
    int_field("max_iterations", 1, i64::from(limits.max_iterations), &mut errs);
    int_field("timeout_secs", 10, 600, &mut errs);
    int_field("default_deadline_secs", 30, 86400, &mut errs);
    match obj.get("max_output_tokens") {
        None | Some(Value::Null) => {}
        Some(v) => match v.as_i64() {
            Some(n) if (1..=i64::from(limits.max_output_tokens)).contains(&n) => {}
            _ => errs.push((
                "max_output_tokens",
                format!("max_output_tokens must be an integer from 1 to {} (KUBECLAW_MAX_OUTPUT_TOKENS)", limits.max_output_tokens),
            )),
        },
    }

    // Thinking budget: absent/null = inherit, 0 = off, else 1024 <= n < the profile's effective max output tokens.
    match obj.get("thinking_budget_tokens") {
        None | Some(Value::Null) => {}
        Some(v) => {
            let effective_max = effective_max_output_tokens(obj.get("max_output_tokens").and_then(Value::as_i64), limits.max_output_tokens);
            match v.as_i64() {
                Some(0) => {}
                Some(n) if n >= 1024 && n < i64::from(effective_max) => {}
                _ if effective_max <= 1024 => errs.push((
                    "thinking_budget_tokens",
                    format!("thinking_budget_tokens must be null (inherit the deployment budget) or 0 (off): the profile's max output tokens ({effective_max}) leave no room for a thinking budget (1024 or more, below it)"),
                )),
                _ => errs.push((
                    "thinking_budget_tokens",
                    format!(
                        "thinking_budget_tokens must be null (inherit the deployment budget), 0 (off), or an integer from 1024 to {} (below the profile's max output tokens)",
                        i64::from(effective_max) - 1
                    ),
                )),
            }
        }
    }

    match obj.get("modes") {
        None => {}
        Some(Value::String(m)) if kubeclaw_store::agent_profile::AgentMode::parse(m).is_some() => {}
        _ => errs.push(("modes", "modes must be one of foreground, background, both".to_string())),
    }
    errs
}

/// A `tools` item: `"*"`, or 1..=128 characters of `[A-Za-z0-9_-]` (the model-visible tool-name charset: a capability tool is
/// `<cap>__<raw>` and the raw MCP name may be `[A-Za-z0-9_-]{1,64}`), optionally ending in `__*` after a non-empty prefix.
fn agent_tool_item_ok(s: &str) -> bool {
    let name_chars = |n: &str| !n.is_empty() && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    // The built-ins a profile may name are `kubeclaw/run_agent` (the explicit opt-in to nesting) and `kubeclaw/sandbox_exec` (selected
    // by its exact name only, never by `*`); no other `kubeclaw/` name is accepted.
    s == "*" || agent_builtin_item(s) || (s.len() <= 128 && (name_chars(s) || s.strip_suffix("__*").is_some_and(name_chars)))
}

/// The two built-in tools a profile (or a `uses.agents` ceiling) may name exactly.
fn agent_builtin_item(s: &str) -> bool {
    s == crate::turn::agent::RUN_AGENT_TOOL || s == crate::turn::sandbox::SANDBOX_EXEC_TOOL
}

/// Spec 4.2: a profile `tools` item that matches no registered tool name and no capability prefix. `"*"` always matches.
/// `tool_names` are registered tool names, `capabilities` registered capability names (`<cap>__*` matches the prefix).
pub fn agent_profile_tool_warnings(tools: &[String], tool_names: &[String], capabilities: &[String]) -> Vec<String> {
    tools
        .iter()
        .filter(|t| {
            // N3: `kubeclaw/run_agent` (opt-in to nesting) and `kubeclaw/sandbox_exec` are the built-ins a run's profile may name;
            // `kubeclaw/start_agent` is not.
            if t.as_str() == "*" || agent_builtin_item(t) {
                return false;
            }
            match t.strip_suffix("__*") {
                Some(cap) => !capabilities.iter().any(|c| c == cap),
                None => {
                    !tool_names.iter().any(|n| n == *t)
                        && !t.split_once("__").is_some_and(|(cap, _)| capabilities.iter().any(|c| c == cap))
                }
            }
        })
        .map(|t| format!("tools item {t:?} matches no registered tool or capability"))
        .collect()
}

/// C3-4: for each capability `Y` some profile item selects (`*`, `Y__*` or an exact `Y__...` item) and each `Z` in Y's live
/// `uses.capabilities`, warn unless some item selects a tool of `Z`. `capabilities` is (name, live `uses.capabilities`). Advisory only.
pub fn agent_profile_uses_warnings(items: &[String], capabilities: &[(String, Vec<String>)]) -> Vec<String> {
    let selects = |cap: &str| items.iter().any(|i| crate::turn::agent::item_matches(i, &format!("{cap}__x"), Some(cap)) || i.starts_with(&format!("{cap}__")));
    let mut out = Vec::new();
    for (y, uses) in capabilities {
        if !selects(y) {
            continue;
        }
        for z in uses.iter().filter(|z| !selects(z)) {
            out.push(format!(
                "capability {y} calls capability {z} through /mcp, but no item of this profile selects a tool of {z}; such calls are refused in runs of this profile (KUBECLAW_GATEWAY_RUN_SCOPE=enforce)"
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubeclaw_store::registry::{AgentUse, ScopedAgentUse};

    fn hc(
        v: serde_json::Value,
    ) -> std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig> {
        serde_json::from_value(v).unwrap()
    }
    fn hooks(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn by_handle_is_only_allowed_on_on_attachment_with_the_exact_c12_text() {
        for key in [
            "kubeclaw.on_turn_pre",
            "kubeclaw.on_tool_result",
            "kubeclaw.on_task_complete",
            "kubeclaw.on_turn_post",
            "kubeclaw.on_principal_erased",
        ] {
            // present means refused, even `false`
            for value in [serde_json::json!(true), serde_json::json!(false)] {
                let errs = hook_config_errors(&hooks(&[key]), &hc(serde_json::json!({ key: {"by_handle": value} })));
                let want = format!("hook_config by_handle is only allowed on kubeclaw.on_attachment, not {key}");
                assert!(errs.iter().any(|e| e == &want), "{key} {value}: wanted {want:?} in {errs:?}");
            }
        }
        for key in ["kubeclaw.on_attachment", "kubeclaw/on_attachment"] {
            assert_eq!(
                hook_config_errors(&hooks(&[key]), &hc(serde_json::json!({ key: {"by_handle": true} }))),
                Vec::<String>::new(),
                "{key}"
            );
        }
    }

    #[test]
    fn retain_is_only_allowed_on_on_attachment_with_the_exact_text() {
        for key in [
            "kubeclaw.on_turn_pre",
            "kubeclaw.on_tool_result",
            "kubeclaw.on_task_complete",
            "kubeclaw.on_turn_post",
            "kubeclaw.on_turn_reply",
            "kubeclaw.on_tool_call",
            "kubeclaw.on_principal_erased",
        ] {
            // present means refused, even `false`
            for value in [serde_json::json!(true), serde_json::json!(false)] {
                let errs = hook_config_errors(&hooks(&[key]), &hc(serde_json::json!({ key: {"retain": value} })));
                let want = format!("hook_config retain is only allowed on kubeclaw.on_attachment, not {key}");
                assert!(errs.iter().any(|e| e == &want), "{key} {value}: wanted {want:?} in {errs:?}");
            }
        }
        for key in ["kubeclaw.on_attachment", "kubeclaw/on_attachment"] {
            assert_eq!(
                hook_config_errors(&hooks(&[key]), &hc(serde_json::json!({ key: {"retain": true} }))),
                Vec::<String>::new(),
                "{key}"
            );
        }
    }

    #[test]
    fn retain_non_boolean_is_a_schema_error() {
        use kubeclaw_store::hook_config::HookConfig;
        for bad in [serde_json::json!("yes"), serde_json::json!(1), serde_json::json!([true]), serde_json::json!({})] {
            assert!(serde_json::from_value::<HookConfig>(serde_json::json!({"retain": bad.clone()})).is_err(), "{bad}");
        }
        assert!(serde_json::from_value::<HookConfig>(serde_json::json!({"retain": true})).is_ok(), "control");
    }

    #[test]
    fn widened_retain_only_when_newly_on() {
        use kubeclaw_store::hook_names::HookKind::OnAttachment as A;
        let on = hc(serde_json::json!({"kubeclaw.on_attachment": {"retain": true}}));
        let on_slash = hc(serde_json::json!({"kubeclaw/on_attachment": {"retain": true}}));
        let off = hc(serde_json::json!({"kubeclaw.on_attachment": {"retain": false}}));
        let bare = hc(serde_json::json!({"kubeclaw.on_attachment": {"budget_secs": 5}}));
        let none = hc(serde_json::json!({}));
        assert_eq!(widened_retain(None, &on), vec![A]);
        assert_eq!(widened_retain(Some(&none), &on), vec![A]);
        assert_eq!(widened_retain(Some(&bare), &on), vec![A]);
        assert_eq!(widened_retain(Some(&off), &on), vec![A]);
        assert!(widened_retain(Some(&on), &on).is_empty());
        assert!(widened_retain(Some(&on), &on_slash).is_empty(), "respelled, still on");
        assert!(widened_retain(Some(&on), &off).is_empty(), "narrowing is not an event");
        assert!(widened_retain(None, &off).is_empty() && widened_retain(None, &none).is_empty());
    }

    #[test]
    fn widened_by_handle_only_when_newly_on() {
        use kubeclaw_store::hook_names::HookKind::OnAttachment as A;
        let on = hc(serde_json::json!({"kubeclaw.on_attachment": {"by_handle": true}}));
        let on_slash = hc(serde_json::json!({"kubeclaw/on_attachment": {"by_handle": true}}));
        let off = hc(serde_json::json!({"kubeclaw.on_attachment": {"by_handle": false}}));
        let bare = hc(serde_json::json!({"kubeclaw.on_attachment": {"budget_secs": 5}}));
        let none = hc(serde_json::json!({}));
        assert_eq!(widened_by_handle(None, &on), vec![A]);
        assert_eq!(widened_by_handle(Some(&none), &on), vec![A]);
        assert_eq!(widened_by_handle(Some(&bare), &on), vec![A]);
        assert_eq!(widened_by_handle(Some(&off), &on), vec![A]);
        assert!(widened_by_handle(Some(&on), &on).is_empty());
        assert!(widened_by_handle(Some(&on), &on_slash).is_empty(), "respelled, still on");
        assert!(widened_by_handle(Some(&on), &off).is_empty(), "narrowing is not an event");
        assert!(widened_by_handle(None, &off).is_empty() && widened_by_handle(None, &none).is_empty());
    }

    #[test]
    fn hook_config_for_on_task_complete_allows_budget_and_include_result_and_nothing_else() {
        let h = hooks(&[
            "kubeclaw.on_task_complete",
            "kubeclaw.on_principal_erased",
            "kubeclaw.on_turn_post",
        ]);
        let ok = hc(
            serde_json::json!({"kubeclaw.on_task_complete": {"budget_secs": 30, "include_result": true}}),
        );
        assert_eq!(hook_config_errors(&h, &ok), Vec::<String>::new());
        let ok_slash = hooks(&["kubeclaw/on_task_complete"]);
        assert_eq!(
            hook_config_errors(
                &ok_slash,
                &hc(serde_json::json!({"kubeclaw/on_task_complete": {"include_result": false}}))
            ),
            Vec::<String>::new(),
            "either spelling"
        );
        let bad = |v: serde_json::Value, needle: &str| {
            let errs = hook_config_errors(&h, &hc(v.clone()));
            assert!(
                errs.iter().any(|e| e.contains(needle)),
                "{v}: wanted {needle:?} in {errs:?}"
            );
        };
        // budget bounds still apply on the new hook
        bad(
            serde_json::json!({"kubeclaw.on_task_complete": {"budget_secs": 0}}),
            "must be 1..=120",
        );
        bad(
            serde_json::json!({"kubeclaw.on_task_complete": {"budget_secs": 121}}),
            "must be 1..=120",
        );
        // every other member is refused on it
        bad(
            serde_json::json!({"kubeclaw.on_task_complete": {"mime": ["image/*"]}}),
            "mime is only allowed on",
        );
        bad(
            serde_json::json!({"kubeclaw.on_task_complete": {"include_text": true}}),
            "include_text is only allowed on",
        );
        bad(
            serde_json::json!({"kubeclaw.on_task_complete": {"on_error": "open"}}),
            "on_error is only allowed on",
        );
        bad(
            serde_json::json!({"kubeclaw.on_task_complete": {"include_content": true}}),
            "include_content is only allowed on",
        );
        bad(
            serde_json::json!({"kubeclaw.on_task_complete": {"include_metadata": true}}),
            "include_metadata is only allowed on",
        );
        // include_result is refused on every other hook
        for key in ["kubeclaw.on_principal_erased", "kubeclaw.on_turn_post"] {
            bad(
                serde_json::json!({ key: {"include_result": true} }),
                "include_result is only allowed on kubeclaw.on_task_complete",
            );
        }
        // budget_secs stays refused on the lifecycle hooks (control)
        bad(
            serde_json::json!({"kubeclaw.on_principal_erased": {"budget_secs": 5}}),
            "only allowed on the turn hooks",
        );
        // undeclared
        let errs = hook_config_errors(
            &hooks(&["kubeclaw.on_turn_post"]),
            &hc(serde_json::json!({"kubeclaw.on_task_complete": {}})),
        );
        assert!(
            errs.iter().any(|e| e.contains("does not declare")),
            "{errs:?}"
        );
    }

    #[test]
    fn widened_include_result_only_when_newly_on() {
        use kubeclaw_store::hook_names::HookKind::OnTaskComplete as T;
        let on = hc(serde_json::json!({"kubeclaw.on_task_complete": {"include_result": true}}));
        let on_slash =
            hc(serde_json::json!({"kubeclaw/on_task_complete": {"include_result": true}}));
        let off = hc(serde_json::json!({"kubeclaw.on_task_complete": {"include_result": false}}));
        let bare = hc(serde_json::json!({"kubeclaw.on_task_complete": {"budget_secs": 5}}));
        let none = hc(serde_json::json!({}));
        assert_eq!(widened_include_result(None, &on), vec![T]);
        assert_eq!(widened_include_result(Some(&none), &on), vec![T]);
        assert_eq!(widened_include_result(Some(&bare), &on), vec![T]);
        assert_eq!(widened_include_result(Some(&off), &on), vec![T]);
        assert!(widened_include_result(Some(&on), &on).is_empty());
        assert!(
            widened_include_result(Some(&on), &on_slash).is_empty(),
            "respelled, still on"
        );
        assert!(widened_include_result(Some(&on), &off).is_empty());
        assert!(widened_include_result(None, &off).is_empty());
        assert!(widened_include_result(None, &none).is_empty());
    }

    #[test]
    fn include_text_is_only_allowed_on_the_turn_hooks() {
        let all = hooks(&[
            "kubeclaw.on_turn_pre",
            "kubeclaw/on_turn_post",
            "kubeclaw.on_attachment",
            "kubeclaw.on_principal_erased",
        ]);
        for key in [
            "kubeclaw.on_turn_pre",
            "kubeclaw/on_turn_pre",
            "kubeclaw.on_turn_post",
            "kubeclaw/on_turn_post",
        ] {
            let h = hooks(&[key]);
            let c = hc(serde_json::json!({ key: {"include_text": true} }));
            assert_eq!(hook_config_errors(&h, &c), Vec::<String>::new(), "{key}");
        }
        for (key, dotted) in [
            ("kubeclaw.on_attachment", "kubeclaw.on_attachment"),
            (
                "kubeclaw.on_principal_erased",
                "kubeclaw.on_principal_erased",
            ),
        ] {
            let c = hc(serde_json::json!({ key: {"include_text": false} }));
            assert_eq!(
                hook_config_errors(&all, &c),
                vec![format!(
                    "hook_config include_text is only allowed on kubeclaw.on_turn_pre, kubeclaw.on_turn_reply and kubeclaw.on_turn_post, not {dotted}"
                )],
                "{key}"
            );
        }
    }

    #[test]
    fn widened_include_text_only_when_newly_on() {
        let on = hc(serde_json::json!({"kubeclaw.on_turn_pre": {"include_text": true}}));
        let on_slash = hc(serde_json::json!({"kubeclaw/on_turn_pre": {"include_text": true}}));
        let off = hc(serde_json::json!({"kubeclaw.on_turn_pre": {"include_text": false}}));
        let bare = hc(serde_json::json!({"kubeclaw.on_turn_pre": {}}));
        let none = hc(serde_json::json!({}));
        use kubeclaw_store::hook_names::HookKind::{OnTurnPost as Post, OnTurnPre as Pre};
        assert_eq!(widened_include_text(None, &on), vec![Pre]); // new capability
        assert_eq!(widened_include_text(Some(&none), &on), vec![Pre]);
        assert_eq!(widened_include_text(Some(&bare), &on), vec![Pre]);
        assert_eq!(widened_include_text(Some(&off), &on), vec![Pre]);
        assert!(widened_include_text(Some(&on), &on).is_empty());
        assert!(widened_include_text(Some(&on), &on_slash).is_empty()); // respelled, still on
        assert!(widened_include_text(Some(&on), &off).is_empty());
        assert!(widened_include_text(None, &off).is_empty());
        assert!(widened_include_text(None, &none).is_empty());
        let post = hc(serde_json::json!({"kubeclaw.on_turn_post": {"include_text": true}}));
        let both = hc(serde_json::json!({
            "kubeclaw.on_turn_pre": {"include_text": true},
            "kubeclaw/on_turn_post": {"include_text": true}
        }));
        assert_eq!(widened_include_text(None, &post), vec![Post]);
        assert_eq!(widened_include_text(None, &both), vec![Pre, Post]);
        assert_eq!(widened_include_text(Some(&on), &both), vec![Post]); // only post newly on
        assert_eq!(widened_include_text(Some(&post), &both), vec![Pre]);
        assert!(widened_include_text(Some(&both), &both).is_empty());
    }

    #[test]
    fn hook_config_on_tool_call_accepts_budget_and_on_error_only() {
        let h = hooks(&["kubeclaw.on_tool_call"]);
        assert!(hook_config_errors(&h, &hc(serde_json::json!({"kubeclaw.on_tool_call": {"budget_secs": 5, "on_error": "open"}}))).is_empty());
        assert!(hook_config_errors(&hooks(&["kubeclaw/on_tool_call"]), &hc(serde_json::json!({"kubeclaw/on_tool_call": {"on_error": "closed"}}))).is_empty());
        let bad = |v: serde_json::Value, needle: &str| {
            let errs = hook_config_errors(&h, &hc(v.clone()));
            assert!(errs.iter().any(|e| e.contains(needle)), "{v}: wanted {needle:?} in {errs:?}");
        };
        bad(serde_json::json!({"kubeclaw.on_tool_call": {"budget_secs": 0}}), "must be 1..=120");
        bad(serde_json::json!({"kubeclaw.on_tool_call": {"budget_secs": 121}}), "must be 1..=120");
        bad(serde_json::json!({"kubeclaw.on_tool_call": {"on_error": "close"}}), "hook_config on_error must be \"open\" or \"closed\"");
        bad(serde_json::json!({"kubeclaw.on_tool_call": {"include_text": true}}), "include_text is only allowed on");
        bad(serde_json::json!({"kubeclaw.on_tool_call": {"include_content": true}}), "include_content is only allowed on");
        bad(serde_json::json!({"kubeclaw.on_tool_call": {"include_metadata": true}}), "include_metadata is only allowed on");
        bad(serde_json::json!({"kubeclaw.on_tool_call": {"include_result": true}}), "include_result is only allowed on");
        bad(serde_json::json!({"kubeclaw.on_tool_call": {"by_handle": true}}), "by_handle is only allowed on");
        bad(serde_json::json!({"kubeclaw.on_tool_call": {"mime": ["image/*"]}}), "mime is only allowed on");
        // undeclared
        let errs = hook_config_errors(&hooks(&["kubeclaw.on_attachment"]), &hc(serde_json::json!({"kubeclaw.on_tool_call": {"on_error": "open"}})));
        assert!(errs.iter().any(|e| e.contains("which `hooks` does not declare")), "{errs:?}");
    }

    #[test]
    fn the_on_error_message_names_all_four_guard_hooks() {
        let want = "hook_config on_error is only allowed on kubeclaw.on_turn_pre, kubeclaw.on_turn_reply, kubeclaw.on_tool_result and kubeclaw.on_tool_call, not kubeclaw.on_attachment";
        let errs = hook_config_errors(&hooks(&["kubeclaw.on_attachment"]), &hc(serde_json::json!({"kubeclaw.on_attachment": {"on_error": "open"}})));
        assert_eq!(errs, vec![want.to_string()]);
    }

    #[test]
    fn on_tool_call_warns_only_when_newly_declared() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let new = s(&["kubeclaw.on_tool_call"]);
        let (none, lookalike, respelled) = (s(&[]), s(&["kubeclaw.on_tool_result"]), s(&["kubeclaw/on_tool_call"]));
        let want = vec!["capability echo now receives tool arguments: kubeclaw.on_tool_call sees every tool call's validated arguments before the approval prompt".to_string()];
        assert_eq!(on_tool_call_warnings("echo", None, &new), want, "a new capability");
        assert_eq!(on_tool_call_warnings("echo", Some(none.as_slice()), &new), want);
        assert_eq!(on_tool_call_warnings("echo", Some(lookalike.as_slice()), &new), want, "a lookalike was not it");
        assert!(on_tool_call_warnings("echo", Some(new.as_slice()), &new).is_empty(), "already declared");
        assert!(on_tool_call_warnings("echo", Some(respelled.as_slice()), &new).is_empty(), "respelled, still declared");
        assert!(on_tool_call_warnings("echo", Some(new.as_slice()), &none).is_empty(), "narrowing is not an event");
        assert!(on_tool_call_warnings("echo", None, &s(&["kubeclaw.on_turn_pre"])).is_empty());
    }

    #[test]
    fn hook_config_on_error_and_include_content_rules() {
        let all = hooks(&[
            "kubeclaw.on_turn_pre",
            "kubeclaw/on_turn_post",
            "kubeclaw.on_attachment",
            "kubeclaw.on_tool_result",
            "kubeclaw.on_principal_erased",
        ]);
        for ok in [
            serde_json::json!({"kubeclaw.on_turn_pre": {"on_error": "open"}}),
            serde_json::json!({"kubeclaw.on_turn_pre": {"on_error": "closed"}}),
            serde_json::json!({"kubeclaw.on_tool_result": {"on_error": "open", "include_content": true, "budget_secs": 30}}),
            serde_json::json!({"kubeclaw.on_tool_result": {"budget_secs": 1}}),
        ] {
            assert_eq!(
                hook_config_errors(&all, &hc(ok.clone())),
                Vec::<String>::new(),
                "{ok}"
            );
        }
        let one = |v: serde_json::Value, want: &str| {
            let errs = hook_config_errors(&all, &hc(v.clone()));
            assert_eq!(errs, vec![want.to_string()], "{v}");
        };
        for (hook, shown) in [
            ("kubeclaw.on_attachment", "kubeclaw.on_attachment"),
            ("kubeclaw/on_turn_post", "kubeclaw.on_turn_post"),
            (
                "kubeclaw.on_principal_erased",
                "kubeclaw.on_principal_erased",
            ),
        ] {
            one(
                serde_json::json!({ hook: {"on_error": "closed"} }),
                &format!("hook_config on_error is only allowed on kubeclaw.on_turn_pre, kubeclaw.on_turn_reply, kubeclaw.on_tool_result and kubeclaw.on_tool_call, not {shown}"),
            );
        }
        for bad in ["close", "OPEN", "", "fail_closed"] {
            one(
                serde_json::json!({"kubeclaw.on_tool_result": {"on_error": bad}}),
                "hook_config on_error must be \"open\" or \"closed\"",
            );
        }
        for hook in [
            "kubeclaw.on_turn_pre",
            "kubeclaw/on_turn_post",
            "kubeclaw.on_attachment",
            "kubeclaw.on_principal_erased",
        ] {
            let shown = if hook == "kubeclaw/on_turn_post" {
                "kubeclaw.on_turn_post"
            } else {
                hook
            };
            one(
                serde_json::json!({ hook: {"include_content": true} }),
                &format!("hook_config include_content is only allowed on kubeclaw.on_tool_result, not {shown}"),
            );
        }
        one(
            serde_json::json!({"kubeclaw.on_tool_result": {"budget_secs": 121}}),
            "hook_config budget_secs for kubeclaw.on_tool_result must be 1..=120",
        );
    }

    #[test]
    fn unknown_hooks_accepts_on_tool_result_in_both_spellings() {
        assert!(unknown_hooks(&hooks(&[
            "kubeclaw.on_tool_result",
            "kubeclaw/on_tool_result"
        ]))
        .is_empty());
    }

    #[test]
    fn widened_include_content_only_when_newly_on() {
        use kubeclaw_store::hook_names::HookKind::OnToolResult as R;
        let on = hc(serde_json::json!({"kubeclaw.on_tool_result": {"include_content": true}}));
        let on_slash =
            hc(serde_json::json!({"kubeclaw/on_tool_result": {"include_content": true}}));
        let off = hc(serde_json::json!({"kubeclaw.on_tool_result": {"include_content": false}}));
        let bare = hc(serde_json::json!({"kubeclaw.on_tool_result": {}}));
        let none = hc(serde_json::json!({}));
        assert_eq!(widened_include_content(None, &on), vec![R]);
        assert_eq!(widened_include_content(Some(&none), &on), vec![R]);
        assert_eq!(widened_include_content(Some(&bare), &on), vec![R]);
        assert_eq!(widened_include_content(Some(&off), &on), vec![R]);
        assert!(widened_include_content(Some(&on), &on).is_empty());
        assert!(widened_include_content(Some(&on), &on_slash).is_empty());
        assert!(widened_include_content(Some(&on), &off).is_empty());
        assert!(widened_include_content(None, &off).is_empty());
        assert!(widened_include_content(None, &none).is_empty());
    }

    #[test]
    fn include_rich_is_only_allowed_on_on_turn_reply_with_the_exact_text() {
        for key in ["kubeclaw.on_turn_pre", "kubeclaw.on_turn_post", "kubeclaw.on_tool_result", "kubeclaw.on_attachment", "kubeclaw.on_tool_call", "kubeclaw.on_task_complete"] {
            let c = hc(serde_json::json!({ key: {"include_rich": true} }));
            let errs = hook_config_errors(&hooks(&[key]), &c);
            assert!(
                errs.contains(&format!("hook_config include_rich is only allowed on kubeclaw.on_turn_reply, not {key}")),
                "{key}: {errs:?}"
            );
        }
        for key in ["kubeclaw.on_turn_reply", "kubeclaw/on_turn_reply"] {
            for v in [true, false] {
                let c = hc(serde_json::json!({ key: {"include_rich": v} }));
                assert!(hook_config_errors(&hooks(&[key]), &c).is_empty(), "{key} {v}");
            }
        }
        // refused even when false: the member is not allowed on the hook at all
        let c = hc(serde_json::json!({"kubeclaw.on_turn_pre": {"include_rich": false}}));
        assert_eq!(hook_config_errors(&hooks(&["kubeclaw.on_turn_pre"]), &c).len(), 1);
    }

    #[test]
    fn widened_include_rich_only_when_newly_on() {
        use kubeclaw_store::hook_names::HookKind::OnTurnReply as Reply;
        let on = hc(serde_json::json!({"kubeclaw.on_turn_reply": {"include_rich": true}}));
        let on_slash = hc(serde_json::json!({"kubeclaw/on_turn_reply": {"include_rich": true}}));
        let off = hc(serde_json::json!({"kubeclaw.on_turn_reply": {"include_rich": false}}));
        let bare = hc(serde_json::json!({"kubeclaw.on_turn_reply": {"budget_secs": 5}}));
        let none = hc(serde_json::json!({}));
        assert_eq!(widened_include_rich(None, &on), vec![Reply]); // a new capability
        assert_eq!(widened_include_rich(Some(&none), &on), vec![Reply]);
        assert_eq!(widened_include_rich(Some(&bare), &on), vec![Reply]);
        assert_eq!(widened_include_rich(Some(&off), &on), vec![Reply]);
        assert!(widened_include_rich(Some(&on), &on).is_empty());
        assert!(widened_include_rich(Some(&on), &on_slash).is_empty()); // respelled, still on
        assert!(widened_include_rich(Some(&on), &off).is_empty()); // narrowing is not an event
        assert!(widened_include_rich(None, &off).is_empty());
        assert!(widened_include_rich(None, &none).is_empty());
    }

    #[test]
    fn reply_rich_warnings_distinguish_mandatory_from_plain_and_stay_silent_when_opted_in() {
        let reply = hooks(&["kubeclaw.on_turn_reply"]);
        let plain = "on_turn_reply without include_rich: attachments and links in replies are delivered without this guard's review";
        let mandatory = "mandatory on_turn_reply without include_rich: attachments and links in replies bypass this mandatory review";
        assert_eq!(REPLY_RICH_UNREVIEWED_WARNING, plain);
        assert_eq!(REPLY_RICH_MANDATORY_UNREVIEWED_WARNING, mandatory);
        // declared, no entry / an entry without the member / false: the plain warning
        for cfg in [serde_json::json!({}), serde_json::json!({"kubeclaw.on_turn_reply": {"on_error": "closed"}}), serde_json::json!({"kubeclaw.on_turn_reply": {"include_rich": false}}), serde_json::json!({"kubeclaw.on_turn_reply": {"scope": "granted"}})] {
            assert_eq!(reply_rich_warnings(&reply, &hc(cfg.clone())), vec![plain.to_string()], "{cfg}");
        }
        // scope all: only the stronger one
        for cfg in [serde_json::json!({"kubeclaw.on_turn_reply": {"scope": "all"}}), serde_json::json!({"kubeclaw.on_turn_reply": {"scope": "all", "include_rich": false}})] {
            assert_eq!(reply_rich_warnings(&reply, &hc(cfg.clone())), vec![mandatory.to_string()], "{cfg}");
        }
        // opted in (either scope, either spelling): silent
        for (decl, cfg) in [
            ("kubeclaw.on_turn_reply", serde_json::json!({"kubeclaw.on_turn_reply": {"include_rich": true}})),
            ("kubeclaw/on_turn_reply", serde_json::json!({"kubeclaw/on_turn_reply": {"include_rich": true, "scope": "all"}})),
        ] {
            assert!(reply_rich_warnings(&hooks(&[decl]), &hc(cfg)).is_empty(), "{decl}");
        }
        // not declared: silent, whatever the config says
        assert!(reply_rich_warnings(&hooks(&["kubeclaw.on_turn_pre"]), &hc(serde_json::json!({}))).is_empty());
        assert!(reply_rich_warnings(&hooks(&[]), &hc(serde_json::json!({}))).is_empty());
    }

    #[test]
    fn hook_config_errors_enforce_the_per_kind_rules() {
        let all = hooks(&[
            "kubeclaw.on_turn_pre",
            "kubeclaw/on_turn_post",
            "kubeclaw.on_attachment",
            "kubeclaw.on_principal_erased",
        ]);
        let ok = hc(serde_json::json!({
            "kubeclaw/on_turn_pre": {"budget_secs": 30},
            "kubeclaw.on_turn_post": {"budget_secs": 1},
            "kubeclaw/on_attachment": {"mime": ["image/*", "image/*", "application/pdf"], "budget_secs": 5},
            "kubeclaw.on_principal_erased": {}
        }));
        assert_eq!(hook_config_errors(&all, &ok), Vec::<String>::new());
        let bad = |v: serde_json::Value, needle: &str| {
            let errs = hook_config_errors(&all, &hc(v.clone()));
            assert!(
                errs.iter().any(|e| e.contains(needle)),
                "{v}: wanted {needle:?} in {errs:?}"
            );
        };
        bad(
            serde_json::json!({"kubeclaw.on_principal_erased": {"budget_secs": 5}}),
            "only allowed on the turn hooks",
        );
        bad(
            serde_json::json!({"kubeclaw.on_turn_pre": {"mime": ["image/*"]}}),
            "only allowed on",
        );
        bad(
            serde_json::json!({"kubeclaw.on_attachment": {"mime": []}}),
            "1..=16",
        );
        bad(
            serde_json::json!({"kubeclaw.on_turn_pre": {"budget_secs": 121}}),
            "must be 1..=120",
        );
        bad(
            serde_json::json!({"kubeclaw.on_turn_pre": {"budget_secs": 0}}),
            "must be 1..=120",
        );
        bad(
            serde_json::json!({"kubeclaw.on_principal_enabled": {}}),
            "does not declare",
        );
        bad(
            serde_json::json!({"kubeclaw.on_bogus": {}}),
            "not a hook name",
        );
        bad(
            serde_json::json!({"kubeclaw.on_turn_pre": {}, "kubeclaw/on_turn_pre": {}}),
            "twice",
        );
        for entry in [
            "Image/PNG",
            "image/png ",
            "image/png;q=1",
            "*/*",
            "image",
            "image/p*",
            "a b/c",
        ] {
            bad(
                serde_json::json!({"kubeclaw.on_attachment": {"mime": [entry]}}),
                "mime entry",
            );
        }
    }

    #[test]
    fn dedupe_hook_mime_keeps_first_occurrences() {
        let mut c = hc(
            serde_json::json!({"kubeclaw.on_attachment": {"mime": ["b/*", "a/x", "b/*", "a/x"]}}),
        );
        dedupe_hook_mime(&mut c);
        assert_eq!(
            c["kubeclaw.on_attachment"].mime,
            Some(vec!["b/*".to_string(), "a/x".to_string()])
        );
    }

    #[test]
    fn capability_name_errors_table() {
        let (l61, l62) = ("a".repeat(61), "a".repeat(62));
        for ok in ["echo", "my_cap", "a1_b2_c3", "9lives", l61.as_str()] {
            assert!(capability_name_errors(ok).is_empty(), "{ok}");
        }
        for bad in ["a__b", "_a", "a_", "a___b", l62.as_str()] {
            assert_eq!(capability_name_errors(bad).len(), 1, "{bad}");
        }
        // Each rule names itself so the operator knows what to fix.
        assert!(capability_name_errors("a__b")[0].contains("__"));
        assert!(capability_name_errors("_a")[0].contains("start or end"));
        assert!(capability_name_errors(&l62)[0].contains("61"));
    }

    /// The turn's `agent_names::valid_capability_name` and the admin's `capability_name_errors` (plus the schema's charset and non-empty
    /// rule, which `capability_name_errors` leaves to the schema) are two implementations of one rule: they must agree on every name.
    #[test]
    fn valid_capability_name_agrees_with_capability_name_errors_plus_the_schema_charset() {
        let schema_ok = |n: &str| !n.is_empty() && n.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        let (l61, l62) = ("a".repeat(61), "a".repeat(62));
        let table = [
            "echo", "a", "7", "my_cap", "a1_b2_c3", "9lives", l61.as_str(), "a__b", "_a", "a_", "_", "__", "a___b", "a_b_", l62.as_str(), "", "Echo",
            "my-cap", "a b", "caf\u{e9}", "a.b", "capability:x",
        ];
        for n in table {
            let rust_rules = schema_ok(n) && capability_name_errors(n).is_empty();
            assert_eq!(crate::agent_names::valid_capability_name(n), rust_rules, "drift on {n:?}");
        }
    }

    /// The schema `name` pattern and the Rust rules must not drift: schema acceptance == Rust rules AND the charset.
    #[test]
    fn capability_name_schema_agrees_with_rust_rules_plus_charset() {
        let (l61, l62) = ("a".repeat(61), "a".repeat(62));
        let sample = [
            "echo",
            "a",
            "7",
            "123",
            "my_cap",
            "a_1",
            l61.as_str(),
            l62.as_str(),
            "a__b",
            "_a",
            "a_",
            "_",
            "A",
            "aB",
            "a-b",
            "",
            "é",
            "a\n",
            "a b",
        ];
        for name in sample {
            let doc = serde_json::json!({
                "name": name, "image": format!("ghcr.io/x@sha256:{}", "a".repeat(64)),
                "endpoint": "http://c:8080/mcp", "credentials": [], "hooks": []
            });
            let schema_ok =
                kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::ManifestCapability, &doc)
                    .is_ok();
            let charset = !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
            assert_eq!(
                schema_ok,
                capability_name_errors(name).is_empty() && charset,
                "{name:?}"
            );
        }
    }

    fn upstream_catalog() -> Catalog {
        serde_json::from_value(serde_json::json!({ "entries": [
            {"id": "mcp-static", "host": "mcp.example.com", "port": 443, "scheme": "https", "position": "header", "base_url_envs": {},
             "credential_ref": {"kind": "Secret", "name": "broker-credentials", "key": "mcp-static-token"}},
            {"id": "mcp-pass", "host": "mcp.example.com", "port": 443, "scheme": "https", "position": "header", "base_url_envs": {}},
            {"id": "mcp-plain", "host": "plain.example.com", "port": 8080, "scheme": "http", "position": "header", "base_url_envs": {}},
            {"id": "rng", "cidr": "10.0.0.0/8", "ports": [80]},
            {"id": "tun", "tunnel_host": "tcp-echo", "tunnel_port": 9000},
            {"id": "ver", "algorithm": "hmac_sha256", "credential_ref": {"kind": "Secret", "name": "s", "key": "k"}},
            {"id": "pub", "public": {"any_public": true}},
            {"id": "tcpe", "tcp": {"hosts": ["x.example"], "ports": [25]}}
        ]})).expect("test catalog")
    }

    fn up_manifest(endpoint: &str, credential: Option<&str>) -> CapabilityManifest {
        CapabilityManifest {
            upstream: credential.map(|c| kubeclaw_store::registry::Upstream { credential: c.to_string() }),
            tools: None,
            parallel_tools: Vec::new(),
            approval_tools: Vec::new(),
            uses: Default::default(),
            name: "mcpx".into(),
            image: format!("ghcr.io/kubeclaw/mcpx@sha256:{}", "0".repeat(64)),
            endpoint: endpoint.into(),
            credentials: vec![],
            user_credentials: vec![],
            hooks: vec![],
            hook_config: Default::default(),
            identity_claims: None,
            workload: None,
            tool_timeouts: Default::default(),
        }
    }

    #[test]
    fn upstream_errors_follow_the_spec_order_and_texts() {
        let cat = upstream_catalog();
        let err = |m: &CapabilityManifest| upstream_errors(m, &cat);
        // No upstream: nothing to say. A passthrough Host entry is accepted (control for the refusals below).
        assert_eq!(err(&up_manifest("https://anything.example/mcp", None)), None);
        assert_eq!(err(&up_manifest("https://mcp.example.com/v1/mcp", Some("mcp-static"))), None);
        assert_eq!(err(&up_manifest("https://mcp.example.com/mcp", Some("mcp-pass"))), None, "a passthrough Host entry is allowed");
        // 1. unknown id
        assert_eq!(
            err(&up_manifest("https://mcp.example.com/mcp", Some("nope"))).as_deref(),
            Some("upstream credential nope is not in the broker catalog")
        );
        // 2. each non-Host kind
        for (id, kind) in [("rng", "range"), ("tun", "tunnel"), ("ver", "verify"), ("pub", "public"), ("tcpe", "tcp")] {
            assert_eq!(
                err(&up_manifest("https://mcp.example.com/mcp", Some(id))).as_deref(),
                Some(format!("upstream credential {id} is a {kind} entry; upstream needs a host entry").as_str()),
                "{id}"
            );
        }
        // 3. scheme / host / port mismatch, default ports and host case
        assert_eq!(
            err(&up_manifest("http://mcp.example.com/mcp", Some("mcp-static"))).as_deref(),
            Some("endpoint http://mcp.example.com:80 does not match upstream credential mcp-static (https://mcp.example.com:443)")
        );
        assert_eq!(
            err(&up_manifest("https://other.example.com/mcp", Some("mcp-static"))).as_deref(),
            Some("endpoint https://other.example.com:443 does not match upstream credential mcp-static (https://mcp.example.com:443)")
        );
        assert_eq!(
            err(&up_manifest("https://mcp.example.com:8443/mcp", Some("mcp-static"))).as_deref(),
            Some("endpoint https://mcp.example.com:8443 does not match upstream credential mcp-static (https://mcp.example.com:443)")
        );
        assert_eq!(err(&up_manifest("https://MCP.Example.COM:443/mcp", Some("mcp-static"))), None, "host case and explicit default port");
        assert_eq!(err(&up_manifest("http://plain.example.com:8080/mcp", Some("mcp-plain"))), None);
        // 4. userinfo (and a fragment, which the broker route can never carry)
        assert_eq!(
            err(&up_manifest("https://u:p@mcp.example.com/mcp", Some("mcp-static"))).as_deref(),
            Some("endpoint must not contain userinfo")
        );
        assert_eq!(
            err(&up_manifest("https://mcp.example.com/mcp#frag", Some("mcp-static"))).as_deref(),
            Some("endpoint must not contain a fragment")
        );
        // The order: a mismatch is reported before userinfo.
        assert!(err(&up_manifest("https://u:p@other.example.com/mcp", Some("mcp-static"))).unwrap().starts_with("endpoint https://other.example.com:443 does not match"));
    }

    #[test]
    fn upstream_refuses_each_companion_field_first_offender_in_order() {
        let cat = upstream_catalog();
        let base = || up_manifest("https://mcp.example.com/mcp", Some("mcp-static"));
        let msg = |m: CapabilityManifest| upstream_errors(&m, &cat).unwrap();
        let mut m = base();
        m.hooks = vec!["kubeclaw.on_turn_pre".into()];
        assert_eq!(msg(m), "upstream cannot be combined with hooks");
        let mut m = base();
        m.user_credentials = vec!["svc".into()];
        assert_eq!(msg(m), "upstream cannot be combined with user_credentials");
        let mut m = base();
        m.credentials = vec!["mcp-static".into()];
        assert_eq!(msg(m), "upstream cannot be combined with credentials");
        let mut m = base();
        m.uses = serde_json::from_value(serde_json::json!({"llm": true})).unwrap();
        assert_eq!(msg(m), "upstream cannot be combined with uses");
        let mut m = base();
        m.identity_claims = Some(Default::default());
        assert_eq!(msg(m), "upstream cannot be combined with identity_claims");
        let mut m = base();
        m.workload = Some(WorkloadDecl { namespace: "ns".into(), service_account: "sa".into() });
        assert_eq!(msg(m), "upstream cannot be combined with workload");
        // First offender wins when several are present.
        let mut m = base();
        m.workload = Some(WorkloadDecl { namespace: "ns".into(), service_account: "sa".into() });
        m.hooks = vec!["kubeclaw.on_turn_pre".into()];
        assert_eq!(msg(m), "upstream cannot be combined with hooks");
        assert_eq!(upstream_errors(&base(), &cat), None, "control: the clean manifest passes");
    }

    #[test]
    fn external_endpoint_warnings_flag_only_non_cluster_hosts_without_workload_or_upstream() {
        let up = kubeclaw_store::registry::Upstream { credential: "mcp-static".into() };
        let wl = WorkloadDecl { namespace: "ns".into(), service_account: "sa".into() };
        let warn = |e: &str| external_endpoint_warnings(e, None, None);
        for ok in [
            "http://a.b.svc.cluster.local:8080/mcp",
            "http://a.b.svc/mcp",
            "http://a.b/mcp",
            "http://echo:8080/mcp",
            "https://capability-echo/mcp",
            // Accepted limit (spec D8 as written): two labels read as `<svc>.<ns>`, so an ordinary two-label public name draws no warning.
            "https://example.com/mcp",
        ] {
            assert!(warn(ok).is_empty(), "{ok}");
        }
        for (bad, host) in [
            ("https://mcp.example.com/mcp", "mcp.example.com"),
            ("http://10.0.0.5:8080/mcp", "10.0.0.5"),
            ("http://[::1]:8080/mcp", "[::1]"),
            ("http://a.b.svc.cluster.local.evil.example/mcp", "a.b.svc.cluster.local.evil.example"),
            ("http://a.b.c/mcp", "a.b.c"),
        ] {
            assert_eq!(
                warn(bad),
                vec![format!("endpoint host {host} is not a cluster service name: the KubeClaw identity token for this capability is sent to it; register an external server with upstream")],
                "{bad}"
            );
        }
        assert!(external_endpoint_warnings("https://mcp.example.com/mcp", Some(&wl), None).is_empty(), "workload: endpoint_errors owns the host");
        assert!(external_endpoint_warnings("https://mcp.example.com/mcp", None, Some(&up)).is_empty(), "upstream: routed through the broker");
        assert!(warn("not a url").is_empty(), "an unparsable URL is endpoint_errors' business");
    }

    #[test]
    fn endpoint_warnings_flag_only_plain_http() {
        let w = endpoint_warnings("http://cap.ns.svc.cluster.local:8080/mcp");
        assert_eq!(w.len(), 1);
        assert!(w[0].contains("http"), "{w:?}");
        assert!(endpoint_warnings("https://cap.example/mcp").is_empty());
        assert!(endpoint_warnings("nonsense").is_empty());
    }

    /// #134: the schema's `user_credentials` item pattern and `valid_service_name` must agree.
    #[test]
    fn user_credentials_schema_pattern_agrees_with_valid_service_name() {
        use crate::secrets::service_spec::valid_service_name;
        let (l63, l64) = ("a".repeat(63), "a".repeat(64));
        let sample = [
            "github",
            "jira-2",
            "0a",
            "a",
            "a-b-c",
            "-a",
            "a_b",
            "A",
            "aB",
            "a.b",
            "a b",
            "",
            "a-",
            "é",
            "a\n",
            l63.as_str(),
            l64.as_str(),
        ];
        for name in sample {
            let doc = serde_json::json!({
                "name": "c", "image": format!("ghcr.io/x@sha256:{}", "a".repeat(64)),
                "endpoint": "http://c:8080/mcp", "credentials": [], "hooks": [],
                "user_credentials": [name]
            });
            let schema_ok =
                kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::ManifestCapability, &doc)
                    .is_ok();
            assert_eq!(schema_ok, valid_service_name(name), "{name:?}");
        }
    }

    #[test]
    fn user_credentials_errors_count_distinct_names_and_check_each() {
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(user_credentials_errors(&[]).is_empty());
        assert!(user_credentials_errors(&names(&["github", "jira-2"])).is_empty());
        // 16 distinct + repeats is accepted; the repeats do not count.
        let mut sixteen: Vec<String> = (0..16).map(|i| format!("svc-{i}")).collect();
        sixteen.extend(["svc-0".to_string(), "svc-1".to_string()]);
        assert!(
            user_credentials_errors(&sixteen).is_empty(),
            "{:?}",
            user_credentials_errors(&sixteen)
        );
        // 17 distinct is refused and names the bound.
        let seventeen: Vec<String> = (0..17).map(|i| format!("svc-{i}")).collect();
        let errs = user_credentials_errors(&seventeen);
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(
            errs[0].contains("user_credentials") && errs[0].contains("16"),
            "{errs:?}"
        );
        // Invalid names, each reported once, bounded when echoed.
        for bad in ["Bad_Name", "", "-lead", "has space", "UPPER"] {
            let errs = user_credentials_errors(&names(&[bad]));
            assert_eq!(errs.len(), 1, "{bad:?}: {errs:?}");
            assert!(errs[0].contains("not a valid service name"), "{errs:?}");
        }
        let long = "a".repeat(64);
        assert_eq!(user_credentials_errors(&names(&[&long])).len(), 1);
        let huge = "x".repeat(5000);
        assert!(
            user_credentials_errors(&names(&[&huge]))[0].len() < 300,
            "an echoed name is bounded"
        );
    }
    use kubeclaw_store::registry::IdentityClaimsDecl;

    use kubeclaw_policy::{Grant, ResourceRef};

    fn grants(list: &[(Verb, &str)]) -> PermissionSet {
        PermissionSet(
            list.iter()
                .map(|(verb, resource)| Grant {
                    verb: *verb,
                    resource: ResourceRef((*resource).to_string()),
                })
                .collect(),
        )
    }

    fn warn(cap: &str, id: &str) -> String {
        format!("credential {id:?} is declared but svc:{cap} holds no credential:{id} grant; the capability gets no broker token for it until an operator binds a role granting it")
    }

    #[test]
    fn llm_credential_warnings_table() {
        let v = |ids: &[&str]| ids.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let w = |id: &str| format!("credential {id} is the coordinator's model credential: calls made through it bypass usage accounting and budgets; use uses.llm and the workload gateway instead");
        assert!(llm_credential_warnings("tool", "t", &v(&["anthropic"]), &[]).is_empty(), "no configured ids, no warnings");
        assert!(llm_credential_warnings("tool", "t", &[], &v(&["anthropic"])).is_empty());
        assert!(llm_credential_warnings("tool", "t", &v(&["github"]), &v(&["anthropic"])).is_empty(), "an unrelated id");
        assert_eq!(
            llm_credential_warnings("capability", "c", &v(&["zeta", "embed", "anthropic", "anthropic"]), &v(&["anthropic", "embed", "chat"])),
            vec![w("anthropic"), w("embed")],
            "sorted, deduped, only the matches"
        );
    }

    #[test]
    fn ungranted_credential_warnings_table() {
        let declared = |ids: &[&str]| ids.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let none = grants(&[]);
        assert!(
            ungranted_credential_warnings("docs", &[], &none).is_empty(),
            "nothing declared, nothing to warn about"
        );
        assert_eq!(
            ungranted_credential_warnings("docs", &declared(&["b", "a", "a"]), &none),
            vec![warn("docs", "a"), warn("docs", "b")],
            "sorted, deduped"
        );
        assert_eq!(
            ungranted_credential_warnings(
                "docs",
                &declared(&["a", "b"]),
                &grants(&[(Verb::Invoke, "credential:a")])
            ),
            vec![warn("docs", "b")],
            "a granted id is not warned about"
        );
        assert!(
            ungranted_credential_warnings(
                "docs",
                &declared(&["a", "b"]),
                &grants(&[(Verb::Invoke, "credential:*")])
            )
            .is_empty(),
            "a wildcard credential grant covers every id"
        );
        // Only `invoke credential:<id>` counts: another verb or another kind does not suppress the warning.
        assert_eq!(
            ungranted_credential_warnings(
                "docs",
                &declared(&["a"]),
                &grants(&[(Verb::Read, "credential:a"), (Verb::Invoke, "tool:a")])
            ),
            vec![warn("docs", "a")]
        );
        // An id that is not a plain token is Debug-escaped in the message (it is operator-authored but unbounded).
        assert_eq!(
            ungranted_credential_warnings("docs", &declared(&["x\ny"]), &none),
            vec![warn("docs", "x\ny")]
        );
        assert!(
            warn("docs", "x\ny").contains("\"x\\ny\""),
            "escaped, not raw"
        );
        // At most CREDENTIAL_CAP messages even for a hostile list.
        let many: Vec<String> = (0..40).map(|i| format!("c{i:02}")).collect();
        assert_eq!(
            ungranted_credential_warnings("docs", &many, &none).len(),
            CREDENTIAL_CAP
        );
    }

    fn uses(llm: bool, caps: &[&str]) -> Uses {
        Uses {
            llm,
            capabilities: caps.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    use kubeclaw_broker::{CatalogEntry, CredentialPosition};

    fn entry(id: &str, envs: &[(&str, &str)]) -> CatalogEntry {
        CatalogEntry {
            requests: None,
            websocket: false,
            id: id.to_string(),
            destination: Destination::Host {
                host: "x.svc.cluster.local".into(),
                port: 80,
            },
            scheme: Default::default(),
            position: CredentialPosition::Header,
            base_url_envs: envs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            credential_ref: None,
        }
    }

    #[test]
    fn uses_name_errors_flags_self_use_and_reserved_names_each_with_a_clean_control() {
        assert!(
            uses_name_errors("summarise", &uses(true, &["echo", "rag"])).is_empty(),
            "positive control"
        );
        assert_eq!(
            uses_name_errors("echo", &uses(false, &["echo"])).len(),
            1,
            "self-use"
        );
        let reserved = uses_name_errors(
            "summarise",
            &uses(false, &["kubeclaw_x", "kubeclaw-y", "kubeclaw"]),
        );
        assert_eq!(
            reserved.len(),
            3,
            "kubeclaw / kubeclaw_* / kubeclaw-* are all reserved: {reserved:?}"
        );
    }

    #[test]
    fn uses_agents_names_are_validated_like_profile_names() {
        let with = |agents: Vec<AgentUse>| Uses { agents, ..Uses::default() };
        let names = |v: &[&str]| v.iter().map(|s| AgentUse::from(*s)).collect::<Vec<_>>();
        assert!(uses_name_errors("c", &with(names(&["general", "research_agent", "a1"]))).is_empty(), "positive control");
        for bad in ["", "A", "a-b", "_a", "a__b", "a/b", &"a".repeat(62)] {
            assert_eq!(uses_name_errors("c", &with(names(&[bad]))).len(), 1, "{bad:?}");
        }
        let dup = uses_name_errors("c", &with(names(&["general", "general"])));
        assert_eq!(dup.len(), 1, "{dup:?}");
        let twenty: Vec<AgentUse> = (0..20).map(|i| AgentUse::from(format!("p{i}").as_str())).collect();
        assert!(uses_name_errors("c", &with(twenty.clone())).is_empty(), "20 is allowed");
        let mut twenty_one = twenty;
        twenty_one.push(AgentUse::from("p20"));
        assert_eq!(uses_name_errors("c", &with(twenty_one)).len(), 1, "21 is refused");
    }

    #[test]
    fn uses_agents_object_form_errors() {
        let with = |agents: Vec<AgentUse>| Uses { agents, ..Uses::default() };
        let scoped = |p: &str, t: &[&str]| AgentUse::Scoped(ScopedAgentUse { profile: p.into(), tools: Some(t.iter().map(|s| s.to_string()).collect()), approvals: false, scoped: false });
        assert!(uses_name_errors("c", &with(vec![AgentUse::from("a"), scoped("b", &["echo__*", "*", "kubeclaw/run_agent", "nomatch"])])).is_empty(), "positive control; a no-match item is fine");
        let dup = uses_name_errors("c", &with(vec![AgentUse::from("a"), scoped("a", &["t"])]));
        assert_eq!(dup, vec!["uses.agents names an entry more than once".to_string()]);
        let mut twenty_one: Vec<AgentUse> = (0..20).map(|i| scoped(&format!("p{i}"), &["t"])).collect();
        assert!(uses_name_errors("c", &with(twenty_one.clone())).is_empty());
        twenty_one.push(scoped("p20", &["t"]));
        assert_eq!(uses_name_errors("c", &with(twenty_one)).len(), 1);
        assert_eq!(uses_name_errors("c", &with(vec![scoped("A", &["t"])])).len(), 1, "invalid profile");
        let count_msg = "uses.agents tools must hold 1 to 64 distinct tool patterns".to_string();
        assert_eq!(uses_name_errors("c", &with(vec![scoped("a", &[])])), vec![count_msg.clone()]);
        let sixty_five: Vec<String> = (0..65).map(|i| format!("t{i}")).collect();
        let refs: Vec<&str> = sixty_five.iter().map(String::as_str).collect();
        assert_eq!(uses_name_errors("c", &with(vec![scoped("a", &refs)])), vec![count_msg.clone()]);
        assert_eq!(uses_name_errors("c", &with(vec![scoped("a", &["t", "t"])])), vec![count_msg]);
        let bad = uses_name_errors("c", &with(vec![scoped("a", &["a b"])]));
        assert_eq!(bad, vec!["uses.agents tools names an entry which is not a tool pattern".to_string()]);
    }

    #[test]
    fn uses_name_errors_accepts_scoped_as_a_third_form() {
        let with = |agents: Vec<AgentUse>| Uses { agents, ..Uses::default() };
        let entry = |tools: Option<Vec<String>>, approvals: bool, scoped: bool| AgentUse::Scoped(ScopedAgentUse { profile: "a".into(), tools, approvals, scoped });
        assert!(uses_name_errors("c", &with(vec![entry(None, false, true)])).is_empty());
        assert!(uses_name_errors("c", &with(vec![entry(Some(vec!["t".into()]), true, true)])).is_empty());
        let msg = "uses.agents object entries must set tools, approvals: true, scoped: true or a combination".to_string();
        assert_eq!(uses_name_errors("c", &with(vec![entry(None, false, false)])), vec![msg]);
    }

    #[test]
    fn uses_agents_object_matrix() {
        let with = |agents: Vec<AgentUse>| Uses { agents, ..Uses::default() };
        let entry = |p: &str, tools: Option<&[&str]>, approvals: bool| {
            AgentUse::Scoped(ScopedAgentUse { profile: p.into(), tools: tools.map(|t| t.iter().map(|s| s.to_string()).collect()), approvals, scoped: false })
        };
        let scoped_only = |p: &str| AgentUse::Scoped(ScopedAgentUse { profile: p.into(), tools: None, approvals: false, scoped: true });
        assert!(uses_name_errors("c", &with(vec![scoped_only("a")])).is_empty(), "scoped: true alone is a complete object entry");
        let neither = "uses.agents object entries must set tools, approvals: true, scoped: true or a combination".to_string();
        assert_eq!(uses_name_errors("c", &with(vec![entry("a", None, false)])), vec![neither.clone()], "neither key");
        assert_eq!(uses_name_errors("c", &with(vec![entry("a", None, false), entry("b", None, true)])), vec![neither], "approvals: false alone, with a clean twin");
        let count_msg = "uses.agents tools must hold 1 to 64 distinct tool patterns".to_string();
        assert_eq!(uses_name_errors("c", &with(vec![entry("a", Some(&[]), true)])), vec![count_msg.clone()], "tools: [] still refused with approvals");
        let sixty_five: Vec<String> = (0..65).map(|i| format!("t{i}")).collect();
        let refs: Vec<&str> = sixty_five.iter().map(String::as_str).collect();
        assert_eq!(uses_name_errors("c", &with(vec![entry("a", Some(&refs), true)])), vec![count_msg]);
        assert_eq!(uses_name_errors("c", &with(vec![entry("a", None, true), entry("a", Some(&["t"]), true)])), vec!["uses.agents names an entry more than once".to_string()]);
        let twenty_one: Vec<AgentUse> = (0..21).map(|i| entry(&format!("p{i}"), None, true)).collect();
        assert_eq!(uses_name_errors("c", &with(twenty_one[..20].to_vec())), Vec::<String>::new(), "20 is clean");
        assert_eq!(uses_name_errors("c", &with(twenty_one)).len(), 1, "21 refused");
        assert!(uses_name_errors("c", &with(vec![entry("a", None, true), entry("b", Some(&["echo__*"]), true)])).is_empty(), "both approvals forms are clean");
    }

    #[test]
    fn uses_capabilities_is_capped_at_32() {
        let with = |n: usize| Uses {
            capabilities: (0..n).map(|i| format!("c{i}")).collect(),
            ..Uses::default()
        };
        assert!(uses_name_errors("own", &with(32)).is_empty(), "32 is allowed");
        let errs = uses_name_errors("own", &with(33));
        assert_eq!(errs.len(), 1, "33 is refused: {errs:?}");
        assert!(errs[0].contains("33") && errs[0].contains("32"), "{errs:?}");
    }

    #[test]
    fn gateway_env_collisions_name_the_shared_key_only_when_llm_is_used() {
        let catalog = Catalog {
            entries: vec![
                entry(
                    GATEWAY_CATALOG_ID,
                    &[("ANTHROPIC_BASE_URL", "http://b/kubeclaw-gateway")],
                ),
                entry("anthropic", &[("ANTHROPIC_BASE_URL", "http://b/anthropic")]),
                entry("other", &[("OTHER_BASE_URL", "http://b/other")]),
            ],
        };
        let creds = |ids: &[&str]| ids.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            gateway_env_collisions(&creds(&["anthropic"]), &uses(true, &[]), &catalog),
            vec!["ANTHROPIC_BASE_URL".to_string()]
        );
        assert!(
            gateway_env_collisions(&creds(&["anthropic"]), &uses(false, &[]), &catalog).is_empty(),
            "uses.llm=false: no collision"
        );
        assert!(
            gateway_env_collisions(&creds(&["other"]), &uses(true, &[]), &catalog).is_empty(),
            "different key: no collision"
        );
        let no_gw = Catalog {
            entries: vec![entry("anthropic", &[("ANTHROPIC_BASE_URL", "x")])],
        };
        assert!(
            gateway_env_collisions(&creds(&["anthropic"]), &uses(true, &[]), &no_gw).is_empty()
        );
    }

    #[test]
    fn a_reserved_env_name_in_a_declared_credentials_base_url_envs_is_refused_for_every_tool() {
        let catalog = |key: &str| Catalog {
            entries: vec![entry("anthropic", &[(key, "http://b/anthropic")])],
        };
        let creds = vec!["anthropic".to_string()];
        // the five names LITERALLY (not the constant), so shrinking the constant is caught
        for reserved in [
            "ANTHROPIC_API_KEY",
            "KUBECLAW_DELEGATION_TOKEN",
            "KUBECLAW_EMBEDDINGS_BASE_URL",
            "KUBECLAW_CHAT_BASE_URL",
            "KUBECLAW_GATEWAY_URL",
        ] {
            // every tool, whatever it declares (the guard takes no `uses`): same as run time
            assert_eq!(
                reserved_env_collisions(&creds, &catalog(reserved)),
                vec![reserved.to_string()],
                "{reserved}"
            );
        }
        // positive control: an ordinary key
        assert!(reserved_env_collisions(&creds, &catalog("OTHER_BASE_URL")).is_empty());
    }

    #[test]
    fn is_reserved_name_rejects_the_kubeclaw_namespace_and_accepts_everything_else() {
        // Positive control: an ordinary name is never flagged.
        assert!(!is_reserved_name("http_get"));
        assert!(!is_reserved_name("kube"));
        assert!(!is_reserved_name("kubeclawx")); // no separator -- not a namespace hit

        // The property under test. Mutation that must make this fail:
        // delete the `name.starts_with("kubeclaw_")` disjunct.
        assert!(is_reserved_name("kubeclaw"));
        assert!(is_reserved_name("kubeclaw_admin"));
        assert!(is_reserved_name("kubeclaw-http"));
    }

    fn catalog_with(ids: &[&str]) -> Catalog {
        let entries = ids
            .iter()
            .map(|id| {
                serde_json::json!({
                    "id": id, "host": "example.com", "port": 443,
                    "position": "header", "base_url_envs": {}
                })
            })
            .collect::<Vec<_>>();
        serde_json::from_value(serde_json::json!({ "entries": entries }))
            .expect("build test catalog")
    }

    #[test]
    fn unknown_credential_ids_reports_only_ids_absent_from_the_catalog() {
        let catalog = catalog_with(&["echo-passthrough", "web-fetch"]);

        // Positive control: every id present resolves to no unknowns.
        assert_eq!(
            unknown_credential_ids(&["echo-passthrough".to_string()], &catalog),
            Vec::<String>::new()
        );

        // Mutation that must make this fail: return `Vec::new()`
        // unconditionally instead of filtering.
        assert_eq!(
            unknown_credential_ids(
                &["echo-passthrough".to_string(), "typo-cred".to_string()],
                &catalog
            ),
            vec!["typo-cred".to_string()]
        );
    }

    #[test]
    fn unknown_credential_ids_on_an_empty_slice_reports_nothing() {
        let catalog = catalog_with(&["echo-passthrough"]);
        assert_eq!(unknown_credential_ids(&[], &catalog), Vec::<String>::new());
    }

    #[test]
    fn unknown_credential_ids_treats_an_empty_string_id_as_unknown() {
        // Documents current behaviour: an empty string is never a real
        // catalog id, so it is reported like any other typo, not skipped.
        let catalog = catalog_with(&["echo-passthrough"]);
        assert_eq!(
            unknown_credential_ids(&[String::new()], &catalog),
            vec![String::new()]
        );
    }

    #[test]
    fn unknown_credential_ids_reports_a_duplicated_unknown_id_once_per_occurrence() {
        // Documents current behaviour: this function does not dedupe --
        // each occurrence of an unknown id in the input is reported, not
        // just the distinct set of unknown ids.
        let catalog = catalog_with(&["echo-passthrough"]);
        assert_eq!(
            unknown_credential_ids(
                &["typo-cred".to_string(), "typo-cred".to_string()],
                &catalog
            ),
            vec!["typo-cred".to_string(), "typo-cred".to_string()]
        );
    }

    fn catalog_with_a_tunnel_and_a_host_entry() -> Catalog {
        use kubeclaw_broker::{CatalogEntry, CredentialPosition};

        Catalog {
            entries: vec![
                CatalogEntry {
                    requests: None,
                    websocket: false,
                    id: "tunnel-echo".to_string(),
                    destination: Destination::Tunnel {
                        tunnel_host: "tcp-echo".into(),
                        tunnel_port: 9000,
                    },
                    scheme: Default::default(),
                    position: CredentialPosition::Header,
                    base_url_envs: Default::default(),
                    credential_ref: None,
                },
                CatalogEntry {
                    requests: None,
                    websocket: false,
                    id: "anthropic".to_string(),
                    destination: Destination::Host {
                        host: "api.anthropic.com".into(),
                        port: 443,
                    },
                    scheme: Default::default(),
                    position: CredentialPosition::Header,
                    base_url_envs: Default::default(),
                    credential_ref: None,
                },
            ],
        }
    }

    /// Same catalog shape as `catalog_with_a_tunnel_and_a_host_entry`, plus
    /// one `Destination::Public` entry.
    fn catalog_with_a_public_entry() -> Catalog {
        use kubeclaw_broker::{CatalogEntry, CredentialPosition};

        let mut catalog = catalog_with_a_tunnel_and_a_host_entry();
        catalog.entries.push(CatalogEntry {
            requests: None,
            websocket: false,
            id: "web-public".to_string(),
            destination: Destination::Public {
                public: kubeclaw_broker::PublicPolicy {
                    hosts: vec!["example.org".into()],
                    any_public: false,
                    ports: vec![443],
                    allow_private_cidrs: vec![],
                },
            },
            scheme: Default::default(),
            position: CredentialPosition::Header,
            base_url_envs: Default::default(),
            credential_ref: None,
        });
        catalog
    }

    #[test]
    fn tunnel_or_verify_credential_ids_does_not_list_a_public_id() {
        let catalog = catalog_with_a_public_entry();
        assert!(tunnel_or_verify_credential_ids(&["web-public".to_string()], &catalog).is_empty());
        // Control: the tunnel in the same catalog is still reported.
        assert_eq!(
            tunnel_or_verify_credential_ids(
                &["web-public".to_string(), "tunnel-echo".to_string()],
                &catalog
            ),
            vec!["tunnel-echo".to_string()]
        );
    }

    #[test]
    fn mode_mismatched_allowed_entries_treats_a_public_entry_as_a_non_tunnel_entry() {
        let catalog = catalog_with_a_public_entry();
        let ids = vec!["web-public".to_string()];
        assert!(
            mode_mismatched_allowed_entries(&ids, "brokered", &catalog).is_empty(),
            "a brokered channel may name it"
        );
        assert_eq!(
            mode_mismatched_allowed_entries(&ids, "local", &catalog),
            ids,
            "a local channel may only name tunnels"
        );
    }

    /// Same catalog shape as `catalog_with_a_tunnel_and_a_host_entry`, plus
    /// one `Destination::Verify` entry -- for the generalised
    /// `tunnel_or_verify_credential_ids`'s own tests below.
    fn catalog_with_a_tunnel_a_verify_and_a_host_entry() -> Catalog {
        use kubeclaw_broker::{CatalogEntry, CredentialPosition};

        let mut catalog = catalog_with_a_tunnel_and_a_host_entry();
        catalog.entries.push(CatalogEntry {
            requests: None,
            websocket: false,
            id: "slack-verify".to_string(),
            destination: Destination::Verify {
                algorithm: "hmac_sha256".to_string(),
            },
            scheme: Default::default(),
            position: CredentialPosition::Header,
            base_url_envs: Default::default(),
            credential_ref: None,
        });
        catalog
    }

    #[test]
    fn tunnel_or_verify_credential_ids_reports_a_tunnel_destination_id() {
        let catalog = catalog_with_a_tunnel_and_a_host_entry();
        assert_eq!(
            tunnel_or_verify_credential_ids(&["tunnel-echo".to_string()], &catalog),
            vec!["tunnel-echo".to_string()]
        );
    }

    #[test]
    fn tunnel_or_verify_credential_ids_reports_a_verify_destination_id() {
        let catalog = catalog_with_a_tunnel_a_verify_and_a_host_entry();
        assert_eq!(
            tunnel_or_verify_credential_ids(&["slack-verify".to_string()], &catalog),
            vec!["slack-verify".to_string()]
        );
    }

    #[test]
    fn tunnel_or_verify_credential_ids_is_empty_for_an_ordinary_host_credential() {
        // Positive control for the two tests above.
        let catalog = catalog_with_a_tunnel_a_verify_and_a_host_entry();
        assert_eq!(
            tunnel_or_verify_credential_ids(&["anthropic".to_string()], &catalog),
            Vec::<String>::new()
        );
    }

    #[test]
    fn tunnel_or_verify_credential_ids_ignores_an_id_with_no_catalog_entry() {
        // unknown_credential_ids is the check that catches this case --
        // tunnel_or_verify_credential_ids only speaks to ids that DO resolve.
        let catalog = catalog_with_a_tunnel_a_verify_and_a_host_entry();
        assert_eq!(
            tunnel_or_verify_credential_ids(&["not-in-catalog".to_string()], &catalog),
            Vec::<String>::new()
        );
    }

    /// The shared mapping must cover every coordinator hook/lifecycle variant, in both spellings.
    #[test]
    fn hook_names_is_pinned_to_every_hookkind_and_lifecycle_event_variant() {
        use crate::lifecycle::LifecycleEvent;
        use crate::turn::hooks::HookKind;
        use kubeclaw_store::hook_names as hn;

        let kinds = [
            HookKind::OnAttachment,
            HookKind::OnTurnPre,
            HookKind::OnTurnPost,
            HookKind::OnToolResult,
            HookKind::OnTurnReply,
            HookKind::OnToolCall,
        ];
        for k in &kinds {
            match k {
                HookKind::OnAttachment
                | HookKind::OnTurnPre
                | HookKind::OnTurnPost
                | HookKind::OnToolResult
                | HookKind::OnTurnReply
                | HookKind::OnToolCall => {}
            }
        }
        let events = [
            LifecycleEvent::Disabled,
            LifecycleEvent::Enabled,
            LifecycleEvent::Erased,
        ];
        for e in &events {
            match e {
                LifecycleEvent::Disabled | LifecycleEvent::Enabled | LifecycleEvent::Erased => {}
            }
        }
        let mut seen = std::collections::BTreeSet::new();
        for k in &kinds {
            assert_eq!(hn::canonical(k.reserved_name()), Some(k.hook()));
            assert_eq!(k.hook().slash(), k.reserved_name());
            assert_eq!(hn::canonical(k.hook().dotted()), Some(k.hook()));
            seen.insert(k.hook());
        }
        for e in &events {
            assert_eq!(hn::canonical(e.reserved_name()), Some(e.hook()));
            assert_eq!(e.hook().slash(), e.reserved_name());
            assert_eq!(hn::canonical(e.hook().dotted()), Some(e.hook()));
            seen.insert(e.hook());
        }
        assert_eq!(crate::task::events::TASK_COMPLETE_HOOK, hn::HookKind::OnTaskComplete);
        seen.insert(crate::task::events::TASK_COMPLETE_HOOK);
        assert_eq!(seen.len(), 10);
        assert_eq!(seen, hn::HookKind::ALL.into_iter().collect());
    }

    /// The JSON schema's hooks enum lists all twenty names and equals the Rust list.
    #[test]
    fn manifest_schema_hooks_enum_equals_the_twenty_names() {
        let schema: serde_json::Value = serde_json::from_str(include_str!(
            "../../../proto/schemas/manifest-capability.schema.json"
        ))
        .unwrap();
        let in_schema: Vec<&str> = schema["properties"]["hooks"]["items"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(in_schema.len(), 20);
        let in_schema: std::collections::BTreeSet<&str> = in_schema.into_iter().collect();
        let known: std::collections::BTreeSet<&str> = kubeclaw_store::hook_names::all_names()
            .into_iter()
            .collect();
        assert_eq!(in_schema, known);
        let in_config: std::collections::BTreeSet<&str> = schema["properties"]["hook_config"]["propertyNames"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(in_config, known, "hook_config propertyNames lists the same twenty names");
        for h in &known {
            let m = serde_json::json!({
                "name": "c", "image": format!("r.example/c@sha256:{}", "0".repeat(64)),
                "endpoint": "http://c:8080/mcp", "credentials": [], "hooks": [h]
            });
            assert!(
                kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::ManifestCapability, &m)
                    .is_ok(),
                "{h}"
            );
        }
    }

    #[test]
    fn unknown_hooks_accepts_every_known_name_and_rejects_anything_else() {
        let all: Vec<String> = kubeclaw_store::hook_names::all_names()
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(unknown_hooks(&all), Vec::<String>::new());
        // Mutation that must make this fail: return `Vec::new()` unconditionally.
        assert_eq!(
            unknown_hooks(&[
                "kubeclaw/on_bogus".to_string(),
                "kubeclaw.on_bogus".to_string(),
                "kubeclaw/on_principal_deleted".to_string(),
            ]),
            vec![
                "kubeclaw/on_bogus".to_string(),
                "kubeclaw.on_bogus".to_string(),
                "kubeclaw/on_principal_deleted".to_string(),
            ]
        );
    }

    #[test]
    fn unknown_hooks_on_an_empty_slice_reports_nothing() {
        assert_eq!(unknown_hooks(&[]), Vec::<String>::new());
    }

    #[test]
    fn doubly_declared_hooks_flags_both_spellings_of_one_hook_only() {
        let v = |x: &[&str]| x.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            doubly_declared_hooks(&v(&["kubeclaw/on_attachment", "kubeclaw.on_attachment"])),
            vec!["kubeclaw.on_attachment"]
        );
        assert!(
            doubly_declared_hooks(&v(&["kubeclaw/on_attachment", "kubeclaw.on_turn_pre"]))
                .is_empty()
        );
        assert!(doubly_declared_hooks(&v(&["kubeclaw.on_attachment"])).is_empty());
    }

    #[test]
    fn unknown_allowed_entries_reports_only_ids_absent_from_the_catalog() {
        let catalog = catalog_with_a_tunnel_and_a_host_entry();
        // Positive control: every id present resolves to no unknowns.
        assert_eq!(
            unknown_allowed_entries(&["tunnel-echo".to_string()], &catalog),
            Vec::<String>::new()
        );
        assert_eq!(
            unknown_allowed_entries(&["tunnel-echo".to_string(), "typo".to_string()], &catalog),
            vec!["typo".to_string()]
        );
    }

    #[test]
    fn unknown_allowed_entries_on_an_empty_slice_reports_nothing() {
        let catalog = catalog_with_a_tunnel_and_a_host_entry();
        assert_eq!(unknown_allowed_entries(&[], &catalog), Vec::<String>::new());
    }

    #[test]
    fn mode_mismatched_allowed_entries_flags_a_non_tunnel_entry_for_a_local_channel() {
        let catalog = catalog_with_a_tunnel_and_a_host_entry();
        // Positive control: a Tunnel entry for a local channel is fine.
        assert_eq!(
            mode_mismatched_allowed_entries(&["tunnel-echo".to_string()], "local", &catalog),
            Vec::<String>::new()
        );
        // The property under test: a Host entry named by a local channel.
        assert_eq!(
            mode_mismatched_allowed_entries(&["anthropic".to_string()], "local", &catalog),
            vec!["anthropic".to_string()]
        );
    }

    #[test]
    fn mode_mismatched_allowed_entries_flags_a_tunnel_entry_for_a_brokered_channel() {
        let catalog = catalog_with_a_tunnel_and_a_host_entry();
        // Positive control: a Host entry for a brokered channel is fine.
        assert_eq!(
            mode_mismatched_allowed_entries(&["anthropic".to_string()], "brokered", &catalog),
            Vec::<String>::new()
        );
        // The property under test: a Tunnel entry named by a brokered channel.
        assert_eq!(
            mode_mismatched_allowed_entries(&["tunnel-echo".to_string()], "brokered", &catalog),
            vec!["tunnel-echo".to_string()]
        );
    }

    #[test]
    fn mode_mismatched_allowed_entries_ignores_an_id_with_no_catalog_entry() {
        // unknown_allowed_entries is the check that catches this case --
        // mode_mismatched_allowed_entries only speaks to ids that DO resolve
        // (same division of labour as tunnel_or_verify_credential_ids/
        // unknown_credential_ids, Spec deltas #1).
        let catalog = catalog_with_a_tunnel_and_a_host_entry();
        assert_eq!(
            mode_mismatched_allowed_entries(&["not-in-catalog".to_string()], "local", &catalog),
            Vec::<String>::new()
        );
    }

    #[test]
    fn mode_mismatched_allowed_entries_fails_closed_on_an_unknown_credential_mode() {
        // Controller ruling: an unknown credential_mode must not be treated
        // as permissive, even though the JSON Schema's enum already
        // prevents this value from reaching here in practice.
        let catalog = catalog_with_a_tunnel_and_a_host_entry();
        assert_eq!(
            mode_mismatched_allowed_entries(&["tunnel-echo".to_string()], "bogus-mode", &catalog),
            vec!["tunnel-echo".to_string()]
        );
        assert_eq!(
            mode_mismatched_allowed_entries(&["anthropic".to_string()], "bogus-mode", &catalog),
            vec!["anthropic".to_string()]
        );
    }

    #[test]
    fn credential_diff_for_log_is_none_unless_an_update_actually_changed_the_set() {
        // No prior row (a create): nothing to diff.
        assert_eq!(credential_diff_for_log(None, &["a".to_string()]), None);

        // Positive control: an update where the set is IDENTICAL logs nothing.
        assert_eq!(
            credential_diff_for_log(Some(&["a".to_string()]), &["a".to_string()]),
            None
        );

        // The property under test. Mutation that must make this fail:
        // drop the `if old == new { return None; }` guard.
        assert_eq!(
            credential_diff_for_log(
                Some(&["a".to_string()]),
                &["a".to_string(), "b".to_string()]
            ),
            Some((
                vec!["a".to_string()],
                vec!["a".to_string(), "b".to_string()]
            ))
        );
    }

    #[test]
    fn channel_security_posture_diff_for_log_is_none_unless_credential_mode_or_verification_actually_changed(
    ) {
        // Positive control: both fields unchanged logs nothing.
        assert_eq!(
            channel_security_posture_diff_for_log("brokered", "none", "brokered", "none"),
            None
        );

        // credential_mode alone changes.
        assert_eq!(
            channel_security_posture_diff_for_log("brokered", "none", "direct", "none"),
            Some(ChannelSecurityPostureDiff {
                old_credential_mode: "brokered".to_string(),
                new_credential_mode: "direct".to_string(),
                old_verification: "none".to_string(),
                new_verification: "none".to_string(),
            })
        );

        // The property under test. Mutation that must make this fail: drop
        // the `old_credential_mode == new_credential_mode && old_verification
        // == new_verification` guard.
        assert_eq!(
            channel_security_posture_diff_for_log("brokered", "none", "brokered", "oidc_jwt"),
            Some(ChannelSecurityPostureDiff {
                old_credential_mode: "brokered".to_string(),
                new_credential_mode: "brokered".to_string(),
                old_verification: "none".to_string(),
                new_verification: "oidc_jwt".to_string(),
            })
        );
    }

    #[test]
    fn quota_subject_error_accepts_exactly_one_of_user_or_channel_instance() {
        // Positive controls: exactly one given, either way round.
        assert_eq!(quota_subject_error(Some("alice"), None), None);
        assert_eq!(quota_subject_error(None, Some("http-1")), None);

        // The property under test. Mutation that must make this fail: only
        // check the "both" arm, or only the "neither" arm.
        assert!(quota_subject_error(None, None).is_some());
        assert!(quota_subject_error(Some("alice"), Some("http-1")).is_some());
    }

    #[test]
    fn quota_capacity_error_requires_finite_and_strictly_positive() {
        // Positive control.
        assert_eq!(quota_capacity_error(1.0), None);
        assert_eq!(quota_capacity_error(0.5), None);

        // The property under test. Mutation that must make this fail: `>=
        // 0.0` instead of `> 0.0`.
        assert!(quota_capacity_error(0.0).is_some());
        assert!(quota_capacity_error(-1.0).is_some());
        assert!(quota_capacity_error(f64::NAN).is_some());

        // I1 regression (code-quality review): `f64::INFINITY > 0.0` is
        // `true` in IEEE 754, so the bare `> 0.0` check this function used
        // to have accepted infinite capacity -- a JSON body naming a
        // huge-exponent literal (`"capacity": 1e400`) deserializes to
        // exactly this value with no parse error. Mutation that must make
        // this fail: drop the `capacity.is_finite()` conjunct.
        assert!(
            quota_capacity_error(f64::INFINITY).is_some(),
            "infinite capacity must be rejected, not silently accepted"
        );
    }

    #[test]
    fn quota_refill_error_requires_finite_and_non_negative() {
        // Positive controls: zero is a valid (if useless) refill rate.
        assert_eq!(quota_refill_error(0.0), None);
        assert_eq!(quota_refill_error(2.5), None);

        // The property under test.
        assert!(quota_refill_error(-1.0).is_some());
        assert!(quota_refill_error(f64::NAN).is_some());
        assert!(quota_refill_error(f64::INFINITY).is_some());
    }

    #[test]
    fn audit_verdict_error_accepts_allow_deny_and_absent_rejects_everything_else() {
        // Positive controls.
        assert_eq!(audit_verdict_error(None), None);
        assert_eq!(audit_verdict_error(Some("allow")), None);
        assert_eq!(audit_verdict_error(Some("deny")), None);

        // The property under test. Mutation that must make this fail:
        // dropping either literal arm, or a wildcard `Some(_) => None`.
        assert!(audit_verdict_error(Some("alow")).is_some());
        assert!(audit_verdict_error(Some("Allow")).is_some());
        assert!(audit_verdict_error(Some("")).is_some());
    }

    fn claims(v: serde_json::Value) -> IdentityClaimsDecl {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn an_empty_groups_object_is_refused_and_true_or_a_filter_is_not() {
        let empty = claims(serde_json::json!({"groups": {}}));
        let errs = identity_claims_errors(Some(&empty));
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(errs[0].contains("use true"), "{errs:?}");
        assert!(
            identity_claims_errors(Some(&claims(serde_json::json!({"groups": true})))).is_empty(),
            "control"
        );
        assert!(
            identity_claims_errors(Some(&claims(
                serde_json::json!({"groups": {"prefixes": ["a"]}})
            )))
            .is_empty(),
            "control"
        );
        assert!(identity_claims_errors(None).is_empty());
    }

    /// Table-driven pin of spec §4.6's "wider" definition.
    #[test]
    fn widening_comparison_table() {
        struct Case {
            name: &'static str,
            old: Option<serde_json::Value>,
            new: Option<serde_json::Value>,
            added: Vec<&'static str>,
        }
        let cases = vec![
            Case {
                name: "nothing to nothing",
                old: None,
                new: None,
                added: vec![],
            },
            Case {
                name: "nothing to username",
                old: None,
                new: Some(serde_json::json!({"username": true})),
                added: vec!["username"],
            },
            Case {
                name: "username to username+email",
                old: Some(serde_json::json!({"username": true})),
                new: Some(serde_json::json!({"username": true, "email": true})),
                added: vec!["email"],
            },
            Case {
                name: "email false to true",
                old: Some(serde_json::json!({"email": false})),
                new: Some(serde_json::json!({"email": true})),
                added: vec!["email"],
            },
            Case {
                name: "email true to false is narrower",
                old: Some(serde_json::json!({"email": true})),
                new: Some(serde_json::json!({"email": false})),
                added: vec![],
            },
            Case {
                name: "groups none to filtered",
                old: Some(serde_json::json!({"username": true})),
                new: Some(serde_json::json!({"username": true, "groups": {"prefixes": ["a"]}})),
                added: vec!["groups"],
            },
            Case {
                name: "groups none to all",
                old: None,
                new: Some(serde_json::json!({"groups": true})),
                added: vec!["groups"],
            },
            Case {
                name: "groups false to true",
                old: Some(serde_json::json!({"groups": false})),
                new: Some(serde_json::json!({"groups": true})),
                added: vec!["groups"],
            },
            Case {
                name: "filtered to all",
                old: Some(serde_json::json!({"groups": {"prefixes": ["a"]}})),
                new: Some(serde_json::json!({"groups": true})),
                added: vec!["groups"],
            },
            Case {
                name: "all to filtered is narrower",
                old: Some(serde_json::json!({"groups": true})),
                new: Some(serde_json::json!({"groups": {"prefixes": ["a"]}})),
                added: vec![],
            },
            Case {
                name: "prefix removed dimension",
                old: Some(serde_json::json!({"groups": {"prefixes": ["a"], "sources": ["local"]}})),
                new: Some(serde_json::json!({"groups": {"sources": ["local"]}})),
                added: vec!["groups"],
            },
            Case {
                name: "source dimension removed",
                old: Some(serde_json::json!({"groups": {"prefixes": ["a"], "sources": ["local"]}})),
                new: Some(serde_json::json!({"groups": {"prefixes": ["a"]}})),
                added: vec!["groups"],
            },
            Case {
                name: "dimension added is narrower",
                old: Some(serde_json::json!({"groups": {"prefixes": ["a"]}})),
                new: Some(serde_json::json!({"groups": {"prefixes": ["a"], "sources": ["local"]}})),
                added: vec![],
            },
            Case {
                name: "prefix added",
                old: Some(serde_json::json!({"groups": {"prefixes": ["a"]}})),
                new: Some(serde_json::json!({"groups": {"prefixes": ["a", "b"]}})),
                added: vec!["groups"],
            },
            Case {
                name: "prefix replaced counts as added",
                old: Some(serde_json::json!({"groups": {"prefixes": ["a"]}})),
                new: Some(serde_json::json!({"groups": {"prefixes": ["b"]}})),
                added: vec!["groups"],
            },
            Case {
                name: "prefix removed is narrower",
                old: Some(serde_json::json!({"groups": {"prefixes": ["a", "b"]}})),
                new: Some(serde_json::json!({"groups": {"prefixes": ["a"]}})),
                added: vec![],
            },
            Case {
                name: "source added",
                old: Some(serde_json::json!({"groups": {"sources": ["local"]}})),
                new: Some(serde_json::json!({"groups": {"sources": ["local", "oidc:*"]}})),
                added: vec!["groups"],
            },
            Case {
                name: "same declaration",
                old: Some(serde_json::json!({"username": true, "groups": {"prefixes": ["a"]}})),
                new: Some(serde_json::json!({"username": true, "groups": {"prefixes": ["a"]}})),
                added: vec![],
            },
            Case {
                name: "declaration removed",
                old: Some(serde_json::json!({"username": true})),
                new: None,
                added: vec![],
            },
            Case {
                name: "everything at once",
                old: None,
                new: Some(serde_json::json!({"username": true, "email": true, "groups": true})),
                added: vec!["username", "email", "groups"],
            },
        ];
        for c in cases {
            let old = c.old.map(claims);
            let new = c.new.map(claims);
            assert_eq!(
                widened_identity_claims(old.as_ref(), new.as_ref()),
                c.added,
                "{}",
                c.name
            );
        }
    }

    #[test]
    fn only_an_unfiltered_groups_declaration_warns() {
        let all = claims(serde_json::json!({"groups": true}));
        assert_eq!(
            identity_claims_warnings(Some(&all)),
            vec![IDENTITY_CLAIMS_UNFILTERED_WARNING.to_string()]
        );
        assert!(identity_claims_warnings(Some(&claims(
            serde_json::json!({"groups": {"prefixes": ["a"]}})
        )))
        .is_empty());
        assert!(
            identity_claims_warnings(Some(&claims(serde_json::json!({"username": true}))))
                .is_empty()
        );
        assert!(identity_claims_warnings(None).is_empty());
    }
    fn parallel_tool(requires_approval: bool, background: bool, parallel_safe: bool) -> kubeclaw_store::registry::ToolManifest {
        kubeclaw_store::registry::ToolManifest {
            name: "t".into(),
            image: format!("ex.com/t@sha256:{}", "0".repeat(64)),
            description: "d".into(),
            args_json_schema: serde_json::json!({"type": "object"}),
            credentials: vec![],
            resources: serde_json::json!({}),
            timeout_seconds: 30,
            needs_workspace: false,
            uses: Default::default(),
            identity_claims: None,
            background: background
                .then_some(kubeclaw_store::registry::BackgroundDecl { deadline_seconds: 60, reporting: false }),
            user_services: false,
            requires_approval,
            parallel_safe,
            scratch_mib: None,
            run_as: None,
            shm_mib: None,
            exec: None,
            volumes: vec![],
            network: None,
        }
    }

    #[test]
    fn parallel_safe_warnings_have_exact_texts_and_appear_only_for_the_ineffective_combinations() {
        assert!(parallel_safe_warnings(&parallel_tool(false, false, true)).is_empty(), "neither: parallel_safe takes effect");
        assert!(parallel_safe_warnings(&parallel_tool(true, true, false)).is_empty(), "not parallel_safe: nothing to ignore");
        assert_eq!(
            parallel_safe_warnings(&parallel_tool(true, false, true)),
            vec!["parallel_safe has no effect while requires_approval is true (approval-gated calls run alone)".to_string()]
        );
        assert_eq!(
            parallel_safe_warnings(&parallel_tool(false, true, true)),
            vec!["parallel_safe has no effect for a background tool (its start returns at once and tasks are created in call order)".to_string()]
        );
        assert_eq!(
            parallel_safe_warnings(&parallel_tool(true, true, true)),
            vec![PARALLEL_SAFE_APPROVAL_WARNING.to_string(), PARALLEL_SAFE_BACKGROUND_WARNING.to_string()],
            "both can appear, approval first"
        );
    }

    fn parallel_cap(parallel: &[&str], approval: &[&str]) -> kubeclaw_store::registry::CapabilityManifest {
        kubeclaw_store::registry::CapabilityManifest {
            upstream: None,
            tools: None,
            name: "c".into(),
            image: format!("ex.com/c@sha256:{}", "0".repeat(64)),
            endpoint: "https://c.caps.svc.cluster.local:8443/mcp".into(),
            credentials: vec![],
            user_credentials: vec![],
            hooks: vec![],
            hook_config: Default::default(),
            approval_tools: approval.iter().map(|s| s.to_string()).collect(),
            parallel_tools: parallel.iter().map(|s| s.to_string()).collect(),
            uses: Default::default(),
            identity_claims: None,
            workload: None,
            tool_timeouts: Default::default(),
        }
    }

    #[test]
    fn parallel_tools_warnings_follow_the_overlap_table() {
        let w = |p: &[&str], a: &[&str]| parallel_tools_warnings(&parallel_cap(p, a));
        assert_eq!(w(&["*"], &["*"]), vec!["parallel_tools item * is also in approval_tools; gated calls run alone".to_string()]);
        assert!(w(&["*"], &["send"]).is_empty(), "\"*\" beside specific approval items is a normal pattern");
        assert_eq!(w(&["send"], &["send"]), vec!["parallel_tools item send is also in approval_tools; gated calls run alone".to_string()]);
        assert_eq!(w(&["send"], &["*"]), vec!["parallel_tools item send is also in approval_tools; gated calls run alone".to_string()]);
        assert!(w(&["read"], &["send"]).is_empty());
        assert!(w(&[], &["*"]).is_empty() && w(&["a"], &[]).is_empty());
        assert_eq!(
            w(&["a", "b"], &["a", "b"]),
            vec![
                "parallel_tools item a is also in approval_tools; gated calls run alone".to_string(),
                "parallel_tools item b is also in approval_tools; gated calls run alone".to_string(),
            ],
            "one warning per overlapping item, in list order"
        );
    }

    #[test]
    fn background_warnings_name_the_ignored_timeout_and_the_ceiling_only_above_it() {
        use kubeclaw_store::registry::BackgroundDecl;
        let bg = |d| {
            Some(BackgroundDecl {
                deadline_seconds: d,
                reporting: false,
            })
        };
        assert!(
            background_warnings(None, 600).is_empty(),
            "a foreground tool warns about nothing"
        );
        assert_eq!(
            background_warnings(bg(60).as_ref(), 600),
            vec![BACKGROUND_TIMEOUT_IGNORED_WARNING.to_string()]
        );
        assert_eq!(
            background_warnings(bg(600).as_ref(), 600).len(),
            1,
            "equal to the ceiling: no ceiling warning"
        );
        assert_eq!(
            background_warnings(bg(601).as_ref(), 600),
            vec![
                BACKGROUND_TIMEOUT_IGNORED_WARNING.to_string(),
                "background.deadline_seconds 601 exceeds the operator ceiling 600; tasks will run for at most 600 seconds".to_string(),
            ]
        );
        assert_eq!(
            BACKGROUND_TIMEOUT_IGNORED_WARNING,
            "timeout_seconds is ignored for background tools (the Job runs for background.deadline_seconds)"
        );
    }

    #[test]
    fn scratch_warnings_fire_only_above_the_ceiling_and_name_both_numbers() {
        assert!(scratch_warnings(None, 2048).is_empty(), "absent warns about nothing");
        assert!(scratch_warnings(Some(1), 2048).is_empty());
        assert!(scratch_warnings(Some(2047), 2048).is_empty(), "below");
        assert!(scratch_warnings(Some(2048), 2048).is_empty(), "equal to the ceiling: no warning");
        assert_eq!(
            scratch_warnings(Some(2049), 2048),
            vec!["scratch_mib 2049 exceeds the operator ceiling 2048; the tool will get 2048 MiB".to_string()]
        );
        assert_eq!(
            scratch_warnings(Some(65536), 1),
            vec!["scratch_mib 65536 exceeds the operator ceiling 1; the tool will get 1 MiB".to_string()]
        );
    }

    #[test]
    fn shm_warnings_fire_above_the_ceiling_and_name_both_numbers() {
        let with_limit = serde_json::json!({"limits": {"memory": "2Gi"}});
        assert!(shm_warnings(None, &with_limit, 1024).is_empty(), "absent warns about nothing");
        assert!(shm_warnings(Some(1), &with_limit, 1024).is_empty());
        assert!(shm_warnings(Some(1023), &with_limit, 1024).is_empty(), "below");
        assert!(shm_warnings(Some(1024), &with_limit, 1024).is_empty(), "equal to the ceiling: no warning");
        assert_eq!(
            shm_warnings(Some(1025), &with_limit, 1024),
            vec!["shm_mib 1025 exceeds the operator ceiling 1024; the tool will get 1024 MiB".to_string()]
        );
        assert_eq!(
            shm_warnings(Some(65536), &with_limit, 1),
            vec!["shm_mib 65536 exceeds the operator ceiling 1; the tool will get 1 MiB".to_string()]
        );
    }

    #[test]
    fn shm_warnings_flag_a_missing_memory_limit_only_when_shm_mib_is_set() {
        const MSG: &str = "shm_mib is set but resources.limits.memory is not; /dev/shm pages count against the pod's memory and are bounded only by the node";
        assert_eq!(SHM_NO_MEMORY_LIMIT_WARNING, MSG);
        for (label, resources) in [
            ("empty", serde_json::json!({})),
            ("null resources", serde_json::Value::Null),
            ("no limits", serde_json::json!({"requests": {"memory": "1Gi"}})),
            ("limits without memory", serde_json::json!({"limits": {"cpu": "1"}})),
            ("null memory", serde_json::json!({"limits": {"memory": null}})),
        ] {
            assert_eq!(shm_warnings(Some(128), &resources, 1024), vec![MSG.to_string()], "{label}");
            assert!(shm_warnings(None, &resources, 1024).is_empty(), "{label}: no shm_mib, no warning");
        }
        for ok in [
            serde_json::json!({"limits": {"memory": "2Gi"}}),
            serde_json::json!({"limits": {"memory": "not-a-quantity"}}),
            serde_json::json!({"limits": {"memory": 1073741824u64}}),
        ] {
            assert!(shm_warnings(Some(128), &ok, 1024).is_empty(), "presence only, no quantity parsing: {ok}");
        }
        // Both at once: the ceiling warning first, then the memory warning.
        assert_eq!(
            shm_warnings(Some(4096), &serde_json::json!({}), 1024),
            vec![
                "shm_mib 4096 exceeds the operator ceiling 1024; the tool will get 1024 MiB".to_string(),
                MSG.to_string()
            ]
        );
    }

    #[test]
    fn egress_profile_warnings_fire_only_for_a_bound_name_with_another_image() {
        let profiles = crate::egress::EgressProfiles::parse(
            r#"{"profiles":[{"name":"scan","tools":[{"name":"nmap_scan","image":"reg/nmap@sha256:aa"}]}]}"#,
        )
        .unwrap();
        assert!(
            egress_profile_warnings("nmap_scan", "reg/nmap@sha256:aa", None, &profiles).is_empty(),
            "the bound image: nothing to warn about"
        );
        assert!(egress_profile_warnings("other", "reg/nmap@sha256:bb", None, &profiles).is_empty(), "unbound name");
        assert!(egress_profile_warnings("nmap_scan", "x", None, &crate::egress::EgressProfiles::default()).is_empty());
        assert_eq!(
            egress_profile_warnings("nmap_scan", "reg/nmap@sha256:bb", None, &profiles),
            vec![
                "tool 'nmap_scan' is bound to egress profile 'scan' with image 'reg/nmap@sha256:aa'; this \
                 registration's image differs, so calls fail with an image-mismatch error until the registration \
                 matches the operator's binding (or the operator updates the profiles file; a running coordinator picks it \
                 up within about a minute)"
                    .to_string()
            ]
        );
        let rollout = crate::egress::EgressProfiles::parse(
            r#"{"profiles":[{"name":"scan","tools":[{"name":"nmap_scan","images":["reg/nmap@sha256:aa","reg/nmap@sha256:bb"]}]}]}"#,
        )
        .unwrap();
        assert!(egress_profile_warnings("nmap_scan", "reg/nmap@sha256:bb", None, &rollout).is_empty(), "any listed image");
        let w = egress_profile_warnings("nmap_scan", "reg/nmap@sha256:cc", None, &rollout);
        assert_eq!(w.len(), 1);
        assert!(w[0].contains("with images 'reg/nmap@sha256:aa', 'reg/nmap@sha256:bb'; this"), "{}", w[0]);
    }

    #[test]
    fn egress_profile_warnings_name_a_declared_tool_without_a_binding() {
        let declared = Some(kubeclaw_store::registry::ToolNetwork::Profile);
        let profiles = crate::egress::EgressProfiles::parse(
            r#"{"profiles":[{"name":"scan","tools":[{"name":"nmap_scan","image":"reg/nmap@sha256:aa"}]}]}"#,
        )
        .unwrap();
        assert_eq!(
            egress_profile_warnings("other", "reg/x@sha256:aa", declared, &profiles),
            vec!["network is profile but no egress profile binds tool 'other'; calls will be refused until one does".to_string()]
        );
        assert!(egress_profile_warnings("nmap_scan", "reg/nmap@sha256:aa", declared, &profiles).is_empty(), "declared and bound");
        assert!(egress_profile_warnings("other", "reg/x@sha256:aa", None, &profiles).is_empty(), "undeclared and unbound");
        let w = egress_profile_warnings("nmap_scan", "reg/nmap@sha256:bb", declared, &profiles);
        assert_eq!(w.len(), 1, "declared and bound to another image: only the mismatch warning");
        assert!(w[0].contains("image-mismatch"), "{}", w[0]);
    }

    #[test]
    fn the_three_changed_messages_and_include_metadata_rules() {
        let all = hooks(&[
            "kubeclaw.on_turn_pre",
            "kubeclaw.on_turn_reply",
            "kubeclaw/on_turn_post",
            "kubeclaw.on_attachment",
            "kubeclaw.on_tool_result",
        ]);
        // accepted: the reply hook takes budget, on_error and include_text; post takes include_metadata
        for ok in [
            serde_json::json!({"kubeclaw.on_turn_reply": {"on_error": "open", "include_text": true, "budget_secs": 30}}),
            serde_json::json!({"kubeclaw.on_turn_reply": {"on_error": "closed", "budget_secs": 1}}),
            serde_json::json!({"kubeclaw.on_turn_post": {"include_metadata": true, "include_text": false}}),
        ] {
            assert_eq!(
                hook_config_errors(&all, &hc(ok.clone())),
                Vec::<String>::new(),
                "{ok}"
            );
        }
        let one = |v: serde_json::Value, want: &str| {
            assert_eq!(
                hook_config_errors(&all, &hc(v.clone())),
                vec![want.to_string()],
                "{v}"
            );
        };
        one(
            serde_json::json!({"kubeclaw.on_attachment": {"include_text": true}}),
            "hook_config include_text is only allowed on kubeclaw.on_turn_pre, kubeclaw.on_turn_reply and kubeclaw.on_turn_post, not kubeclaw.on_attachment",
        );
        one(
            serde_json::json!({"kubeclaw.on_attachment": {"on_error": "open"}}),
            "hook_config on_error is only allowed on kubeclaw.on_turn_pre, kubeclaw.on_turn_reply, kubeclaw.on_tool_result and kubeclaw.on_tool_call, not kubeclaw.on_attachment",
        );
        one(
            serde_json::json!({"kubeclaw/on_turn_post": {"on_error": "open"}}),
            "hook_config on_error is only allowed on kubeclaw.on_turn_pre, kubeclaw.on_turn_reply, kubeclaw.on_tool_result and kubeclaw.on_tool_call, not kubeclaw.on_turn_post",
        );
        for (hook, shown) in [
            ("kubeclaw.on_turn_pre", "kubeclaw.on_turn_pre"),
            ("kubeclaw.on_turn_reply", "kubeclaw.on_turn_reply"),
            ("kubeclaw.on_tool_result", "kubeclaw.on_tool_result"),
            ("kubeclaw.on_attachment", "kubeclaw.on_attachment"),
        ] {
            one(
                serde_json::json!({ hook: {"include_metadata": true} }),
                &format!("hook_config include_metadata is only allowed on kubeclaw.on_turn_post, not {shown}"),
            );
        }
        // a bad on_error value on the reply hook has the generic message
        one(
            serde_json::json!({"kubeclaw.on_turn_reply": {"on_error": "close"}}),
            "hook_config on_error must be \"open\" or \"closed\"",
        );
        // the reply hook honours the 1..=120 budget rule
        one(
            serde_json::json!({"kubeclaw.on_turn_reply": {"budget_secs": 121}}),
            "hook_config budget_secs for kubeclaw.on_turn_reply must be 1..=120",
        );
    }

    #[test]
    fn widened_include_text_covers_the_reply_hook_and_widened_include_metadata_covers_post() {
        use kubeclaw_store::hook_names::HookKind::{
            OnTurnPost as Post, OnTurnPre as Pre, OnTurnReply as Reply,
        };
        let reply = hc(serde_json::json!({"kubeclaw.on_turn_reply": {"include_text": true}}));
        let all3 = hc(serde_json::json!({
            "kubeclaw.on_turn_pre": {"include_text": true},
            "kubeclaw/on_turn_reply": {"include_text": true},
            "kubeclaw.on_turn_post": {"include_text": true},
        }));
        let none = hc(serde_json::json!({}));
        assert_eq!(widened_include_text(None, &reply), vec![Reply]);
        assert_eq!(widened_include_text(None, &all3), vec![Pre, Reply, Post]);
        assert_eq!(widened_include_text(Some(&reply), &all3), vec![Pre, Post]);
        assert!(widened_include_text(Some(&all3), &all3).is_empty());
        let meta = hc(serde_json::json!({"kubeclaw.on_turn_post": {"include_metadata": true}}));
        let meta_slash =
            hc(serde_json::json!({"kubeclaw/on_turn_post": {"include_metadata": true}}));
        let off = hc(serde_json::json!({"kubeclaw.on_turn_post": {"include_metadata": false}}));
        assert_eq!(widened_include_metadata(None, &meta), vec![Post]);
        assert_eq!(widened_include_metadata(Some(&none), &meta), vec![Post]);
        assert_eq!(widened_include_metadata(Some(&off), &meta), vec![Post]);
        assert!(widened_include_metadata(Some(&meta), &meta).is_empty());
        assert!(
            widened_include_metadata(Some(&meta), &meta_slash).is_empty(),
            "respelled, still on"
        );
        assert!(
            widened_include_metadata(Some(&meta), &off).is_empty(),
            "turning it off is not an event"
        );
        assert!(widened_include_metadata(None, &none).is_empty());
    }

    #[test]
    fn unknown_hooks_accepts_the_reply_hook_in_both_spellings() {
        assert!(unknown_hooks(&hooks(&[
            "kubeclaw.on_turn_reply",
            "kubeclaw/on_turn_reply"
        ]))
        .is_empty());
    }

    #[test]
    fn hook_config_errors_scope_is_allowed_only_on_the_four_guards() {
        for h in [
            "kubeclaw.on_attachment",
            "kubeclaw.on_turn_post",
            "kubeclaw.on_task_complete",
            "kubeclaw.on_principal_disabled",
            "kubeclaw.on_principal_enabled",
            "kubeclaw.on_principal_erased",
        ] {
            let errs = hook_config_errors(&hooks(&[h]), &hc(serde_json::json!({ h: {"scope": "all"} })));
            assert_eq!(
                errs,
                vec![format!("hook_config scope is only allowed on kubeclaw.on_turn_pre, kubeclaw.on_turn_reply, kubeclaw.on_tool_result and kubeclaw.on_tool_call, not {h}")],
                "{h}"
            );
            // "granted" is refused there too: the member itself is not allowed on a non-guard hook
            assert_eq!(hook_config_errors(&hooks(&[h]), &hc(serde_json::json!({ h: {"scope": "granted"} }))).len(), 1, "{h}");
        }
        for h in ["kubeclaw.on_turn_pre", "kubeclaw.on_tool_result", "kubeclaw.on_turn_reply", "kubeclaw.on_tool_call", "kubeclaw/on_turn_reply"] {
            for v in ["all", "granted"] {
                assert!(hook_config_errors(&hooks(&[h]), &hc(serde_json::json!({ h: {"scope": v} }))).is_empty(), "{h} {v}");
            }
        }
    }

    #[test]
    fn hook_config_errors_own_runs_table() {
        for h in ["kubeclaw.on_tool_call", "kubeclaw.on_tool_result", "kubeclaw/on_tool_call", "kubeclaw/on_tool_result"] {
            assert!(hook_config_errors(&hooks(&[h]), &hc(serde_json::json!({ h: {"scope": "own_runs"} }))).is_empty(), "{h}");
        }
        for h in ["kubeclaw.on_turn_pre", "kubeclaw.on_turn_reply"] {
            let errs = hook_config_errors(&hooks(&[h]), &hc(serde_json::json!({ h: {"scope": "own_runs"} })));
            assert_eq!(
                errs,
                vec![format!("hook_config scope own_runs is only allowed on kubeclaw.on_tool_call and kubeclaw.on_tool_result, not {h}")],
                "{h}"
            );
        }
        for h in ["kubeclaw.on_attachment", "kubeclaw.on_turn_post", "kubeclaw.on_task_complete", "kubeclaw.on_principal_disabled"] {
            let errs = hook_config_errors(&hooks(&[h]), &hc(serde_json::json!({ h: {"scope": "own_runs"} })));
            assert_eq!(
                errs,
                vec![format!("hook_config scope is only allowed on kubeclaw.on_turn_pre, kubeclaw.on_turn_reply, kubeclaw.on_tool_result and kubeclaw.on_tool_call, not {h}")],
                "{h}"
            );
        }
        let errs = hook_config_errors(&hooks(&["kubeclaw.on_tool_call"]), &hc(serde_json::json!({"kubeclaw.on_tool_call": {"scope": "bogus"}})));
        assert_eq!(errs, vec!["hook_config scope must be \"granted\", \"all\" or \"own_runs\"".to_string()]);
    }

    #[test]
    fn own_runs_adds_no_mandatory_warning_and_no_log() {
        let own = hc(serde_json::json!({"kubeclaw.on_tool_call": {"scope": "own_runs"}}));
        let all = hc(serde_json::json!({"kubeclaw.on_tool_call": {"scope": "all"}}));
        let h = vec!["kubeclaw.on_tool_call".to_string()];
        assert!(newly_mandatory_hooks(None, &h, &own).is_empty());
        assert!(newly_mandatory_hooks(Some((&h, &all)), &h, &own).is_empty(), "all to own_runs is no event");
        assert_eq!(newly_mandatory_hooks(Some((&h, &own)), &h, &all).len(), 1, "own_runs to all is");
    }

    #[test]
    fn hook_config_errors_scope_values() {
        for bad in ["All", "everyone", "", " all", "ALL"] {
            let errs = hook_config_errors(
                &hooks(&["kubeclaw.on_turn_pre"]),
                &hc(serde_json::json!({"kubeclaw.on_turn_pre": {"scope": bad}})),
            );
            assert_eq!(errs, vec!["hook_config scope must be \"granted\", \"all\" or \"own_runs\"".to_string()], "{bad:?}");
        }
        // a scope entry for an undeclared hook is the existing "does not declare" error, nothing more
        let errs = hook_config_errors(&hooks(&[]), &hc(serde_json::json!({"kubeclaw.on_turn_pre": {"scope": "all"}})));
        assert_eq!(errs, vec!["hook_config configures kubeclaw.on_turn_pre, which `hooks` does not declare".to_string()]);
    }

    #[test]
    fn mandatory_guard_user_credentials_conflict_message_and_code() {
        let h = hooks(&["kubeclaw.on_tool_call"]);
        let all = hc(serde_json::json!({"kubeclaw.on_tool_call": {"scope": "all"}}));
        let want = "capability g declares user_credentials and a mandatory (scope all) guard hook; a mandatory guard never receives user credentials";
        assert_eq!(mandatory_user_credentials_conflict("g", &h, &all, &["gh".to_string()]).as_deref(), Some(want), "ANY effective all guard conflicts");
        assert_eq!(mandatory_user_credentials_conflict("g", &h, &all, &[]), None, "no user_credentials, no conflict");
        let granted = hc(serde_json::json!({"kubeclaw.on_tool_call": {"scope": "granted"}}));
        assert_eq!(mandatory_user_credentials_conflict("g", &h, &granted, &["gh".to_string()]), None);
        // an all entry for a hook the manifest does not declare is not effective
        assert_eq!(mandatory_user_credentials_conflict("g", &hooks(&["kubeclaw.on_turn_pre"]), &all, &["gh".to_string()]), None);
    }

    #[test]
    fn mandatory_scope_warnings_exact_text() {
        let h = hooks(&["kubeclaw.on_turn_reply", "kubeclaw/on_tool_call"]);
        let both = hc(serde_json::json!({"kubeclaw.on_turn_reply": {"scope": "all"}, "kubeclaw.on_tool_call": {"scope": "all"}}));
        let none: Option<&kubeclaw_store::registry::IdentityClaimsDecl> = None;
        let uses = kubeclaw_store::registry::Uses::default();
        assert_eq!(
            mandatory_scope_warnings("g", &h, &both, none, &uses),
            vec![
                "hook kubeclaw.on_tool_call is mandatory for all principals, including anonymous and unverified-channel senders".to_string(),
                "hook kubeclaw.on_turn_reply is mandatory for all principals, including anonymous and unverified-channel senders".to_string(),
            ],
            "one per effective all hook, in HookKind::ALL order, dotted names even for a slash-declared hook"
        );
        let claims: kubeclaw_store::registry::IdentityClaimsDecl = serde_json::from_value(serde_json::json!({"username": true})).unwrap();
        let llm = kubeclaw_store::registry::Uses { llm: true, ..Default::default() };
        let one = hc(serde_json::json!({"kubeclaw.on_turn_reply": {"scope": "all"}}));
        assert_eq!(
            mandatory_scope_warnings("g", &hooks(&["kubeclaw.on_turn_reply"]), &one, Some(&claims), &llm),
            vec![
                "hook kubeclaw.on_turn_reply is mandatory for all principals, including anonymous and unverified-channel senders".to_string(),
                "identity_claims disclose the declared username/email/groups of all principals on verified channels to capability g (hook kubeclaw.on_turn_reply has scope all)".to_string(),
                "hook kubeclaw.on_turn_reply is mandatory and capability g declares uses: its own gateway calls run as svc:g, which must exist and be active or the guard fails per its on_error".to_string(),
            ]
        );
        // an empty identity_claims declaration discloses nothing, so it adds no line; granted adds none at all
        let empty: kubeclaw_store::registry::IdentityClaimsDecl = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(mandatory_scope_warnings("g", &hooks(&["kubeclaw.on_turn_reply"]), &one, Some(&empty), &uses).len(), 1);
        let granted = hc(serde_json::json!({"kubeclaw.on_turn_reply": {"scope": "granted"}}));
        assert!(mandatory_scope_warnings("g", &hooks(&["kubeclaw.on_turn_reply"]), &granted, Some(&claims), &llm).is_empty());
    }

    #[test]
    fn kind_only_declaration_does_not_trigger_the_username_email_groups_warning() {
        let h = hooks(&["kubeclaw.on_turn_reply"]);
        let one = hc(serde_json::json!({"kubeclaw.on_turn_reply": {"scope": "all"}}));
        let uses = kubeclaw_store::registry::Uses::default();
        let kind_only: kubeclaw_store::registry::IdentityClaimsDecl =
            serde_json::from_value(serde_json::json!({"conversation_kind": true})).unwrap();
        assert_eq!(
            mandatory_scope_warnings("g", &h, &one, Some(&kind_only), &uses),
            vec!["hook kubeclaw.on_turn_reply is mandatory for all principals, including anonymous and unverified-channel senders".to_string()],
            "no username/email/groups disclosure text for a kind-only declaration"
        );
        // positive control: the same declaration plus a username does print it
        let with_user: kubeclaw_store::registry::IdentityClaimsDecl =
            serde_json::from_value(serde_json::json!({"conversation_kind": true, "username": true})).unwrap();
        assert_eq!(mandatory_scope_warnings("g", &h, &one, Some(&with_user), &uses).len(), 2);
    }

    #[test]
    fn newly_mandatory_hooks_is_an_event_only_when_a_hook_becomes_all() {
        use kubeclaw_store::hook_names::HookKind;
        let h = hooks(&["kubeclaw.on_turn_reply"]);
        let all = hc(serde_json::json!({"kubeclaw.on_turn_reply": {"scope": "all"}}));
        let granted = hc(serde_json::json!({"kubeclaw.on_turn_reply": {"scope": "granted"}}));
        assert_eq!(newly_mandatory_hooks(None, &h, &all), vec![HookKind::OnTurnReply], "a new capability");
        assert_eq!(newly_mandatory_hooks(Some((&h, &granted)), &h, &all), vec![HookKind::OnTurnReply], "granted -> all");
        assert!(newly_mandatory_hooks(Some((&h, &all)), &h, &all).is_empty(), "an identical re-put is not an event");
        let slash = hooks(&["kubeclaw/on_turn_reply"]);
        assert!(newly_mandatory_hooks(Some((&h, &all)), &slash, &all).is_empty(), "a respelling is not an event");
        assert!(newly_mandatory_hooks(Some((&h, &all)), &h, &granted).is_empty(), "narrowing is not an event");
        assert!(newly_mandatory_hooks(None, &h, &granted).is_empty());
    }

    #[test]
    fn hook_config_errors_scope_on_observer_checks_kind_before_value_and_both_spellings_stop_at_twice() {
        // an unknown value on an observer hook reports only the kind error (kind is checked first)
        let errs = hook_config_errors(&hooks(&["kubeclaw.on_attachment"]), &hc(serde_json::json!({"kubeclaw.on_attachment": {"scope": "everyone"}})));
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(errs[0].starts_with("hook_config scope is only allowed on"), "{errs:?}");
        // both spellings of one hook: the second is refused as "twice" before any per-field check, so its scope is never judged
        let errs = hook_config_errors(
            &hooks(&["kubeclaw.on_turn_pre"]),
            &hc(serde_json::json!({"kubeclaw.on_turn_pre": {"scope": "all"}, "kubeclaw/on_turn_pre": {"scope": "bogus"}})),
        );
        assert_eq!(errs, vec!["hook_config configures kubeclaw.on_turn_pre twice (once per spelling); configure each hook once".to_string()]);
    }
}

#[cfg(test)]
mod workload_tests {
    use super::*;
    use kubeclaw_store::registry::WorkloadDecl;

    fn wl(ns: &str) -> WorkloadDecl {
        WorkloadDecl {
            namespace: ns.into(),
            service_account: "sa".into(),
        }
    }

    #[test]
    fn endpoint_errors_matrix() {
        let w = wl("ns");
        let host_rule =
            |_got: &str| "endpoint host must be exactly <service>.ns.svc.cluster.local".to_string();
        // Accepted (workload): any port, any path, https, a missing port, an uppercase host.
        for ok in [
            "http://x.ns.svc.cluster.local:8080/mcp",
            "https://x.ns.svc.cluster.local/mcp",
            "http://x.ns.svc.cluster.local",
            "http://x.ns.svc.cluster.local:1/a/b?c=d#e",
            "http://X.NS.SVC.CLUSTER.LOCAL/mcp",
        ] {
            assert_eq!(endpoint_errors(ok, Some(&w)), Vec::<String>::new(), "{ok}");
        }
        // Refused (workload), with the exact message.
        for (bad, want) in [
            ("http://x.ns.svc/mcp", vec![host_rule("x.ns.svc")]),
            ("http://x/mcp", vec![host_rule("x")]),
            ("http://x.ns/mcp", vec![host_rule("x.ns")]),
            // (the `url` crate keeps the trailing dot of an FQDN; if a future version strips it this row moves to the accepted list)
            (
                "http://x.ns.svc.cluster.local./mcp",
                vec![host_rule("x.ns.svc.cluster.local.")],
            ),
            (
                "http://a.x.ns.svc.cluster.local/mcp",
                vec![host_rule("a.x.ns.svc.cluster.local")],
            ),
            (
                "http://x.ns.svc.cluster.local.attacker.example/mcp",
                vec![host_rule("x.ns.svc.cluster.local.attacker.example")],
            ),
            (
                "http://x.ns.svc.cluster.local%2eattacker.example/mcp",
                vec![host_rule("x.ns.svc.cluster.local.attacker.example")],
            ),
            (
                "http://x.other.svc.cluster.local/mcp",
                vec![host_rule("x.other.svc.cluster.local")],
            ),
            (
                "http://ns.svc.cluster.local/mcp",
                vec![host_rule("ns.svc.cluster.local")],
            ),
            (
                "http://u:p@x.ns.svc.cluster.local/mcp",
                vec!["endpoint must not contain userinfo".to_string()],
            ),
            (
                "http://u@x.ns.svc.cluster.local/mcp",
                vec!["endpoint must not contain userinfo".to_string()],
            ),
            (
                "http://10.0.0.5/mcp",
                vec!["endpoint host must be the service's DNS name, not an IP address".to_string()],
            ),
            (
                "http://[::1]:80/mcp",
                vec!["endpoint host must be the service's DNS name, not an IP address".to_string()],
            ),
            (
                "ftp://x.ns.svc.cluster.local/mcp",
                vec!["endpoint scheme must be http or https".to_string()],
            ),
            (
                "ws://x.ns.svc.cluster.local/mcp",
                vec!["endpoint scheme must be http or https".to_string()],
            ),
            (
                "http://:8080/mcp",
                vec!["endpoint is not a valid URL".to_string()],
            ),
            (
                "x.ns.svc.cluster.local",
                vec!["endpoint is not a valid URL".to_string()],
            ),
            ("", vec!["endpoint is not a valid URL".to_string()]),
        ] {
            assert_eq!(endpoint_errors(bad, Some(&w)), want, "{bad}");
        }
        // Fuzz-found url-crate edge cases (final review): none may smuggle a different dial host past the exact match.
        for ok in [
            // `\` and `#` end the authority in a special-scheme URL: the host is unchanged, the rest is path/fragment.
            "http://x.ns.svc.cluster.local\\@evil.example/mcp",
            "http://x.ns.svc.cluster.local#@evil.example/mcp",
        ] {
            assert_eq!(endpoint_errors(ok, Some(&w)), Vec::<String>::new(), "{ok}");
            let url = reqwest::Url::parse(ok).unwrap();
            assert_eq!(url.host_str(), Some("x.ns.svc.cluster.local"), "{ok}");
            assert!(
                url.username().is_empty() && url.password().is_none(),
                "{ok}"
            );
        }
        for (bad, want) in [
            // Tab and newline are stripped by the parser, which makes the host longer (not shorter).
            (
                "http://x.ns.svc.cluster.local\t.evil.example/mcp",
                vec![host_rule("x.ns.svc.cluster.local.evil.example")],
            ),
            (
                "http://x.ns.svc.cluster.local\n.evil.example/mcp",
                vec![host_rule("x.ns.svc.cluster.local.evil.example")],
            ),
            // IDNA maps U+FF0E / U+3002 to an ASCII dot.
            (
                "http://x.ns.svc.cluster.local\u{FF0E}evil.example/mcp",
                vec![host_rule("x.ns.svc.cluster.local.evil.example")],
            ),
            (
                "http://x.ns.svc.cluster.local\u{3002}evil.example/mcp",
                vec![host_rule("x.ns.svc.cluster.local.evil.example")],
            ),
            // Short IPv4 forms are IP literals.
            (
                "http://0x7f.1/mcp",
                vec!["endpoint host must be the service's DNS name, not an IP address".to_string()],
            ),
            // A percent-encoded `@` decodes into the host, a forbidden host code point.
            (
                "http://evil%40x.ns.svc.cluster.local/mcp",
                vec!["endpoint is not a valid URL".to_string()],
            ),
        ] {
            assert_eq!(endpoint_errors(bad, Some(&w)), want, "{bad}");
        }
        // A scheme error AND a host error are both reported ("return every failing message").
        assert_eq!(endpoint_errors("ftp://x/mcp", Some(&w)).len(), 2);
        // `file:` has no host at all.
        assert!(endpoint_errors("file:///etc/passwd", Some(&w)).len() >= 2);
        // Legacy (no workload): ONLY the scheme rule (SD5); any host, userinfo and IP literals are accepted.
        for ok in [
            "http://capability-echo:8080/mcp",
            "https://anywhere.example/mcp",
            "http://u:p@legacy/mcp",
            "http://10.1.2.3:80/mcp",
            "http://x.other.svc.cluster.local/mcp",
        ] {
            assert_eq!(endpoint_errors(ok, None), Vec::<String>::new(), "{ok}");
        }
        assert_eq!(
            endpoint_errors("ftp://legacy/mcp", None),
            vec!["endpoint scheme must be http or https".to_string()]
        );
        assert_eq!(
            endpoint_errors("nonsense", None),
            vec!["endpoint is not a valid URL".to_string()]
        );
    }

    #[test]
    fn workload_warnings_only_name_a_non_active_principal() {
        assert!(workload_warnings("docs", Some("active")).is_empty());
        assert!(
            workload_warnings("docs", None).is_empty(),
            "no principal row: the put creates it, nothing to warn about"
        );
        assert_eq!(
            workload_warnings("docs", Some("disabled")),
            vec!["service principal svc:docs is disabled; run `kubeclaw-admin user enable svc:docs` before the capability can exchange".to_string()]
        );
        // A status this code does not know is reported without claiming it is "disabled".
        let other = workload_warnings("docs", Some("suspended"));
        assert_eq!(other.len(), 1);
        assert!(
            other[0].contains("\"suspended\"")
                && !other[0].contains("disabled")
                && !other[0].contains("user enable"),
            "{other:?}"
        );
    }

    #[test]
    fn unknown_credential_ids_excluding_services_lets_operator_service_names_through() {
        let catalog = Catalog::default();
        let services: std::collections::HashSet<String> = ["crm".to_string()].into();
        let ids = vec!["crm".to_string(), "nope".to_string()];
        assert_eq!(
            unknown_credential_ids_excluding_services(&ids, &catalog, &services),
            vec!["nope".to_string()]
        );
        assert_eq!(
            unknown_credential_ids_excluding_services(&ids, &catalog, &Default::default()),
            ids
        );
    }

    #[test]
    fn user_services_needs_a_string_service_property() {
        assert!(user_services_schema_error(
            &serde_json::json!({"properties": {"service": {"type": "string"}}})
        )
        .is_none());
        for bad in [
            serde_json::json!({}),
            serde_json::json!({"properties": {}}),
            serde_json::json!({"properties": {"service": {}}}),
            serde_json::json!({"properties": {"service": {"type": "array"}}}),
            serde_json::json!({"properties": "service"}),
        ] {
            assert!(user_services_schema_error(&bad).is_some(), "{bad}");
        }
    }

    fn tools_manifest(allow: Option<&[&str]>, pins: &[(&str, &str)], descriptions: &[(&str, &str)], approval: &[&str], parallel: &[&str]) -> CapabilityManifest {
        let mut m = CapabilityManifest {
            name: "c".into(),
            image: format!("ghcr.io/kubeclaw/c@sha256:{}", "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"),
            endpoint: "http://c.test/mcp".into(),
            credentials: vec![],
            user_credentials: vec![],
            hooks: vec![],
            hook_config: Default::default(),
            approval_tools: approval.iter().map(|s| s.to_string()).collect(),
            parallel_tools: parallel.iter().map(|s| s.to_string()).collect(),
            upstream: None,
            tools: None,
            uses: Default::default(),
            identity_claims: None,
            workload: None,
            tool_timeouts: Default::default(),
        };
        m.tools = Some(kubeclaw_store::registry::ToolPolicy {
            allow: allow.map(|a| a.iter().map(|s| s.to_string()).collect()),
            pins: pins.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            descriptions: descriptions.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        });
        m
    }

    #[test]
    fn tools_errors_name_the_first_offender_in_name_order_pins_before_descriptions() {
        let p = "a".repeat(64);
        let m = tools_manifest(Some(&["a"]), &[("zz", &p), ("b", &p), ("a", &p)], &[("c", "x")], &[], &[]);
        assert_eq!(tools_errors(&m).unwrap(), "tools.pins names b, which tools.allow does not list");
        let m = tools_manifest(Some(&["a"]), &[("a", &p)], &[("y", "x"), ("c", "x")], &[], &[]);
        assert_eq!(tools_errors(&m).unwrap(), "tools.descriptions names c, which tools.allow does not list");
        let m = tools_manifest(Some(&["a", "b"]), &[("a", &p)], &[("b", "x")], &[], &[]);
        assert_eq!(tools_errors(&m), None, "positive control: both listed");
        let m = tools_manifest(None, &[("anything", &p)], &[("else", "x")], &[], &[]);
        assert_eq!(tools_errors(&m), None, "with no allow the knobs are orthogonal (pins alone admit unpinned tools)");
        let m = tools_manifest(Some(&[]), &[("a", &p)], &[], &[], &[]);
        assert_eq!(tools_errors(&m).unwrap(), "tools.pins names a, which tools.allow does not list", "allow: [] lists nothing");
        let mut none = tools_manifest(None, &[], &[], &[], &[]);
        none.tools = None;
        assert_eq!(tools_errors(&none), None);
    }

    #[test]
    fn allow_warnings_cover_approval_and_parallel_items_the_allow_list_excludes() {
        let m = tools_manifest(Some(&["a"]), &[], &[], &["a", "b", "*"], &["c", "*", "a"]);
        assert_eq!(
            tools_allow_warnings(&m),
            vec![
                "approval_tools item b names a tool that tools.allow excludes".to_string(),
                "parallel_tools item c names a tool that tools.allow excludes".to_string(),
            ],
            "`*` is not a name; listed names do not warn"
        );
        let m = tools_manifest(None, &[], &[], &["b"], &["c"]);
        assert!(tools_allow_warnings(&m).is_empty(), "no allow, no warning");
        let m = tools_manifest(Some(&[]), &[], &[], &["b"], &[]);
        assert_eq!(tools_allow_warnings(&m), vec!["approval_tools item b names a tool that tools.allow excludes".to_string()]);
    }

    fn surface(partial: bool, entries: &[(&str, &str, &str, Option<&str>)]) -> crate::capability::tool_policy::ToolSurface {
        crate::capability::tool_policy::ToolSurface {
            partial,
            tools: entries
                .iter()
                .map(|(n, sha, status, reason)| crate::capability::tool_policy::SurfaceEntry {
                    name: n.to_string(),
                    sha256: sha.to_string(),
                    status: status.to_string(),
                    reason: reason.map(str::to_string),
                    description: String::new(),
                    title: None,
                    annotations: None,
                })
                .collect(),
        }
    }

    #[test]
    fn surface_warnings_follow_the_spec_texts_and_skip_an_absent_or_partial_surface() {
        let pin = "a".repeat(64);
        let real = "b".repeat(64);
        let m = tools_manifest(Some(&["echo", "gone"]), &[("echo", &pin), ("missing", &pin)], &[("echo", "t"), ("nope", "t")], &[], &[]);
        let s = surface(false, &[("echo", &real, "admitted", None), ("rich", &real, "dropped", Some("not_allowed"))]);
        assert_eq!(
            tools_surface_warnings(m.tools.as_ref(), Some(&s)),
            vec![
                "tools.allow names gone, which the last listing does not contain".to_string(),
                format!("tools.pins.echo does not match the last listing ({real})"),
                "tools.pins.missing names a tool the last listing does not contain".to_string(),
                "tools.descriptions.nope names a tool the last listing does not contain".to_string(),
            ],
            "allow, then pins in name order (echo before missing), then descriptions; the two pin warnings are mutually exclusive per name"
        );
        assert!(tools_surface_warnings(m.tools.as_ref(), None).is_empty(), "no surface: no warnings");
        let partial = surface(true, &[]);
        assert!(tools_surface_warnings(m.tools.as_ref(), Some(&partial)).is_empty(), "a partial surface: no warnings");
        // A dropped entry still counts as contained; a matching pin does not warn.
        let m2 = tools_manifest(Some(&["rich"]), &[("rich", &real)], &[], &[], &[]);
        assert!(tools_surface_warnings(m2.tools.as_ref(), Some(&s)).is_empty());
        assert!(tools_surface_warnings(None, Some(&s)).is_empty());
    }

    fn with_timeouts(allow: Option<&[&str]>, timeouts: &[(&str, u32)]) -> CapabilityManifest {
        let mut m = tools_manifest(allow, &[], &[], &[], &[]);
        m.tool_timeouts = timeouts.iter().map(|(k, v)| (k.to_string(), *v)).collect();
        m
    }

    #[test]
    fn tool_timeouts_errors_name_the_first_key_allow_omits() {
        let m = with_timeouts(Some(&["a"]), &[("b", 5), ("a", 5), ("c", 5)]);
        assert_eq!(tool_timeouts_errors(&m).unwrap(), "tool_timeouts names b, which tools.allow does not list");
        let m = with_timeouts(Some(&["a", "b"]), &[("b", 5), ("a", 5)]);
        assert_eq!(tool_timeouts_errors(&m), None, "positive control: all listed");
        let m = with_timeouts(None, &[("anything", 5)]);
        assert_eq!(tool_timeouts_errors(&m), None, "no allow: nothing to check against");
        let mut m = with_timeouts(None, &[("anything", 5)]);
        m.tools = None;
        assert_eq!(tool_timeouts_errors(&m), None, "no tools member at all");
        let m = with_timeouts(Some(&["a"]), &[]);
        assert_eq!(tool_timeouts_errors(&m), None, "empty");
        let m = with_timeouts(Some(&[]), &[("a", 5)]);
        assert_eq!(tool_timeouts_errors(&m).unwrap(), "tool_timeouts names a, which tools.allow does not list", "allow: [] lists nothing");
    }

    #[test]
    fn tool_timeouts_warning_texts() {
        let real = "b".repeat(64);
        let m = with_timeouts(None, &[("slow", 500), ("fast", 120), ("gone", 60)]);
        let s = surface(false, &[("slow", &real, "admitted", None), ("fast", &real, "admitted", None)]);
        assert_eq!(
            tool_timeouts_warnings(&m, 120, Some(&s)),
            vec![
                "tool_timeouts.gone names a tool the last listing does not contain".to_string(),
                "tool_timeouts.slow is 500 s, above the operator ceiling 120 s; calls are limited to 120 s".to_string(),
            ],
            "name order per name: the over-ceiling and the missing-tool warnings; 120 is not above a 120 ceiling"
        );
        assert_eq!(
            tool_timeouts_warnings(&m, 600, None),
            Vec::<String>::new(),
            "value under the ceiling and no surface: nothing"
        );
        assert_eq!(tool_timeouts_warnings(&m, 120, None).len(), 1, "no surface: only the ceiling warning");
        let partial = surface(true, &[]);
        assert_eq!(tool_timeouts_warnings(&m, 600, Some(&partial)), Vec::<String>::new(), "a partial surface proves nothing");
        let none = with_timeouts(None, &[]);
        assert!(tool_timeouts_warnings(&none, 120, Some(&s)).is_empty());
    }

    #[test]
    fn tool_timeouts_upstream_warning_appears_once_and_only_with_timeouts() {
        let up = "tool_timeouts on an upstream capability: the broker cuts a call that sends no data for 60 s; send progress notifications at least that often";
        let mut m = with_timeouts(None, &[("a", 300), ("b", 300)]);
        m.upstream = Some(kubeclaw_store::registry::Upstream { credential: "gh".to_string() });
        assert_eq!(tool_timeouts_warnings(&m, 3600, None), vec![up.to_string()]);
        let mut empty = with_timeouts(None, &[]);
        empty.upstream = m.upstream.clone();
        assert!(tool_timeouts_warnings(&empty, 3600, None).is_empty(), "nothing declared, nothing to warn about");
    }
}

#[cfg(test)]
mod agent_profile_tests {
    use super::*;
    use serde_json::json;

    fn limits() -> AgentLimits {
        AgentLimits { coordinator_model: "m".into(), allowed_models: vec!["ok".into()], max_output_tokens: 100, thinking_budget_tokens: Some(2000), max_iterations: 25 }
    }
    fn fields(name: &str, body: serde_json::Value) -> Vec<&'static str> {
        agent_profile_errors(name, &body, &limits()).into_iter().map(|(f, _)| f).collect()
    }
    fn good() -> serde_json::Value {
        json!({"description": "d", "system_prompt": "s", "tools": ["*"]})
    }

    #[test]
    fn a_minimal_and_a_full_profile_are_valid() {
        assert!(fields("p", good()).is_empty());
        let full = json!({"name": "p", "description": "d", "system_prompt": "s", "model": "ok", "tools": ["a__*", "t"],
            "max_iterations": 25, "max_output_tokens": 100, "timeout_secs": 10, "default_deadline_secs": 86400, "modes": "both"});
        assert!(fields("p", full).is_empty());
        assert!(fields("a_b1", good()).is_empty());
    }

    #[test]
    fn profile_max_iterations_bound_follows_the_ceiling() {
        let with = |n: i64, ceiling: u32| {
            let mut b = good();
            b["max_iterations"] = json!(n);
            agent_profile_errors("p", &b, &AgentLimits { max_iterations: ceiling, ..limits() })
        };
        assert_eq!(with(26, 25), vec![("max_iterations", "max_iterations must be an integer from 1 to 25".to_string())]);
        assert!(with(25, 25).is_empty());
        assert!(with(100, 100).is_empty());
        assert_eq!(with(101, 100), vec![("max_iterations", "max_iterations must be an integer from 1 to 100".to_string())]);
        assert_eq!(with(51, 50)[0].1, "max_iterations must be an integer from 1 to 50");
        assert!(with(0, 25)[0].1.ends_with("from 1 to 25"));
    }

    #[test]
    fn a_routed_model_is_accepted_through_the_allow_list_and_the_refusal_names_the_routes() {
        let mut b = good();
        b["model"] = json!("routed-model");
        assert_eq!(fields("p", b.clone()), vec!["model"], "not allowed until it is on the list");
        let l = AgentLimits { allowed_models: vec!["ok".into(), "routed-model".into()], ..limits() };
        assert!(agent_profile_errors("p", &b, &l).is_empty());
        b["model"] = json!("nope");
        let errs = agent_profile_errors("p", &b, &l);
        assert_eq!(
            errs[0].1,
            "model is neither the coordinator model, nor in KUBECLAW_GATEWAY_ALLOWED_MODELS, nor routed in KUBECLAW_MODEL_ROUTES, nor named in KUBECLAW_MODEL_FALLBACKS"
        );
    }

    #[test]
    fn a_model_named_only_as_a_fallback_primary_or_target_is_accepted_through_the_allow_list() {
        // `profile_allowed_models` appends `LlmRouting::models()` to the gateway list; with no gateway list it is that list.
        let routing = crate::llm::routing_config::LlmRouting::default()
            .with_fallbacks(Some(std::ffi::OsStr::new("primary-only=target-only")))
            .unwrap();
        let l = AgentLimits { allowed_models: routing.models(), ..limits() };
        for m in ["primary-only", "target-only"] {
            let mut b = good();
            b["model"] = json!(m);
            assert!(agent_profile_errors("p", &b, &l).is_empty(), "{m}");
        }
    }

    #[test]
    fn each_rule_names_its_field() {
        let mut b = good();
        b["description"] = json!("tab\there");
        assert_eq!(fields("p", b), vec!["description"]);
        let mut b = good();
        b["model"] = json!("nope");
        assert_eq!(fields("p", b), vec!["model"]);
        let mut b = good();
        b["max_output_tokens"] = json!(101);
        assert_eq!(fields("p", b), vec!["max_output_tokens"]);
        let mut b = good();
        b["tools"] = json!([1]);
        assert_eq!(fields("p", b), vec!["tools"]);
        assert_eq!(fields("A", good()), vec!["name"]);
        assert_eq!(fields("p", json!([])), vec!["body"]);
    }

    #[test]
    fn thinking_budget_matrix() {
        let t = |v: serde_json::Value, max: Option<i64>| {
            let mut b = good();
            b["thinking_budget_tokens"] = v;
            if let Some(m) = max {
                b["max_output_tokens"] = json!(m);
            }
            let l = AgentLimits { max_output_tokens: 8000, thinking_budget_tokens: None, ..limits() };
            agent_profile_errors("p", &b, &l).into_iter().map(|(f, _)| f).collect::<Vec<_>>()
        };
        let ok: Vec<&str> = vec![];
        let bad = vec!["thinking_budget_tokens"];
        assert_eq!(t(json!(null), None), ok);
        assert!(fields("p", good()).is_empty(), "absent is fine");
        assert_eq!(t(json!(0), None), ok);
        assert_eq!(t(json!(1024), None), ok);
        assert_eq!(t(json!(7999), None), ok);
        for v in [json!(-1), json!(1), json!(1023), json!(8000), json!(9000), json!(1024.5), json!("2000"), json!(true), json!([]), json!(1e3)] {
            assert_eq!(t(v.clone(), None), bad, "{v}");
        }
        // The profile's own max output tokens narrows the bound; the deployment limit caps a larger one.
        assert_eq!(t(json!(2000), Some(2000)), bad);
        assert_eq!(t(json!(1999), Some(2000)), ok);
        assert_eq!(t(json!(1024), Some(1024)), bad);
        // An invalid max_output_tokens (reported on its own field) falls back to the deployment limit for this bound.
        assert_eq!(t(json!(2000), Some(0)), vec!["max_output_tokens"]);
    }

    #[test]
    fn thinking_budget_message_has_no_impossible_range() {
        let msg = |max: i64| {
            let mut b = good();
            b["thinking_budget_tokens"] = json!(2000);
            b["max_output_tokens"] = json!(max);
            agent_profile_errors("p", &b, &AgentLimits { max_output_tokens: 8000, thinking_budget_tokens: None, ..limits() })
                .into_iter()
                .find(|(f, _)| *f == "thinking_budget_tokens")
                .map(|(_, m)| m)
                .unwrap()
        };
        for max in [1, 1024] {
            let m = msg(max);
            assert!(m.contains("null (inherit the deployment budget) or 0 (off)") && !m.contains("1024 to"), "{max}: {m}");
        }
        assert!(msg(1025).contains("an integer from 1024 to 1024"));
        assert!(msg(1500).contains("an integer from 1024 to 1499"));
    }

    #[test]
    fn inherited_thinking_warning_uses_the_runs_effective_max() {
        let l = |dep: u32, b: Option<u32>| AgentLimits { coordinator_model: "m".into(), allowed_models: vec![], max_output_tokens: dep, thinking_budget_tokens: b, max_iterations: 25 };
        // Inherit, deployment budget 4000 vs effective max.
        assert_eq!(agent_profile_thinking_warnings(None, None, &l(8000, Some(4000))), Vec::<String>::new());
        assert_eq!(agent_profile_thinking_warnings(None, Some(4000), &l(8000, Some(4000))), vec![INHERITED_THINKING_WARNING.to_string()]);
        assert_eq!(agent_profile_thinking_warnings(None, Some(4001), &l(8000, Some(4000))), Vec::<String>::new());
        // The deployment limit caps a larger profile limit.
        assert_eq!(agent_profile_thinking_warnings(None, Some(9000), &l(4000, Some(4000))), vec![INHERITED_THINKING_WARNING.to_string()]);
        // Explicit values, or no deployment budget, never warn.
        assert!(agent_profile_thinking_warnings(Some(0), Some(2000), &l(8000, Some(4000))).is_empty());
        assert!(agent_profile_thinking_warnings(Some(1024), Some(1025), &l(8000, Some(4000))).is_empty());
        assert!(agent_profile_thinking_warnings(None, Some(2000), &l(8000, None)).is_empty());
    }

    #[test]
    fn tools_items_use_the_model_visible_charset() {
        for ok in ["*", "Bad-Name", "cap__search-docs", "cap__listFiles", "a__*", "x-y__*"] {
            let mut b = good();
            b["tools"] = json!([ok]);
            assert!(fields("p", b).is_empty(), "{ok}");
        }
        for bad in ["has space", "a*b", "__*", "x/y", "a.b", "", "**"] {
            let mut b = good();
            b["tools"] = json!([bad]);
            assert_eq!(fields("p", b), vec!["tools"], "{bad:?}");
        }
    }

    #[test]
    fn tool_warnings_cover_exact_names_wildcards_and_capability_prefixes() {
        let tools: Vec<String> = ["*", "t", "c__*", "c__x", "zz", "d__*", "d__y"].iter().map(|s| s.to_string()).collect();
        let w = agent_profile_tool_warnings(&tools, &["t".to_string()], &["c".to_string()]);
        assert_eq!(w.len(), 3, "{w:?}");
        assert!(w[0].contains("\"zz\"") && w[1].contains("\"d__*\"") && w[2].contains("\"d__y\""), "{w:?}");
    }

    #[test]
    fn only_the_run_agent_and_sandbox_exec_built_ins_are_accepted() {
        assert!(agent_tool_item_ok("kubeclaw/run_agent"));
        assert!(agent_tool_item_ok("kubeclaw/sandbox_exec"));
        for bad in ["kubeclaw/start_agent", "kubeclaw/run_agent2", "kubeclaw/", "other/run_agent", "a/b"] {
            assert!(!agent_tool_item_ok(bad), "{bad}");
        }
    }

    #[test]
    fn the_sandbox_tool_is_accepted_by_exact_name_in_a_profile_and_a_ceiling() {
        assert!(agent_tool_item_ok("kubeclaw/sandbox_exec"));
        for bad in ["kubeclaw/sandbox_exec2", "kubeclaw/sandbox", "kubeclaw/sandbox_exec__*", "other/sandbox_exec", "kubeclaw/read_attachment"] {
            assert!(!agent_tool_item_ok(bad), "{bad}");
        }
        let mut errs = Vec::new();
        agent_ceiling_errors(&["kubeclaw/sandbox_exec".to_string()], &mut errs);
        assert!(errs.is_empty(), "{errs:?}");
        agent_ceiling_errors(&["kubeclaw/start_agent".to_string()], &mut errs);
        assert_eq!(errs.len(), 1, "{errs:?}");
        let tools = vec!["kubeclaw/sandbox_exec".to_string()];
        assert!(agent_profile_tool_warnings(&tools, &[], &[]).is_empty());
    }

    #[test]
    fn tool_warnings_exempt_the_run_agent_and_sandbox_exec_built_ins_only() {
        let tools: Vec<String> = ["kubeclaw/run_agent", "kubeclaw/start_agent", "kubeclaw/run_agent2"].iter().map(|s| s.to_string()).collect();
        let w = agent_profile_tool_warnings(&tools, &[], &[]);
        assert_eq!(w.len(), 2, "{w:?}");
        assert!(w[0].contains("kubeclaw/start_agent") && w[1].contains("kubeclaw/run_agent2"), "{w:?}");
    }

    fn uw(items: &[&str], caps: &[(&str, &[&str])]) -> Vec<String> {
        let items: Vec<String> = items.iter().map(|s| s.to_string()).collect();
        let caps: Vec<(String, Vec<String>)> = caps.iter().map(|(n, u)| (n.to_string(), u.iter().map(|s| s.to_string()).collect())).collect();
        agent_profile_uses_warnings(&items, &caps)
    }

    #[test]
    fn uses_warning_names_the_uncovered_callee() {
        let w = uw(&["y__go"], &[("y", &["z"])]);
        assert_eq!(
            w,
            vec!["capability y calls capability z through /mcp, but no item of this profile selects a tool of z; such calls are refused in runs of this profile (KUBECLAW_GATEWAY_RUN_SCOPE=enforce)".to_string()]
        );
    }

    #[test]
    fn star_item_covers_everything() {
        assert!(uw(&["*"], &[("y", &["z"])]).is_empty());
    }

    #[test]
    fn cap_star_item_covers_its_callee() {
        assert!(uw(&["y__*", "z__*"], &[("y", &["z"])]).is_empty());
    }

    #[test]
    fn exact_item_covers_its_capability() {
        assert!(uw(&["y__go", "z__one"], &[("y", &["z"])]).is_empty());
    }

    #[test]
    fn capability_not_selected_by_the_profile_is_not_checked() {
        assert!(uw(&["other__*"], &[("y", &["z"])]).is_empty());
    }

    #[test]
    fn nested_calls_range() {
        for (n, ok) in [(0u32, false), (1, true), (100_000, true), (100_001, false)] {
            assert_eq!(nested_calls_in_range(n), ok, "{n}");
        }
    }

    #[test]
    fn uses_nested_calls_validation_text() {
        let with = |n: u32| Uses { nested_calls_per_task: Some(n), ..Default::default() };
        assert!(uses_name_errors("c", &with(5)).is_empty());
        let msg = "uses.nested_calls_per_task must be an integer from 1 to 100000".to_string();
        assert_eq!(uses_name_errors("c", &with(0)), vec![msg.clone()]);
        assert_eq!(uses_name_errors("c", &with(100_001)), vec![msg]);
        assert!(uses_name_errors("c", &Uses::default()).is_empty());
    }

    #[test]
    fn uses_task_budget_validation_texts() {
        use kubeclaw_store::registry::TaskBudgetDecl;
        let with = |t: Option<u64>, c: Option<u64>| Uses { task_budget: Some(TaskBudgetDecl { tokens: t, cost_microusd: c }), ..Default::default() };
        assert!(uses_name_errors("c", &Uses::default()).is_empty());
        assert!(uses_name_errors("c", &with(Some(1), None)).is_empty());
        assert!(uses_name_errors("c", &with(Some(1_000_000_000_000), Some(1))).is_empty());
        assert_eq!(uses_name_errors("c", &with(None, None)), vec!["uses.task_budget must set tokens, cost_microusd or both".to_string()]);
        let t = "uses.task_budget tokens must be an integer from 1 to 1000000000000".to_string();
        let c = "uses.task_budget cost_microusd must be an integer from 1 to 1000000000000".to_string();
        assert_eq!(uses_name_errors("c", &with(Some(0), None)), vec![t.clone()]);
        assert_eq!(uses_name_errors("c", &with(Some(1_000_000_000_001), None)), vec![t.clone()]);
        assert_eq!(uses_name_errors("c", &with(None, Some(0))), vec![c.clone()]);
        assert_eq!(uses_name_errors("c", &with(Some(0), Some(0))), vec![t, c]);
    }
}
