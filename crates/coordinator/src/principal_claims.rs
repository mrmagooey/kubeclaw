//! Principal claims for workloads (docs/specs/2026-10-04-v2-principal-claims.md §4).
//! `principal_claims` is the pure half (declaration → D4 suppression → group
//! filter → sort); `mint_workload_identity` is the single place that reads the
//! database, signs, enforces the byte budget and logs the claim NAMES. Every
//! claim-carrying mint site (capability call, hook, gateway callee, tool Job)
//! goes through it; tool-LISTING tokens deliberately do not (D7).
//! When `conversation_kind` is declared the mint also reads `conversation.kind` (spec 4.3); `principal_claims` stays pure.
//! `WorkloadIdentityRequest.purpose` is `None` for every site above; only a task-completion
//! delivery (`kubeclaw_broker::TASK_EVENT_PURPOSE`) sets it, and then the token carries a `purpose` member.

use std::time::Duration;

use kubeclaw_broker::{
    within_token_budget, GroupClaim, IdentityClaimsTooLarge, KeyRing, PrincipalClaims,
    IDENTITY_CLAIMS_TOO_LARGE,
};
use kubeclaw_store::identity::{load_principal_attributes, PrincipalAttributes};
use kubeclaw_store::registry::{GroupsForm, IdentityClaimsDecl};
use kubeclaw_store::PrincipalId;
use sqlx::PgPool;

/// `KUBECLAW_IDENTITY_TOKEN_MAX_BYTES` default (spec §3.4): common proxies and
/// servers cap total request headers at ~8 KiB and the token shares that budget.
pub const DEFAULT_IDENTITY_TOKEN_MAX_BYTES: usize = 4096;

/// `oidc:*` matches any `oidc:` source; everything else is an exact match.
fn source_matches(pattern: &str, source: &str) -> bool {
    if pattern == "oidc:*" {
        source.starts_with("oidc:")
    } else {
        pattern == source
    }
}

/// Spec §3.3: (prefixes absent OR name starts with any prefix) AND (sources
/// absent OR source matches any listed source). Byte-wise, case-sensitive.
fn group_included(form: &GroupsForm, name: &str, source: &str) -> bool {
    match form {
        GroupsForm::None => false,
        GroupsForm::All => true,
        GroupsForm::Filtered { prefixes, sources } => {
            prefixes
                .as_ref()
                .is_none_or(|p| p.iter().any(|x| name.starts_with(x.as_str())))
                && sources
                    .as_ref()
                    .is_none_or(|s| s.iter().any(|x| source_matches(x, source)))
        }
    }
}

/// Spec §4.2: declaration → D4 suppression → group filter → sort. `channel_verified`
/// is `None` in service mode (no channel) and is attached whatever the declaration.
pub fn principal_claims(
    decl: &IdentityClaimsDecl,
    attrs: &PrincipalAttributes,
    channel_verified: Option<bool>,
) -> PrincipalClaims {
    // D4: disclosed iff channel_verified is absent (service mode) or true.
    let disclosed = channel_verified != Some(false);
    // `PrincipalClaims` is `#[non_exhaustive]` (other crate): start from the default and assign.
    #[allow(clippy::field_reassign_with_default)]
    let mut out = {
        let mut c = PrincipalClaims::default();
        c.channel_verified = channel_verified;
        c
    };
    if !disclosed {
        return out;
    }
    if decl.username {
        out.username = Some(attrs.username.clone());
    }
    if decl.email {
        out.email = Some(attrs.email.clone());
    }
    let form = decl.groups_form();
    if form != GroupsForm::None {
        let mut groups: Vec<GroupClaim> = attrs
            .groups
            .iter()
            .filter(|(name, source)| group_included(&form, name, source))
            .map(|(name, source)| GroupClaim::new(name.clone(), source.clone()))
            .collect();
        groups.sort_by(|a, b| {
            (a.name.as_bytes(), a.source.as_bytes()).cmp(&(b.name.as_bytes(), b.source.as_bytes()))
        });
        out.groups = Some(groups);
    }
    out
}

