//! Identity-token claim types and the reserved subjects and purposes (moved verbatim from `kubeclaw-broker`'s `token` module).

use serde::{Deserialize, Serialize};

/// The `typ` claim of a capability identity token. (Broker credential tokens and tunnel tokens carry other `typ`s;
/// a verifier that checks `typ` is what keeps the token kinds from being interchangeable.)
pub const TYP_IDENTITY: &str = "identity";

/// G6c: the reserved identity subject and purpose of the coordinator's capability health probes (spec section 8). The
/// subject is deliberately NOT a UUID, so no `PrincipalId` can equal it and the workload gateway (which parses a delegation
/// `sub` with `Uuid::parse_str`) fails closed on it.
pub const PROBE_SUBJECT: &str = "kubeclaw-probe";
/// The `purpose` of a health-probe token.
pub const PROBE_PURPOSE: &str = "probe";
/// Forgejo #99: the reserved identity subject and purpose of the coordinator's principal-lifecycle deliveries
/// (`kubeclaw/on_principal_*`). Like `PROBE_SUBJECT` the subject is deliberately NOT a UUID, so no `PrincipalId` can equal it.
pub const LIFECYCLE_SUBJECT: &str = "kubeclaw-lifecycle";
/// The `purpose` of a principal-lifecycle token.
pub const LIFECYCLE_PURPOSE: &str = "lifecycle";
/// docs/specs/2026-10-28-v2-task-complete-hook.md 4.3: the purpose of the identity token of a `kubeclaw.on_task_complete` delivery.
/// Unlike the probe and lifecycle tokens its `sub` is the TASK's principal (a real UUID), its `conversation_ref` is empty (the
/// adapter-native conversation reference stays out of the token and the payload) and it carries the capability's declared claims.
/// `verify_identity` accepts any purpose, so a capability fences it itself (author guide 5o; conformance C18).
pub const TASK_EVENT_PURPOSE: &str = "task_event";

/// A group membership as disclosed to a workload (spec §3.1, D5). `source` is
/// `"local"` or `"oidc:<issuer>"` (the `group_member.source` value).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct GroupClaim {
    /// The group name.
    pub name: String,
    /// `"local"` or `"oidc:<issuer>"`.
    pub source: String,
}

impl GroupClaim {
    /// A group membership named `name`, from `source`.
    pub fn new(name: impl Into<String>, source: impl Into<String>) -> Self {
        GroupClaim {
            name: name.into(),
            source: source.into(),
        }
    }
}

/// The optional principal claims `mint_identity_with` signs (spec §3.1). Built
/// by the coordinator from a workload's declaration; this crate only signs
/// what it is given. Every member is `None` for "not declared or not
/// disclosed".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PrincipalClaims {
    /// Whether the channel verified the sender.
    pub channel_verified: Option<bool>,
    /// `verified` / `attested` / `unverified`; `None` outside a channel context.
    pub channel_trust: Option<String>,
    /// The username, when disclosed.
    pub username: Option<String>,
    /// `None` = not disclosed; `Some(None)` = declared, no email on record.
    pub email: Option<Option<String>>,
    /// `None` = not disclosed; `Some(vec![])` = declared, no memberships.
    pub groups: Option<Vec<GroupClaim>>,
    /// `"direct"` / `"group"`; `None` = not declared. Set by the coordinator's mint after `principal_claims()` returns.
    pub conversation_kind: Option<String>,
}

impl PrincipalClaims {
    /// The disclosed claim NAMES (never values) in the fixed log order.
    pub fn names(&self) -> Vec<&'static str> {
        let mut names = Vec::new();
        if self.channel_verified.is_some() {
            names.push("channel_verified");
        }
        if self.channel_trust.is_some() {
            names.push("channel_trust");
        }
        if self.username.is_some() {
            names.push("username");
        }
        if self.email.is_some() {
            names.push("email");
        }
        if self.groups.is_some() {
            names.push("groups");
        }
        if self.conversation_kind.is_some() {
            names.push("conversation_kind");
        }
        names
    }
}

/// `"email": null` must read back as `Some(None)` while an absent `email` reads
/// as `None` (`#[serde(default)]`); plain `Option<Option<_>>` collapses both.
fn double_option<'de, D>(d: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(d).map(Some)
}

/// The JWT claims embedded in an identity token — the wire shape `mint_identity`
/// signs and `verify_identity` decodes. `typ`/`aud` exist for the same
/// token-confusion reason as on `Claims`: `aud` additionally pins the token to
/// the one capability it was minted for, so a capability can't replay a token
/// it received against a different capability. The four trailing members are
/// optional (spec D10): older verifiers ignore them, absent means "not declared
/// or not disclosed".
///
/// Public only so the broker's test code and the golden-token test can sign it; not part of the supported API.
#[doc(hidden)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IdentityTokenClaims {
    pub typ: String,
    pub aud: String,
    pub sub: String,
    pub channel_instance: String,
    pub conversation_ref: String,
    pub exp: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_verified: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_trust: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "double_option"
    )]
    pub email: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub groups: Option<Vec<GroupClaim>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_kind: Option<String>,
    /// G6c: `probe` on health-probe tokens, absent on every other identity token; older verifiers ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
}

/// What a capability learns after successfully verifying an identity token:
/// exactly the pinned turn context it needs, plus whichever principal claims
/// its manifest declared and the channel's trust level allowed (spec §6),
/// nothing about tokens or keys. `#[non_exhaustive]`: construct only through
/// `verify_identity`; read fields freely.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct IdentityClaims {
    /// The principal the call is for (`sub`).
    pub principal: String,
    /// The channel instance the turn runs on.
    pub channel_instance: String,
    /// The adapter-native conversation reference.
    pub conversation_ref: String,
    /// Whether the channel verified the sender, when disclosed.
    pub channel_verified: Option<bool>,
    /// `verified` / `attested` / `unverified`, when disclosed.
    pub channel_trust: Option<String>,
    /// The username, when disclosed.
    pub username: Option<String>,
    /// `None` = not disclosed; `Some(None)` = declared, no email on record.
    pub email: Option<Option<String>>,
    /// Group memberships, when disclosed.
    pub groups: Option<Vec<GroupClaim>>,
    /// `"direct"` or `"group"`; `None` = the capability did not declare it.
    pub conversation_kind: Option<String>,
    /// `Some("probe")` for the coordinator's health probes.
    pub purpose: Option<String>,
    /// When the token expires (`exp`, Unix seconds). Already enforced by the verifier; exposed for caches that must not outlive it.
    pub exp: i64,
}