#[derive(Debug)]
pub enum ClaimsMintError {
    /// Unknown or non-active principal: no token (fail closed, spec §4.1).
    PrincipalUnavailable,
    /// The encoded token is over budget (spec §3.4).
    TooLarge(IdentityClaimsTooLarge),
    /// Channel lookup, attribute read or signing failed: no token, and
    /// NEVER a fallback to "verified".
    ///
    /// Context strings attached to this error must NEVER embed a claim value (it is logged
    /// and displayed).
    Internal(anyhow::Error),
}

impl ClaimsMintError {
    pub fn code(&self) -> &'static str {
        match self {
            ClaimsMintError::PrincipalUnavailable => "principal_unavailable",
            ClaimsMintError::TooLarge(_) => IDENTITY_CLAIMS_TOO_LARGE,
            ClaimsMintError::Internal(_) => "identity_unavailable",
        }
    }

    fn lookup(e: anyhow::Error) -> Self {
        ClaimsMintError::Internal(e.context("channel verification lookup failed"))
    }
}

impl std::fmt::Display for ClaimsMintError {
    /// Names the failure and its code only; never a claim value.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClaimsMintError::PrincipalUnavailable => {
                write!(
                    f,
                    "principal_unavailable: the principal is unknown or not active"
                )
            }
            ClaimsMintError::TooLarge(t) => write!(f, "{t}"),
            ClaimsMintError::Internal(e) => write!(f, "identity_unavailable: {e:#}"),
        }
    }
}

impl std::error::Error for ClaimsMintError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MintedIdentity {
    pub token: String,
    /// The disclosed claim NAMES, in log order (never values).
    pub claim_names: Vec<&'static str>,
}

/// Where the mint happens. An explicit type rather than an empty-string sentinel: the
/// service-mode path skips D4 suppression, so it must be unreachable by a bug that merely
/// passes `""` for a channel (an `Option<&str>` would still let `Some("")` through).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimsContext<'a> {
    /// A service principal acting with no channel: no `channel_verified`, no D4 suppression.
    Service,
    /// A user call over this channel instance (must be non-empty).
    Channel(&'a str),
}

pub struct WorkloadIdentityRequest<'a> {
    pub pool: &'a PgPool,
    pub keyring: &'a KeyRing,
    pub principal: PrincipalId,
    /// Explicit: service mode never reads as a channel and a channel is never "empty".
    pub context: ClaimsContext<'a>,
    pub conversation_ref: &'a str,
    pub audience: &'a str,
    pub decl: Option<&'a IdentityClaimsDecl>,
    pub ttl: Duration,
    pub max_bytes: usize,
    /// Log label only, e.g. `capability:echo`, `hook:echo`, `callee:echo`, `tool:x`.
    pub workload: &'a str,
    /// `Some(kubeclaw_broker::TASK_EVENT_PURPOSE)` for a task-completion delivery; `None` everywhere else (the token carries no `purpose`).
    pub purpose: Option<&'a str>,
}

/// The two channel-trust claims for a trust level. `channel_verified` is true ONLY for
/// Verified: Attested is "assertion only".
pub fn channel_claims_for(trust: kubeclaw_policy::ChannelTrust) -> (bool, &'static str) {
    (
        trust == kubeclaw_policy::ChannelTrust::Verified,
        trust.as_claim(),
    )
}

/// The two values of the `conversation_kind` claim. Only these are ever emitted.
pub const CONVERSATION_KIND_DIRECT: &str = "direct";
pub const CONVERSATION_KIND_GROUP: &str = "group";

/// What the claim says about the conversation (spec 4.3, D4): `"direct"` ONLY when the stored kind is 1. A NULL kind (pre-migration
/// row), 2, no conversation row, service mode and an empty ref are all `"group"`. A lookup error is an `Internal` error (no token):
/// never a fallback to `"direct"`, and never a silent `"group"` that would hide an outage from the operator.
async fn conversation_kind_claim(
    pool: &PgPool,
    context: ClaimsContext<'_>,
    conversation_ref: &str,
) -> Result<&'static str, ClaimsMintError> {
    let ClaimsContext::Channel(instance) = context else {
        return Ok(CONVERSATION_KIND_GROUP);
    };
    if conversation_ref.is_empty() {
        return Ok(CONVERSATION_KIND_GROUP);
    }
    let kind: Option<Option<i16>> =
        kubeclaw_store::conversation::conversation_kind_by_ref(pool, instance, conversation_ref)
            .await
            .map_err(|e| {
                ClaimsMintError::Internal(
                    anyhow::Error::new(e).context("conversation kind lookup failed"),
                )
            })?;
    Ok(if kind.flatten() == Some(1) {
        CONVERSATION_KIND_DIRECT
    } else {
        CONVERSATION_KIND_GROUP
    })
}

/// The one claim-carrying mint (spec §4.2). Reads the database on EVERY call (D9, never
/// cached): the channel's verification in `ClaimsContext::Channel`, and the
/// principal's attributes only when the declaration names username, email or groups.
pub async fn mint_workload_identity(
    req: WorkloadIdentityRequest<'_>,
) -> Result<MintedIdentity, ClaimsMintError> {
    let (channel_instance, channel_verified, channel_trust) = match req.context {
        ClaimsContext::Service => ("", None, None),
        ClaimsContext::Channel("") => {
            return Err(ClaimsMintError::Internal(anyhow::anyhow!(
                "empty channel instance for a channel-context mint (refusing: not service mode)"
            )))
        }
        ClaimsContext::Channel(id) => {
            let trust = match kubeclaw_store::channel_verification(req.pool, id).await {
                Ok(v) => kubeclaw_policy::channel_trust(Some(v.as_db_str())),
                Err(e) => return Err(ClaimsMintError::lookup(e)),
            };
            let (verified, label) = channel_claims_for(trust);
            (id, Some(verified), Some(label))
        }
    };
    let declared = req.decl.filter(|d| !d.is_empty());
    let attrs = match declared {
        // Declared and it names user attributes: read them (an inactive principal is refused).
        Some(d) if d.reads_principal_attributes() => {
            match load_principal_attributes(req.pool, req.principal).await {
                Ok(Some(a)) if a.is_active() => a,
                Ok(_) => return Err(ClaimsMintError::PrincipalUnavailable),
                Err(e) => return Err(ClaimsMintError::Internal(e)),
            }
        }
        // Nothing declared, or only a conversation fact: nothing about the user is disclosed, so nothing is read.
        _ => PrincipalAttributes::default(),
    };
    let mut claims = principal_claims(
        declared.unwrap_or(&IdentityClaimsDecl::default()),
        &attrs,
        channel_verified,
    );
    claims.channel_trust = channel_trust.map(str::to_string);
    // After principal_claims() (which returns early on an unverified channel): the kind describes the conversation, not the
    // principal, so it is disclosed on any channel (D5).
    if declared.is_some_and(|d| d.conversation_kind) {
        claims.conversation_kind = Some(
            conversation_kind_claim(req.pool, req.context, req.conversation_ref)
                .await?
                .to_string(),
        );
    }
    let token = req
        .keyring
        .mint_identity_with_purpose(
            &req.principal.0.to_string(),
            channel_instance,
            req.conversation_ref,
            req.audience,
            &claims,
            req.purpose,
            req.ttl,
        )
        .map_err(ClaimsMintError::Internal)?;
    if let Err(too_large) = within_token_budget(&token, req.max_bytes) {
        tracing::warn!(
            workload = %req.workload,
            groups = claims.groups.as_ref().map_or(0, Vec::len),
            size = too_large.size,
            max = too_large.max,
            "identity token over budget; refusing this call"
        );
        return Err(ClaimsMintError::TooLarge(too_large));
    }
    let claim_names = claims.names();
    tracing::info!(workload = %req.workload, identity_claims = ?claim_names, "workload identity minted");
    Ok(MintedIdentity { token, claim_names })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// (declaration, username, email, groups)
    type Row = (
        serde_json::Value,
        Option<&'static str>,
        Option<Option<&'static str>>,
        Option<Vec<GroupClaim>>,
    );

    fn attrs(groups: &[(&str, &str)]) -> PrincipalAttributes {
        PrincipalAttributes {
            username: "alice".to_string(),
            email: Some("alice@example.com".to_string()),
            status: "active".to_string(),
            groups: groups
                .iter()
                .map(|(n, s)| (n.to_string(), s.to_string()))
                .collect(),
        }
    }
    fn decl(v: serde_json::Value) -> IdentityClaimsDecl {
        serde_json::from_value(v).unwrap()
    }
    fn g(name: &str, source: &str) -> GroupClaim {
        GroupClaim::new(name, source)
    }
    const IDP: &str = "oidc:https://idp.example:8443";

    #[test]
    fn each_declaration_combination_discloses_exactly_what_it_names() {
        let a = attrs(&[("ops", "local"), ("authors", IDP)]);
        let sorted = vec![g("authors", IDP), g("ops", "local")];
        // (declaration, username, email, groups)
        let table: Vec<Row> = vec![
            (serde_json::json!({}), None, None, None),
            (
                serde_json::json!({"username": true}),
                Some("alice"),
                None,
                None,
            ),
            (
                serde_json::json!({"email": true}),
                None,
                Some(Some("alice@example.com")),
                None,
            ),
            (
                serde_json::json!({"groups": true}),
                None,
                None,
                Some(sorted.clone()),
            ),
            (serde_json::json!({"groups": false}), None, None, None),
            (
                serde_json::json!({"username": true, "email": true, "groups": true}),
                Some("alice"),
                Some(Some("alice@example.com")),
                Some(sorted.clone()),
            ),
        ];
        for (d, username, email, groups) in table {
            let c = principal_claims(&decl(d.clone()), &a, Some(true));
            assert_eq!(c.channel_verified, Some(true), "{d}");
            assert_eq!(c.username.as_deref(), username, "{d}");
            assert_eq!(c.email, email.map(|e| e.map(str::to_string)), "{d}");
            assert_eq!(c.groups, groups, "{d}");
        }
    }

    #[test]
    fn email_null_and_groups_empty_are_distinct_from_absent() {
        let mut a = attrs(&[]);
        a.email = None;
        let c = principal_claims(
            &decl(serde_json::json!({"email": true, "groups": true})),
            &a,
            Some(true),
        );
        assert_eq!(c.email, Some(None), "declared, no email on record");
        assert_eq!(c.groups, Some(vec![]), "declared, no memberships");
        let none = principal_claims(&decl(serde_json::json!({})), &a, Some(true));
        assert_eq!(
            (none.email, none.groups),
            (None, None),
            "undeclared stays absent"
        );
    }

    #[test]
    fn only_a_verified_channel_reports_channel_verified_true() {
        use kubeclaw_policy::ChannelTrust::*;
        assert_eq!(channel_claims_for(Verified), (true, "verified"));
        assert_eq!(channel_claims_for(Attested), (false, "attested"));
        assert_eq!(channel_claims_for(Unverified), (false, "unverified"));
    }

    #[test]
    fn an_attested_channel_suppresses_username_email_and_groups_like_an_unverified_one() {
        let decl = decl(serde_json::json!({"username": true, "email": true, "groups": true}));
        let attrs = PrincipalAttributes {
            username: "alice".into(),
            email: Some("a@example.com".into()),
            ..Default::default()
        };
        let (verified, _) = channel_claims_for(kubeclaw_policy::ChannelTrust::Attested);
        let c = principal_claims(&decl, &attrs, Some(verified));
        assert_eq!(
            (c.username, c.email, c.groups),
            (None, None, None),
            "D4: nothing disclosed to an attested channel"
        );
        assert_eq!(c.channel_verified, Some(false));
    }

    /// D4 (mutation 1): an unverified channel discloses ONLY the flag, whatever is declared.
    #[test]
    fn an_unverified_channel_discloses_only_the_flag() {
        let a = attrs(&[("authors", IDP)]);
        let all = decl(serde_json::json!({"username": true, "email": true, "groups": true}));
        let c = principal_claims(&all, &a, Some(false));
        assert_eq!(c.channel_verified, Some(false));
        assert_eq!(c.names(), vec!["channel_verified"]);
        // positive controls: the same declaration IS disclosed on a verified channel and in service mode
        assert_eq!(
            principal_claims(&all, &a, Some(true)).username.as_deref(),
            Some("alice")
        );
        let service = principal_claims(&all, &a, None);
        assert_eq!(service.channel_verified, None);
        assert_eq!(
            service.username.as_deref(),
            Some("alice"),
            "service mode (no channel) is NOT suppressed"
        );
        assert_eq!(service.groups, Some(vec![g("authors", IDP)]));
    }

    #[test]
    fn the_group_filter_matches_prefixes_sources_the_oidc_wildcard_and_both() {
        let a = attrs(&[
            ("team-a", "local"),
            ("team-b", IDP),
            ("ops", IDP),
            ("ops-local", "local"),
        ]);
        let f = |v: serde_json::Value| {
            principal_claims(&decl(serde_json::json!({"groups": v})), &a, Some(true))
                .groups
                .unwrap()
        };
        assert_eq!(
            f(serde_json::json!({"prefixes": ["team-"]})),
            vec![g("team-a", "local"), g("team-b", IDP)]
        );
        assert_eq!(
            f(serde_json::json!({"prefixes": ["team-a", "ops"]})),
            vec![g("ops", IDP), g("ops-local", "local"), g("team-a", "local")]
        );
        assert_eq!(
            f(serde_json::json!({"sources": ["local"]})),
            vec![g("ops-local", "local"), g("team-a", "local")]
        );
        assert_eq!(
            f(serde_json::json!({"sources": ["oidc:*"]})),
            vec![g("ops", IDP), g("team-b", IDP)]
        );
        assert_eq!(
            f(serde_json::json!({"sources": [IDP]})),
            vec![g("ops", IDP), g("team-b", IDP)],
            "exact issuer"
        );
        assert_eq!(
            f(serde_json::json!({"sources": ["oidc:https://other.example"]})),
            vec![],
            "other issuer"
        );
        assert_eq!(
            f(serde_json::json!({"prefixes": ["team-", "ops"], "sources": ["oidc:*"]})),
            vec![g("ops", IDP), g("team-b", IDP)],
            "prefix AND source"
        );
        assert_eq!(
            f(serde_json::json!({"prefixes": ["nomatch"]})),
            vec![],
            "no match is [], not absent"
        );
    }

    /// Review Focus 1: sort and filter are byte-wise, case-sensitive and prefix (not substring).
    #[test]
    fn sort_and_filter_are_bytewise_not_collation_case_or_substring() {
        let a = attrs(&[
            ("a", "local"),
            ("Z", "local"),
            ("Authors", "local"),
            ("authors", "local"),
            ("xauthors", "local"),
            ("b", "local"),
            ("b", "local-extra"),
        ]);
        // byte order: uppercase before lowercase; a DB collation would interleave them
        let all = principal_claims(&decl(serde_json::json!({"groups": true})), &a, Some(true))
            .groups
            .unwrap();
        assert_eq!(
            all.iter()
                .map(|x| (x.name.as_str(), x.source.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("Authors", "local"),
                ("Z", "local"),
                ("a", "local"),
                ("authors", "local"),
                ("b", "local"),
                ("b", "local-extra"),
                ("xauthors", "local")
            ]
        );
        let p = principal_claims(
            &decl(serde_json::json!({"groups": {"prefixes": ["auth"]}})),
            &a,
            Some(true),
        )
        .groups
        .unwrap();
        assert_eq!(
            p,
            vec![g("authors", "local")],
            "'Authors' (case) and 'xauthors' (substring) must not match prefix 'auth'"
        );
        // `local` is an exact source, never a prefix of `local-extra`
        let s = principal_claims(
            &decl(serde_json::json!({"groups": {"sources": ["local"]}})),
            &a,
            Some(true),
        )
        .groups
        .unwrap();
        assert!(s.iter().all(|x| x.source == "local"), "{s:?}");
        // an issuer with colons still matches the wildcard, and a lookalike does not
        let lookalike = attrs(&[
            ("g", "oidc"),
            ("h", "oidcx:y"),
            ("i", "oidc:https://idp.example:8443"),
        ]);
        let w = principal_claims(
            &decl(serde_json::json!({"groups": {"sources": ["oidc:*"]}})),
            &lookalike,
            Some(true),
        )
        .groups
        .unwrap();
        assert_eq!(w, vec![g("i", "oidc:https://idp.example:8443")]);
    }

    #[test]
    fn a_stored_groups_object_with_neither_key_discloses_no_groups() {
        let d = decl(serde_json::json!({"username": true, "groups": {}}));
        let c = principal_claims(&d, &attrs(&[("a", "local")]), Some(true));
        assert_eq!(c.groups, None, "fail closed: nothing, never everything");
        assert_eq!(c.username.as_deref(), Some("alice"));
    }
}
