//! Capability tokens: broker credential tokens (`KeyRing::mint`/`verify`),
//! capability identity tokens (`KeyRing::mint_identity`,
//! `VerifyingKeyRing::verify_identity`), and tunnel tokens
//! (`KeyRing::mint_tunnel`/`verify_tunnel`). The `typ` claim keeps all three
//! from being interchangeable even though all are signed by the same key.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jsonwebtoken::{Algorithm, Validation};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::catalog::CredentialId;
use crate::scope::{ScopeClaim, TargetScope};
use crate::secrets::{hex_lower, HostBinding};

// The identity-token surface lives in `kubeclaw-capability-sdk` (docs/specs/2026-12-01-v2-extension-sdk.md section 7); every
// moved name still resolves here and as `kubeclaw_broker::X`.
pub use kubeclaw_capability_sdk::{
    GroupClaim, IdentityClaims, PrincipalClaims, VerifyingKeyRing, LIFECYCLE_PURPOSE,
    LIFECYCLE_SUBJECT, PROBE_PURPOSE, PROBE_SUBJECT, TASK_EVENT_PURPOSE, TYP_IDENTITY,
};

/// Existing broker credential tokens get `typ: "broker"`.
/// Capability identity tokens get `typ: "identity"` plus `aud`.
/// Tunnel tokens get `typ: "tunnel"` — same `Claims` shape as a broker
/// token, minted only via the coordinator's admin surface (never offline).
pub const TYP_BROKER: &str = "broker";

pub const TYP_TUNNEL: &str = "tunnel";

/// A broker token minted for a task with a target scope: the `typ` an old verifier does not know, so it
/// refuses the token instead of ignoring the scope (docs/specs/2026-12-24-v2-task-target-scope.md).
pub const TYP_BROKER_SCOPED: &str = "broker-scoped";
/// A broker token minted for a Job (foreground, background or per-call sandbox) in a task without a target scope. It
/// carries `jid`, the id of the Job it was minted for, which the broker checks against the coordinator's registry of
/// live Jobs. A verifier that does not know the type refuses the token instead of ignoring `jid`.
pub const TYP_BROKER_JOB: &str = "broker-job";
/// The short-lived token the broker presents to the coordinator's Job registry route.
pub const TYP_BROKER_JOB_QUERY: &str = "broker-job-query";
/// The `aud` a `broker-job-query` token is pinned to.
pub const BROKER_JOB_QUERY_AUDIENCE: &str = "coordinator";
/// The longest lifetime (seconds) a `broker-job-query` token may have; also the lifetime it is minted with.
pub const BROKER_JOB_QUERY_TTL_SECS: i64 = 30;
const BROKER_JOB_QUERY_MAX_JTI_LEN: usize = 64;
/// The delegation twin of `TYP_BROKER_SCOPED`; valid only in Turn or Task mode.
pub const TYP_DELEGATION_SCOPED: &str = "delegation-scoped";
/// A scoped token or delegation longer than this (bytes of the signed compact token) is refused at mint, never
/// shortened (docs/specs/2026-12-24-v2-task-target-scope.md).
pub const SCOPED_TOKEN_MAX_BYTES: usize = 16 * 1024;

/// The scope a token carries (claim `tsc`): `{"root": "<uuid>", "targets": [...]}`, the canonical scope with the
/// id of the task the scope is rooted at. `targets` is validated by `TargetScope`'s own deserialiser.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskScopeClaim {
    pub root: String,
    #[serde(flatten)]
    pub scope: TargetScope,
}

impl TaskScopeClaim {
    fn of(scope: &ScopeClaim) -> Option<TaskScopeClaim> {
        match scope {
            ScopeClaim::Unscoped => None,
            ScopeClaim::Scoped { root, scope } => Some(TaskScopeClaim {
                root: root.to_string(),
                scope: (**scope).clone(),
            }),
        }
    }

    /// The decoded claim as a `ScopeClaim`; a root that is not a UUID is an error, never `Unscoped`.
    fn into_scope(self) -> anyhow::Result<ScopeClaim> {
        let root = Uuid::parse_str(&self.root)
            .map_err(|_| anyhow::anyhow!("token scope root '{}' is not a task uuid", self.root))?;
        Ok(ScopeClaim::Scoped {
            root,
            scope: std::sync::Arc::new(self.scope),
        })
    }
}

/// The mint error of a signed scoped token above the ceiling. Callers `downcast_ref` to it; the text is pinned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScopedTokenTooLarge {
    pub len: usize,
    pub max: usize,
}

impl std::fmt::Display for ScopedTokenTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "scoped token too large: {} bytes (maximum {})", self.len, self.max)
    }
}

impl std::error::Error for ScopedTokenTooLarge {}

/// Refuses a signed scoped token above `max` bytes (the mint paths pass `SCOPED_TOKEN_MAX_BYTES`) with a [`ScopedTokenTooLarge`].
fn check_scoped_len(token: &str, max: usize) -> anyhow::Result<()> {
    if token.len() > max {
        return Err(ScopedTokenTooLarge { len: token.len(), max }.into());
    }
    Ok(())
}

/// Gateway delegation tokens (docs/specs/2026-10-02-v2-capability-composition.md
/// §4.1): coordinator-signed, audience-pinned to the workload gateway. A
/// workload cannot mint one and the broker refuses one (typ mismatch).
pub const TYP_DELEGATION: &str = "delegation";
/// The `aud` a gateway delegation token is pinned to. Deliberately a SEPARATE
/// concept from `kubeclaw_proto::GATEWAY_CATALOG_ID` (the catalog entry id fronting
/// the gateway route): the two merely share a string today, and neither may be
/// derived from the other.
pub const GATEWAY_AUDIENCE: &str = "kubeclaw-gateway";

/// The claims embedded in a capability token. `creds` is a list of catalog
/// entry ids the bearer may spend — never a secret. Exfiltrating a token
/// exfiltrates a guest list, not a key (spec §5.1). `svc` (secret backends,
/// spec 4.3) is a list of coordinator-signed service descriptors: still
/// guest-list material, never a secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claims {
    pub sub: String,
    pub workload: String,
    pub creds: Vec<String>,
    pub exp: i64,
    /// `typ` is required, not `Option<String>`. A broker credential token
    /// and a capability identity token (below) are two structurally
    /// different purposes that can be signed by the same key; without a
    /// claim `verify` *requires* to match, one is indistinguishable from
    /// the other to anything that only checks the signature. There is no
    /// deployed installation of the pre-`typ` token format to migrate, so
    /// making this field optional would only add a silent bypass — a token
    /// missing `typ` fails closed (a deserialize error) instead of being
    /// treated as whichever type is convenient. One of `broker`, `broker-job`, `broker-scoped` (broker verifier) or
    /// `tunnel` (tunnel verifier); `KeyRing::verify` states which claims each requires and forbids.
    pub typ: String,
    /// The principal (user uuid string) this token acts for; the broker derives per-user secret locators from THIS
    /// value only (never from a request). Empty = none. Omitted from the wire when empty, so existing tokens are
    /// byte-identical.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pri: String,
    /// Dynamic-service descriptors, at most `MAX_SVC_DESCRIPTORS`. Omitted from the wire when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub svc: Vec<SvcDescriptor>,
    /// Absolute expiry (unix seconds) of the `svc` descriptors ONLY; the catalog `creds` live until `exp`. Non-zero
    /// exactly when `svc` is non-empty and never after `exp`. Once it passes, `verify` still accepts the token for its
    /// catalog creds but returns it with `svc` cleared. Omitted from the wire when zero.
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub svc_exp: i64,
    /// The id of the turn a per-call user-credential token was minted for (`KeyRing::mint_user_credentials`). Only the `/s/`
    /// audit line reads it, so an operator can tie an upstream call to the turn that caused it; `verify` does not interpret
    /// it. Omitted from the wire when empty, so every existing token stays byte-identical.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tid: String,
    /// The target scope of the task this token acts for. Present exactly on `typ: "broker-scoped"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tsc: Option<TaskScopeClaim>,
    /// The id of the Job this token was minted for (canonical lower-case hyphenated uuid, equal to `workload`). Present
    /// exactly on `broker-job` tokens and on `broker-scoped` tokens of a Job. Omitted from the wire when empty, so every
    /// other token stays byte-identical.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub jid: String,
}

/// What a verified broker token is, as far as Job registration is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobTokenKind {
    /// Not tied to a Job: channel, capability, per-user credential and tunnel tokens.
    NotJob,
    /// A `broker` token of a Job minted before tokens carried `jid` (no `jid`, a uuid `workload`).
    Legacy,
    /// A `broker-job` token.
    Unscoped,
    /// A `broker-scoped` token of a Job (it carries `jid`).
    Scoped,
}

impl Claims {
    /// The Job-token class of these claims; see [`JobTokenKind`].
    pub fn job_kind(&self) -> JobTokenKind {
        match self.typ.as_str() {
            TYP_BROKER_JOB => JobTokenKind::Unscoped,
            TYP_BROKER_SCOPED if !self.jid.is_empty() => JobTokenKind::Scoped,
            TYP_BROKER if self.jid.is_empty() && Uuid::parse_str(&self.workload).is_ok() => {
                JobTokenKind::Legacy
            }
            _ => JobTokenKind::NotJob,
        }
    }
}

impl Claims {
    /// The id of the scope root task; empty for an unscoped token.
    pub fn scope_root(&self) -> &str {
        self.tsc.as_ref().map_or("", |t| t.root.as_str())
    }
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

/// The most descriptors one broker token may carry (`mint_job_with_services` refuses more; `verify` rejects more).
pub const MAX_SVC_DESCRIPTORS: usize = 16;

/// The service descriptors in a broker token (`Claims::svc_exp`) stop being honoured at most this long after minting
/// (spec section 8, accepted risk 4: a disabled / deleted / rejected service or user stops working within 15 minutes).
/// The token itself (and its catalog credentials) may live longer.
pub const SERVICE_TOKEN_MAX_TTL: Duration = Duration::from_secs(15 * 60);

/// The lifetime of a per-call user-credential token (`KeyRing::mint_user_credentials`), and its hard ceiling: the token is a
/// pure bearer sent to a capability for ONE `tools/call`, so it must outlive the call by seconds, not minutes.
pub const USER_CREDENTIAL_TTL: Duration = Duration::from_secs(120);

/// How far short of `USER_CREDENTIAL_TTL` a scoped user-credential token is minted. The verifier bounds that token's `exp`
/// by its own clock, so this is the clock difference between the minter and the verifier the token tolerates when it is
/// first presented.
pub const SCOPED_USER_CREDENTIAL_SKEW: Duration = Duration::from_secs(5);

/// How the secret is placed on the outbound request (mirrors the `service.position` JSON in the registry).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServicePosition {
    Bearer,
    Header { name: String },
    Basic { username: String },
    Body { field: String },
    /// Query parameter `param` set to the secret; the caller's pairs for it (any spelling) are removed.
    Query { param: String },
    /// Top-level JSON member `field` set to the secret; the caller's members of that name are removed.
    JsonBody { field: String },
}

/// Where the secret behind a descriptor lives. `Managed` secrets are addressed by the broker from the descriptor's
/// owner and this key; `External` carries the operator-registered pointer (`k8s:<name>#<key>` / `vault:..`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SvcSecret {
    Managed { key: String },
    External { r#ref: String },
}

/// One dynamic service the bearer may spend, signed by the coordinator (spec 4.3). The broker keeps no registry copy:
/// it re-checks owner, host binding, boundary and deny-list on every request against THIS descriptor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SvcDescriptor {
    pub id: Uuid,
    pub owner: Option<Uuid>,
    pub host: String,
    pub port: u16,
    pub path_prefix: String,
    pub position: ServicePosition,
    pub secret: SvcSecret,
    /// True for an operator `per_user` template instantiated for the principal (`owner` is still the principal and the
    /// secret is still `Managed { key: <template service uuid> }`). Only the broker's boundary-policy check reads it.
    #[serde(default)]
    pub template: bool,
}

/// The mint-side checks: count, principal shape, duplicate ids, owner == principal. (`verify` re-checks only the count.)
fn check_service_descriptors(pri: &str, svc: &[SvcDescriptor]) -> anyhow::Result<()> {
    if svc.len() > MAX_SVC_DESCRIPTORS {
        anyhow::bail!(
            "a broker token carries at most {MAX_SVC_DESCRIPTORS} service descriptors, got {}",
            svc.len()
        );
    }
    if !pri.is_empty() && Uuid::parse_str(pri).is_err() {
        anyhow::bail!("token principal '{pri}' is not a user uuid");
    }
    let mut seen = std::collections::HashSet::new();
    for d in svc {
        if !seen.insert(d.id) {
            anyhow::bail!("service descriptor {} appears twice", d.id);
        }
        if let Some(owner) = d.owner {
            if pri != owner.to_string() {
                anyhow::bail!(
                    "service descriptor {} is owned by a user other than the token's principal",
                    d.id
                );
            }
        }
    }
    Ok(())
}

/// `typ` of a coordinator-to-broker secret write token (spec 4.6), accepted only on the internal listener.
pub const TYP_SECRET_ADMIN: &str = "secret-admin";
/// The `aud` a `secret-admin` token is pinned to.
pub const BROKER_INTERNAL_AUDIENCE: &str = "broker-internal";

/// Claims of a `secret-admin` token. `op` is `secret_admin_op_hash(..)` of the one write it authorises; the broker
/// recomputes it from the request, so a token cannot be replayed against a different secret or value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretAdminClaims {
    pub typ: String,
    pub aud: String,
    pub jti: String,
    pub iat: i64,
    pub exp: i64,
    pub op: String,
}

fn op_field(h: &mut Sha256, bytes: Option<&[u8]>) {
    match bytes {
        Some(b) => {
            h.update([1u8]);
            h.update((b.len() as u64).to_be_bytes());
            h.update(b);
        }
        None => h.update([0u8]),
    }
}

/// `sha256` over `method, owner, key, host, port, sha256(value)` (spec 4.6), each field presence-tagged and length
/// prefixed so no bytes can move between fields, returned as lower-case hex. `None` and an empty string hash
/// differently. The value enters only as its own digest.
pub fn secret_admin_op_hash(
    method: &str,
    owner: Option<Uuid>,
    key: &str,
    binding: Option<&HostBinding>,
    value: Option<&str>,
) -> String {
    let mut h = Sha256::new();
    op_field(&mut h, Some(method.as_bytes()));
    op_field(
        &mut h,
        owner.map(|u| u.to_string()).as_deref().map(str::as_bytes),
    );
    op_field(&mut h, Some(key.as_bytes()));
    op_field(&mut h, binding.map(|b| b.host.as_bytes()));
    op_field(
        &mut h,
        binding
            .map(|b| b.port.to_string())
            .as_deref()
            .map(str::as_bytes),
    );
    op_field(
        &mut h,
        value
            .map(|v| Sha256::digest(v.as_bytes()))
            .as_ref()
            .map(|d| d.as_slice()),
    );
    hex_lower(&h.finalize())
}

/// Error code a workload sees when a call's identity token would exceed the
/// configured byte budget (spec §3.4). Never truncated: the call fails.
pub const IDENTITY_CLAIMS_TOO_LARGE: &str = "identity_claims_too_large";

/// A minted token over the configured byte budget (spec §3.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentityClaimsTooLarge {
    pub size: usize,
    pub max: usize,
}

impl std::fmt::Display for IdentityClaimsTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{IDENTITY_CLAIMS_TOO_LARGE}: the encoded identity token is {} bytes, the limit is {}",
            self.size, self.max
        )
    }
}

impl std::error::Error for IdentityClaimsTooLarge {}

/// `Ok` iff the FULL encoded compact JWS string is at most `max_bytes` bytes
/// (spec §3.4). The caller fails the one call closed on `Err`; nothing is ever
/// truncated to fit.
pub fn within_token_budget(token: &str, max_bytes: usize) -> Result<(), IdentityClaimsTooLarge> {
    if token.len() <= max_bytes {
        Ok(())
    } else {
        Err(IdentityClaimsTooLarge {
            size: token.len(),
            max: max_bytes,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DelegationMode {
    Turn,
    Service,
    /// A background task's nested calls: `sub` is the original principal, `via` the task's capability,
    /// `task_id` names the live task row that gateway admission checks on every call.
    Task,
}

/// Wire claims. Every field except the `Option`s is REQUIRED -- a missing
/// field is a deserialize error, i.e. fail closed, exactly as for `typ`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct DelegationTokenClaims {
    typ: String,
    aud: String,
    sub: String,
    via: String,
    mode: DelegationMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    channel_instance: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    conversation_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    task_id: Option<String>,
    /// The subagent run the token's holder runs inside (Turn mode only). Absent on tokens minted before the claim existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agent_run: Option<String>,
    /// Guard-chain hops (service-mode guards): absent on tokens minted before the claim existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    guard_hops: Option<u8>,
    /// The id of the in-flight call the token was minted for (Turn mode only; canonical uuid). Absent on Task and Service tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cid: Option<String>,
    /// The root task id of a budgeted task tree (Turn and Task modes only; canonical uuid). Absent when the tree has no budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tree: Option<String>,
    depth: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    epoch: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tsc: Option<TaskScopeClaim>,
    exp: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelegationClaims {
    pub sub: String,
    pub via: String,
    pub mode: DelegationMode,
    pub turn_id: Option<String>,
    pub channel_instance: Option<String>,
    pub conversation_ref: Option<String>,
    pub depth: u8,
    pub epoch: Option<i32>,
    pub task_id: Option<String>,
    /// The subagent run id (a UUID) when the token was minted for a capability call made inside a run; Turn mode only.
    pub agent_run: Option<String>,
    /// How many guard hops deep the holder runs: set on a guard's hook delegation (judged call's hops + 1) and copied
    /// unchanged by `mint_child`, so a guard's callees inherit the chain. `None` outside guard chains.
    pub guard_hops: Option<u8>,
    /// The id of the call this delegation was minted for (a canonical uuid); Turn mode only, copied unchanged by `mint_child`.
    pub cid: Option<String>,
    /// The root task id (a canonical uuid) of the budgeted task tree this delegation belongs to; Turn and Task modes only.
    pub tree: Option<String>,
    /// The task's target scope; no `Default`, every mint site says which it means. A scoped delegation is minted
    /// as `typ: "delegation-scoped"` and only in Turn or Task mode.
    pub scope: ScopeClaim,
}

impl DelegationClaims {
    /// A fixed canonical uuid for fixtures that need a turn-mode `cid`.
    #[doc(hidden)]
    pub fn test_turn_cid() -> String {
        "00000000-0000-4000-8000-0000000000c1".to_string()
    }

    /// A fixed canonical uuid for fixtures that need a `tree` claim.
    #[doc(hidden)]
    pub fn test_tree() -> String {
        "00000000-0000-4000-8000-0000000000e1".to_string()
    }
}

fn nonempty(v: &Option<String>) -> bool {
    v.as_deref().is_some_and(|s| !s.is_empty())
}

/// Shape rules (spec §4.1; task mode: background-tasks spec §8), enforced at BOTH mint and verify. Three
/// modes: turn (turn_id; an optional epoch is the turn's execution epoch), service (epoch) and task (task_id + the service epoch); each forbids the other modes' fields.
fn check_delegation_shape(c: &DelegationClaims) -> anyhow::Result<()> {
    if c.sub.is_empty() {
        anyhow::bail!("delegation sub must not be empty");
    }
    if c.via.is_empty() {
        anyhow::bail!("delegation via must not be empty");
    }
    if c.depth < 1 {
        anyhow::bail!("delegation depth must be >= 1");
    }
    if let Some(r) = &c.agent_run {
        if c.mode != DelegationMode::Turn {
            anyhow::bail!("only a turn-mode delegation may carry an agent_run");
        }
        if uuid::Uuid::parse_str(r).is_err() {
            anyhow::bail!("delegation agent_run must be a UUID");
        }
    }
    if matches!(c.scope, ScopeClaim::Scoped { .. }) && c.mode == DelegationMode::Service {
        anyhow::bail!("a scoped delegation is valid only in turn or task mode");
    }
    if c.cid.is_some() && c.mode != DelegationMode::Turn {
        anyhow::bail!("only a turn-mode delegation may carry a cid");
    }
    if let Some(t) = &c.tree {
        if c.mode == DelegationMode::Service {
            anyhow::bail!("a service-mode delegation must not carry a tree");
        }
        if !is_canonical_uuid(t) {
            anyhow::bail!("delegation tree is not a canonical uuid");
        }
    }
    match c.mode {
        DelegationMode::Turn => {
            if !(nonempty(&c.turn_id)
                && nonempty(&c.channel_instance)
                && nonempty(&c.conversation_ref))
            {
                anyhow::bail!(
                    "turn-mode delegation requires turn_id, channel_instance and conversation_ref"
                );
            }
            // A turn-mode `epoch` is the turn's EXECUTION epoch (docs/specs/2026-12-03-v2-scenario-review-fixes.md SR5), not a service
            // principal's `token_epoch`: absent means 0; a negative one is forged.
            if c.epoch.is_some_and(|e| e < 0) {
                anyhow::bail!("turn-mode delegation epoch (the execution epoch) must not be negative");
            }
            if c.task_id.is_some() {
                anyhow::bail!("turn-mode delegation must not carry a task_id");
            }
            match c.cid.as_deref() {
                Some(cid) if is_canonical_uuid(cid) => {}
                Some(_) => anyhow::bail!("turn-mode delegation cid is not a canonical uuid"),
                None => anyhow::bail!("turn-mode delegation requires a cid"),
            }
        }
        DelegationMode::Service => {
            if c.epoch.is_none() {
                anyhow::bail!("service-mode delegation requires an epoch");
            }
            if c.turn_id.is_some() || c.channel_instance.is_some() || c.conversation_ref.is_some() {
                anyhow::bail!("service-mode delegation must not carry turn fields");
            }
            if c.task_id.is_some() {
                anyhow::bail!("service-mode delegation must not carry a task_id");
            }
        }
        DelegationMode::Task => {
            if !(nonempty(&c.task_id)
                && nonempty(&c.channel_instance)
                && nonempty(&c.conversation_ref))
            {
                anyhow::bail!(
                    "task-mode delegation requires task_id, channel_instance and conversation_ref"
                );
            }
            if c.turn_id.is_some() {
                anyhow::bail!("task-mode delegation must not carry a turn_id");
            }
            // The epoch is the capability's SERVICE principal's `token_epoch` at mint (not the user's):
            // admission refuses the token once that principal is rotated (spec §17 C6).
            if c.epoch.is_none() {
                anyhow::bail!("task-mode delegation requires an epoch");
            }
        }
    }
    Ok(())
}

/// The `typ` a broker token minted for `scope` carries; `job` is true for a token of a registered Job.
fn broker_typ(scope: &ScopeClaim, job: bool) -> &'static str {
    match (scope, job) {
        (ScopeClaim::Scoped { .. }, _) => TYP_BROKER_SCOPED,
        (ScopeClaim::Unscoped, true) => TYP_BROKER_JOB,
        (ScopeClaim::Unscoped, false) => TYP_BROKER,
    }
}

/// The scope claim must be `Unscoped`: only Job tokens and per-call user-credential tokens may carry a scope.
fn ensure_unscoped(scope: &ScopeClaim, mint: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        matches!(scope, ScopeClaim::Unscoped),
        "{mint} cannot carry a target scope; a scoped token is minted for a Job or as a user-credential token"
    );
    Ok(())
}

/// `jid` is a canonical uuid: lower case, hyphenated, 36 characters. Anything else is refused, never normalised.
fn is_canonical_uuid(s: &str) -> bool {
    canonical_uuid(s).is_some()
}

/// The uuid `s` spells when `s` is canonical (lower case, hyphenated, 36 characters), else `None`: anything else `Uuid` would also parse
/// (upper case, braces, simple form, urn) is not one. The one definition of "canonical" for job ids, here and in the coordinator.
pub fn canonical_uuid(s: &str) -> Option<Uuid> {
    let id = Uuid::parse_str(s).ok()?;
    (s.len() == 36 && id.hyphenated().to_string() == s).then_some(id)
}

/// The `typ` matrix of a verified broker token (docs/specs/2026-12-25-v2-token-binding.md 4.8): which claims each `typ`
/// requires and forbids. Any other `typ` is not a broker token.
fn check_broker_typ_shape(c: &Claims) -> anyhow::Result<()> {
    match c.typ.as_str() {
        TYP_BROKER => {
            anyhow::ensure!(c.tsc.is_none(), "a broker token must not carry a target scope");
            anyhow::ensure!(c.jid.is_empty(), "a broker token must not carry a job id");
        }
        TYP_BROKER_JOB => {
            anyhow::ensure!(c.tsc.is_none(), "a broker-job token must not carry a target scope");
            check_jid_is_workload(c)?;
        }
        TYP_BROKER_SCOPED => {
            let tsc = c
                .tsc
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("a broker-scoped token must carry a target scope"))?;
            Uuid::parse_str(&tsc.root)
                .map_err(|_| anyhow::anyhow!("token scope root '{}' is not a task uuid", tsc.root))?;
            if c.jid.is_empty() {
                check_user_credential_shape(c)?;
            } else {
                check_jid_is_workload(c)?;
            }
        }
        other => anyhow::bail!("token typ '{other}' is not a broker token"),
    }
    Ok(())
}

/// A Job token's `jid` is a canonical uuid and is the `workload`.
fn check_jid_is_workload(c: &Claims) -> anyhow::Result<()> {
    anyhow::ensure!(
        is_canonical_uuid(&c.jid),
        "token job id '{}' is not a canonical uuid",
        c.jid
    );
    anyhow::ensure!(c.jid == c.workload, "token job id differs from its workload");
    Ok(())
}

/// The per-call user-credential shape of a scoped token (no `jid`): a capability call's one-shot token. The 120 s bound
/// is measured against verify-time now (the token has no `iat`); mint enforces `ttl <= 120`.
fn check_user_credential_shape(c: &Claims) -> anyhow::Result<()> {
    anyhow::ensure!(
        c.workload.starts_with("capability:"),
        "a broker-scoped token without a job id must be a capability user-credential token"
    );
    anyhow::ensure!(c.creds.is_empty(), "a scoped user-credential token carries no credentials");
    anyhow::ensure!(
        !c.pri.is_empty() && c.pri == c.sub,
        "a scoped user-credential token acts for its own principal"
    );
    anyhow::ensure!(!c.tid.is_empty(), "a scoped user-credential token names its turn");
    anyhow::ensure!(!c.svc.is_empty(), "a scoped user-credential token carries service descriptors");
    let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())?;
    anyhow::ensure!(
        c.exp <= now.saturating_add(USER_CREDENTIAL_TTL.as_secs() as i64),
        "a scoped user-credential token may not live longer than {} seconds",
        USER_CREDENTIAL_TTL.as_secs()
    );
    Ok(())
}

/// Ed25519 signing/verification keys, addressed by `kid`: the broker's key ring. A newtype over
/// `kubeclaw_capability_sdk::KeyRing` (generate, JSON, load, rotate, the identity mints and the signing primitives live
/// there and are reached through `Deref`/`DerefMut`) plus the broker's own mints and verifiers (broker, tunnel, service,
/// user-credential, delegation and secret-admin tokens).
///
/// The serialised form (`to_json`) contains the private key **in the clear**: it is written only to a Kubernetes Secret
/// mounted at mode 0400 and must never be logged. `load` refuses a file with any "other" permission bit. `Clone` because the coordinator
/// loads one ring at startup and hands independent copies to every component that mints its own tokens.
#[derive(Debug, Clone)]
pub struct KeyRing(kubeclaw_capability_sdk::KeyRing);

impl std::ops::Deref for KeyRing {
    type Target = kubeclaw_capability_sdk::KeyRing;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for KeyRing {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl KeyRing {
    /// Generates a fresh keypair as the sole, active key under `active_kid` (see the SDK's `KeyRing::generate`).
    pub fn generate(active_kid: &str) -> KeyRing {
        KeyRing(kubeclaw_capability_sdk::KeyRing::generate(active_kid))
    }

    /// Reconstructs a ring from `to_json`'s output (see the SDK's `KeyRing::from_json`).
    pub fn from_json(s: &str) -> anyhow::Result<KeyRing> {
        kubeclaw_capability_sdk::KeyRing::from_json(s).map(KeyRing)
    }

    /// Loads a ring from a file on disk: the only way the `kubeclaw-broker` binary ever obtains one (see the SDK's
    /// `KeyRing::load`; a world-readable file is refused).
    pub fn load(path: &std::path::Path) -> anyhow::Result<KeyRing> {
        kubeclaw_capability_sdk::KeyRing::load(path).map(KeyRing)
    }

    /// Mints a capability token naming exactly `creds` — no more, no
    /// implicit "everything this principal could have". `workload` and
    /// `principal` bind the token to who asked and on whose behalf; `ttl`
    /// bounds its blast radius in time even if it leaks.
    pub fn mint(
        &self,
        workload: &str,
        principal: &str,
        creds: &[CredentialId],
        ttl: Duration,
        scope: &ScopeClaim,
    ) -> anyhow::Result<String> {
        self.mint_until(
            workload,
            principal,
            creds,
            kubeclaw_capability_sdk::KeyRing::expiry_secs(ttl)?,
            scope,
        )
    }

    /// Like `mint`, but the caller states the absolute expiry (unix seconds). The G6b exchange hands it the SAME
    /// `expires_at` it reports in the response, so the token's `exp` and the stated instant are one integer and there
    /// is no second clock read. The caller owns the sanity of `exp` (the exchange derives it from the ServiceAccount
    /// token's own `exp`, bounded to 15 minutes); `verify` enforces it with zero leeway.
    pub fn mint_until(
        &self,
        workload: &str,
        principal: &str,
        creds: &[CredentialId],
        exp: i64,
        scope: &ScopeClaim,
    ) -> anyhow::Result<String> {
        ensure_unscoped(scope, "a plain broker token")?;
        let claims = Claims {
            sub: principal.to_string(),
            workload: workload.to_string(),
            creds: creds.iter().map(|c| c.0.clone()).collect(),
            exp,
            typ: TYP_BROKER.to_string(),
            pri: String::new(),
            svc: Vec::new(),
            svc_exp: 0,
            tid: String::new(),
            tsc: None,
            jid: String::new(),
        };
        self.sign_claims_scoped(&claims)
    }

    /// The token of a registered Job: names the principal this token acts for and the dynamic services it may spend
    /// (spec 4.3), and carries `jid`, the Job's id, which is also the `workload`. `typ` is `broker-job`, or
    /// `broker-scoped` when `scope` is scoped. This is the only function that sets `jid`.
    /// Refuses more than `MAX_SVC_DESCRIPTORS` descriptors, a `pri` that is neither empty nor a uuid, a duplicate
    /// descriptor id, and any descriptor whose `owner` is not exactly `pri`: the coordinator can never sign a token
    /// that acts for one user with another user's service (property P4, first half; the broker re-checks).
    /// The token lives the full `ttl`; only the descriptors are capped: `svc_exp = min(now + SERVICE_TOKEN_MAX_TTL,
    /// exp)` (zero when there are none), so a long-running job keeps its catalog credentials but its services stop
    /// within 15 minutes.
    #[allow(clippy::too_many_arguments)]
    pub fn mint_job_with_services(
        &self,
        jid: Uuid,
        principal: &str,
        creds: &[CredentialId],
        pri: &str,
        svc: &[SvcDescriptor],
        ttl: Duration,
        scope: &ScopeClaim,
    ) -> anyhow::Result<String> {
        let exp = kubeclaw_capability_sdk::KeyRing::expiry_secs(ttl)?;
        let svc_exp = if svc.is_empty() {
            0
        } else {
            let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())?;
            exp.min(now + SERVICE_TOKEN_MAX_TTL.as_secs() as i64)
        };
        let jid = jid.to_string();
        self.mint_services_signed(&jid, principal, creds, pri, svc, exp, svc_exp, "", scope, &jid)
    }

    /// A plain (non-Job) token with services, with the caller stating the absolute expiry (the G6b exchange reports the same `exp`). With
    /// descriptors an `exp` more than `SERVICE_TOKEN_MAX_TTL` (+1 s) ahead is refused rather than clamped: the caller
    /// owns the sanity of a value it also reports to the client. The descriptors then live exactly as long as the
    /// token (`svc_exp = exp`).
    #[allow(clippy::too_many_arguments)]
    pub fn mint_with_services_until(
        &self,
        workload: &str,
        principal: &str,
        creds: &[CredentialId],
        pri: &str,
        svc: &[SvcDescriptor],
        exp: i64,
        scope: &ScopeClaim,
    ) -> anyhow::Result<String> {
        ensure_unscoped(scope, "a plain broker token")?;
        if !svc.is_empty() {
            let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())?;
            anyhow::ensure!(
                exp <= now + SERVICE_TOKEN_MAX_TTL.as_secs() as i64 + 1,
                "a token with service descriptors may not live longer than {} seconds",
                SERVICE_TOKEN_MAX_TTL.as_secs()
            );
        }
        let svc_exp = if svc.is_empty() { 0 } else { exp };
        self.mint_services_signed(workload, principal, creds, pri, svc, exp, svc_exp, "", scope, "")
    }

    /// The per-call token of a capability's `user_credentials` (forgejo #118): `typ` broker, `sub = pri = <principal uuid>`,
    /// `creds = []`, the user's descriptors, `tid = <turn id>`, `exp = now + ttl` and `svc_exp = exp`. Refuses a `ttl` above
    /// `USER_CREDENTIAL_TTL`, an empty `svc`, an empty or non-uuid `pri`, an empty `turn_id`, and any descriptor whose
    /// `owner` is not exactly `Some(pri)` (the coordinator can never sign another user's, or a shared, descriptor into a
    /// per-user token; the broker re-checks `owner == pri` on every `/s/` request). Duplicate ids and more than
    /// `MAX_SVC_DESCRIPTORS` are refused by `check_service_descriptors`. A scoped token lives at most
    /// `USER_CREDENTIAL_TTL` less `SCOPED_USER_CREDENTIAL_SKEW`, whatever `ttl` says.
    pub fn mint_user_credentials(
        &self,
        workload: &str,
        pri: &str,
        svc: &[SvcDescriptor],
        turn_id: &str,
        ttl: Duration,
        scope: &ScopeClaim,
    ) -> anyhow::Result<String> {
        anyhow::ensure!(
            ttl <= USER_CREDENTIAL_TTL,
            "a user-credential token may not live longer than {} seconds",
            USER_CREDENTIAL_TTL.as_secs()
        );
        anyhow::ensure!(
            !svc.is_empty(),
            "a user-credential token carries at least one service descriptor"
        );
        anyhow::ensure!(!pri.is_empty(), "a user-credential token needs a principal");
        anyhow::ensure!(
            !turn_id.is_empty(),
            "a user-credential token needs the turn id it was minted for"
        );
        anyhow::ensure!(
            matches!(scope, ScopeClaim::Unscoped) || workload.starts_with("capability:"),
            "a scoped user-credential token is minted for a capability call (workload 'capability:<name>')"
        );
        let owner = Uuid::parse_str(pri)
            .map_err(|_| anyhow::anyhow!("token principal '{pri}' is not a user uuid"))?;
        anyhow::ensure!(
            svc.iter().all(|d| d.owner == Some(owner)),
            "every descriptor in a user-credential token must be owned by its principal"
        );
        // `verify` holds a scoped token of this shape to `USER_CREDENTIAL_TTL` past ITS clock, so one minted at the full
        // lifetime would be refused by a verifier whose clock is a moment behind the minter's. Mint it short of the bound.
        let ttl = match scope {
            ScopeClaim::Scoped { .. } => ttl.min(USER_CREDENTIAL_TTL.saturating_sub(SCOPED_USER_CREDENTIAL_SKEW)),
            ScopeClaim::Unscoped => ttl,
        };
        let exp = kubeclaw_capability_sdk::KeyRing::expiry_secs(ttl)?;
        self.mint_services_signed(workload, pri, &[], pri, svc, exp, exp, turn_id, scope, "")
    }

    #[allow(clippy::too_many_arguments)]
    fn mint_services_signed(
        &self,
        workload: &str,
        principal: &str,
        creds: &[CredentialId],
        pri: &str,
        svc: &[SvcDescriptor],
        exp: i64,
        svc_exp: i64,
        tid: &str,
        scope: &ScopeClaim,
        jid: &str,
    ) -> anyhow::Result<String> {
        check_service_descriptors(pri, svc)?;
        let claims = Claims {
            sub: principal.to_string(),
            workload: workload.to_string(),
            creds: creds.iter().map(|c| c.0.clone()).collect(),
            exp,
            typ: broker_typ(scope, !jid.is_empty()).to_string(),
            pri: pri.to_string(),
            svc: svc.to_vec(),
            svc_exp,
            tid: tid.to_string(),
            tsc: TaskScopeClaim::of(scope),
            jid: jid.to_string(),
        };
        self.sign_claims_scoped(&claims)
    }

    /// Signs broker claims; a token that carries a scope is refused above `SCOPED_TOKEN_MAX_BYTES`, never shortened.
    fn sign_claims_scoped(&self, claims: &Claims) -> anyhow::Result<String> {
        let token = self.sign(claims)?;
        if claims.tsc.is_some() {
            check_scoped_len(&token, SCOPED_TOKEN_MAX_BYTES)?;
        }
        Ok(token)
    }

    /// Signs ARBITRARY broker claims with no mint-side checks. Test-only (compiled only with the `test-support` feature, which no shipped binary enables): lets the broker's own verify-side defences
    /// (owner != principal, empty principal, ...) be exercised with a token the real mint would refuse to produce.
    /// Not a privilege escalation: whoever holds the keyring can sign anything anyway.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn sign_claims_unchecked_for_tests(&self, claims: &Claims) -> anyhow::Result<String> {
        self.sign(claims)
    }

    /// The absolute expiry (unix seconds) a token minted now with `ttl` carries: one clock read, to be passed to
    /// `mint_until` / `mint_tunnel_until` by a caller that also reports the expiry.
    pub fn expiry_secs(ttl: Duration) -> anyhow::Result<i64> {
        kubeclaw_capability_sdk::KeyRing::expiry_secs(ttl)
    }

    /// Mints a tunnel token -- structurally identical to `mint` (same
    /// `Claims` payload: `sub`/`workload`/`creds`/`exp`), differing only in
    /// `typ`. No separate claims struct (unlike `mint_identity`'s
    /// `IdentityTokenClaims`): a tunnel token names credential ids exactly
    /// like a broker token does, it is only checked at a different
    /// endpoint (T13(ii), T19) against a different required `typ`.
    /// Reachable only from the coordinator's admin mint route (T18) -- the
    /// offline `mint-workload-token` CLI calls `mint`, never this.
    pub fn mint_tunnel(
        &self,
        workload: &str,
        principal: &str,
        creds: &[CredentialId],
        ttl: Duration,
    ) -> anyhow::Result<String> {
        let exp = kubeclaw_capability_sdk::KeyRing::expiry_secs(ttl)?;
        self.mint_tunnel_until(workload, principal, creds, exp)
    }

    /// Like `mint_tunnel`, but the caller states the absolute expiry (unix seconds), so a caller that also reports the
    /// expiry reads the clock once and the token's `exp` and the reported instant are one integer.
    pub fn mint_tunnel_until(
        &self,
        workload: &str,
        principal: &str,
        creds: &[CredentialId],
        exp: i64,
    ) -> anyhow::Result<String> {
        let claims = Claims {
            sub: principal.to_string(),
            workload: workload.to_string(),
            creds: creds.iter().map(|c| c.0.clone()).collect(),
            exp,
            typ: TYP_TUNNEL.to_string(),
            pri: String::new(),
            svc: Vec::new(),
            svc_exp: 0,
            tid: String::new(),
            tsc: None,
            jid: String::new(),
        };
        self.sign(&claims)
    }

    /// Verifies signature, key freshness, expiry and `typ`, fully
    /// fail-closed: an unknown `kid`, a bad signature, an expired token, or
    /// `typ != TYP_BROKER` (e.g. an identity token presented here) are all
    /// `Err`, never a `Claims` with an empty or partial `creds`. The one
    /// difference from the signed claims: once `svc_exp` has passed, the
    /// returned `svc` is empty (the token still holds for its `creds`).
    pub fn verify(&self, token: &str) -> anyhow::Result<Claims> {
        let decoding_key = self.decoding_key(token)?;

        // The broker mints and verifies on its own clock — there is no
        // second host's clock skew to tolerate. Leeway would only widen the
        // window in which an expired token remains usable, which is the
        // opposite of what a credential broker wants.
        let mut validation = Validation::new(Algorithm::EdDSA);
        validation.leeway = 0;

        let mut data = jsonwebtoken::decode::<Claims>(token, &decoding_key, &validation)?;
        check_broker_typ_shape(&data.claims)?;
        if data.claims.svc.len() > MAX_SVC_DESCRIPTORS {
            anyhow::bail!(
                "broker token carries {} service descriptors (maximum {MAX_SVC_DESCRIPTORS})",
                data.claims.svc.len()
            );
        }
        if !data.claims.svc.is_empty() {
            // Fail closed: descriptors need their own expiry, and it can never outlive the token.
            anyhow::ensure!(
                data.claims.svc_exp != 0,
                "broker token carries service descriptors but no svc_exp"
            );
            anyhow::ensure!(
                data.claims.svc_exp <= data.claims.exp,
                "broker token svc_exp is later than its exp"
            );
            let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())?;
            if now >= data.claims.svc_exp {
                // The token stays valid for its catalog creds; the services are gone (same refusal as an unknown one).
                data.claims.svc.clear();
            }
        }
        Ok(data.claims)
    }

    /// Mirrors `verify` exactly except for the required `typ` -- see that
    /// function's doc comment for the fail-closed discipline (unknown kid,
    /// bad signature, expiry, wrong typ are all `Err`, never a `Claims`
    /// built from a token that failed any one of those checks).
    pub fn verify_tunnel(&self, token: &str) -> anyhow::Result<Claims> {
        let decoding_key = self.decoding_key(token)?;
        let mut validation = Validation::new(Algorithm::EdDSA);
        validation.leeway = 0;
        let data = jsonwebtoken::decode::<Claims>(token, &decoding_key, &validation)?;
        if data.claims.typ != TYP_TUNNEL {
            anyhow::bail!("token typ '{}' is not a tunnel token", data.claims.typ);
        }
        anyhow::ensure!(
            data.claims.tsc.is_none(),
            "a tunnel token must not carry a target scope"
        );
        anyhow::ensure!(data.claims.jid.is_empty(), "a tunnel token must not carry a job id");
        Ok(data.claims)
    }

    /// Mints a gateway delegation token. Coordinator-side only: the
    /// verify-only ring a capability receives has no counterpart.
    pub fn mint_delegation(&self, c: &DelegationClaims, ttl: Duration) -> anyhow::Result<String> {
        check_delegation_shape(c)?;
        let exp = kubeclaw_capability_sdk::KeyRing::expiry_secs(ttl)?;
        let tsc = TaskScopeClaim::of(&c.scope);
        let typ = if tsc.is_some() { TYP_DELEGATION_SCOPED } else { TYP_DELEGATION };
        let token = self.sign(&DelegationTokenClaims {
            typ: typ.to_string(),
            aud: GATEWAY_AUDIENCE.to_string(),
            sub: c.sub.clone(),
            via: c.via.clone(),
            mode: c.mode,
            turn_id: c.turn_id.clone(),
            channel_instance: c.channel_instance.clone(),
            conversation_ref: c.conversation_ref.clone(),
            task_id: c.task_id.clone(),
            agent_run: c.agent_run.clone(),
            guard_hops: c.guard_hops,
            cid: c.cid.clone(),
            tree: c.tree.clone(),
            depth: c.depth,
            epoch: c.epoch,
            tsc,
            exp,
        })?;
        if matches!(c.scope, ScopeClaim::Scoped { .. }) {
            check_scoped_len(&token, SCOPED_TOKEN_MAX_BYTES)?;
        }
        Ok(token)
    }

    /// Fail-closed on unknown `kid`, signature, expiry, `typ != "delegation"`,
    /// absent/other `aud`, and shape-rule violations.
    pub fn verify_delegation(&self, token: &str) -> anyhow::Result<DelegationClaims> {
        self.verify_delegation_with_exp(token).map(|(claims, _)| claims)
    }

    /// `verify_delegation`, also returning the verified token's `exp` (unix seconds): the same checks, the same token, so a caller that
    /// bounds work by the token's life reads the value that was just verified instead of decoding the payload again.
    pub fn verify_delegation_with_exp(&self, token: &str) -> anyhow::Result<(DelegationClaims, i64)> {
        let decoding_key = self.decoding_key(token)?;
        let mut validation = Validation::new(Algorithm::EdDSA);
        validation.leeway = 0;
        // Three layers. jsonwebtoken validates `aud` only when the claim is
        // PRESENT, so `set_audience` is what refuses a present-but-wrong
        // `aud`. A token with NO `aud` is refused by `set_required_spec_claims`
        // below AND by the required `aud` field of `DelegationTokenClaims`
        // (a deserialize error), so it stays refused if either ever changes.
        validation.set_audience(&[GATEWAY_AUDIENCE]);
        validation.set_required_spec_claims(&["exp", "aud"]);
        let data =
            jsonwebtoken::decode::<DelegationTokenClaims>(token, &decoding_key, &validation)?;
        let w = data.claims;
        let scope = match (w.typ.as_str(), w.tsc) {
            (TYP_DELEGATION, None) => ScopeClaim::Unscoped,
            (TYP_DELEGATION_SCOPED, Some(tsc)) => tsc.into_scope()?,
            (TYP_DELEGATION, Some(_)) => {
                anyhow::bail!("a delegation token must not carry a target scope")
            }
            (TYP_DELEGATION_SCOPED, None) => {
                anyhow::bail!("a delegation-scoped token must carry a target scope")
            }
            (other, _) => anyhow::bail!("token typ '{other}' is not a delegation token"),
        };
        let claims = DelegationClaims {
            sub: w.sub,
            via: w.via,
            mode: w.mode,
            turn_id: w.turn_id,
            channel_instance: w.channel_instance,
            conversation_ref: w.conversation_ref,
            depth: w.depth,
            epoch: w.epoch,
            task_id: w.task_id,
            agent_run: w.agent_run,
            guard_hops: w.guard_hops,
            cid: w.cid,
            tree: w.tree,
            scope,
        };
        check_delegation_shape(&claims)?;
        Ok((claims, w.exp))
    }

}

/// Longest `exp - iat` a secret-admin token may have and still verify (spec §4.6: "≤ 30 s").
pub const SECRET_ADMIN_MAX_LIFETIME_SECS: i64 = 30;
/// What `mint_secret_admin` actually uses: well inside the bound, so ordinary scheduling delay
/// between mint and use never trips it, and a verifier's bound check is not the only thing
/// keeping a token short.
pub const SECRET_ADMIN_TOKEN_TTL_SECS: i64 = 20;
/// How far in the future a token's `iat` may be (clock skew between coordinator and broker). A
/// larger skew would stretch the effective validity past `SECRET_ADMIN_MAX_LIFETIME_SECS`.
const SECRET_ADMIN_MAX_IAT_SKEW_SECS: i64 = 10;
const SECRET_ADMIN_MAX_JTI_LEN: usize = 64;

impl KeyRing {
    /// Mints the single-use token the coordinator presents on the broker's internal listener
    /// (8444). `op` is `secret_admin_op_hash(...)` over the exact request about to be sent: the
    /// token authorises that one write and nothing else, the broker recomputes the hash from the
    /// body it actually received. `typ` is `secret-admin` and `aud` is `broker-internal`, so
    /// neither 8443's verifiers nor any other `verify_*` here will accept it.
    pub fn mint_secret_admin(&self, op: &str) -> anyhow::Result<String> {
        if op.len() != 64 || !op.bytes().all(|b| b.is_ascii_hexdigit()) {
            anyhow::bail!(
                "secret-admin op must be a 64-character hex digest (secret_admin_op_hash)"
            );
        }
        let iat = kubeclaw_capability_sdk::KeyRing::expiry_secs(Duration::ZERO)?;
        let exp = iat
            .checked_add(SECRET_ADMIN_TOKEN_TTL_SECS)
            .ok_or_else(|| anyhow::anyhow!("secret-admin token expiry overflows i64"))?;
        self.sign(&SecretAdminClaims {
            typ: TYP_SECRET_ADMIN.to_string(),
            aud: BROKER_INTERNAL_AUDIENCE.to_string(),
            jti: uuid::Uuid::new_v4().to_string(),
            iat,
            exp,
            op: op.to_string(),
        })
    }
}

/// The broker-side verifier of secret-admin tokens, as an extension trait on the SDK's `VerifyingKeyRing` (the SDK knows
/// nothing of secret-admin tokens). Import the trait to call `verify_secret_admin*`.
pub trait SecretAdminVerify {
    /// Fully fail-closed verification of a secret-admin token against the current clock.
    fn verify_secret_admin(&self, token: &str) -> anyhow::Result<SecretAdminClaims>;
    /// `verify_secret_admin` against an explicit `now` (Unix seconds).
    fn verify_secret_admin_at(&self, token: &str, now: i64) -> anyhow::Result<SecretAdminClaims>;
}

impl SecretAdminVerify for VerifyingKeyRing {
    /// Fully fail-closed verification of a secret-admin token: unknown `kid`, bad signature,
    /// expiry (zero leeway), `aud != broker-internal`, `typ != secret-admin`, a lifetime outside
    /// `1..=30` seconds, an `iat` more than 10 s in the future, or a missing/oversized `jti` are
    /// all `Err`. Single-use of the `jti` and the `op` comparison are the listener's job
    /// (`internal.rs`), because they need state and the request body.
    fn verify_secret_admin(&self, token: &str) -> anyhow::Result<SecretAdminClaims> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| anyhow::anyhow!("system clock is before the Unix epoch: {e}"))?
            .as_secs();
        let now = i64::try_from(now).map_err(|_| anyhow::anyhow!("system time overflows i64"))?;
        self.verify_secret_admin_at(token, now)
    }

    /// `verify_secret_admin` against an explicit `now` (Unix seconds), so the listener's single-use set and the
    /// verifier agree on one clock. Expiry is `exp < now` with zero leeway: a token is still valid AT `exp`.
    fn verify_secret_admin_at(
        &self,
        token: &str,
        now: i64,
    ) -> anyhow::Result<SecretAdminClaims> {
        let decoding_key = self.decoding_key(token)?;

        let mut validation = Validation::new(Algorithm::EdDSA);
        validation.leeway = 0;
        validation.set_audience(&[BROKER_INTERNAL_AUDIENCE]);
        validation.set_required_spec_claims(&["exp", "aud"]);
        // Expiry is checked below against the injected `now` (same rule as jsonwebtoken: expired iff exp < now).
        validation.validate_exp = false;
        let claims =
            jsonwebtoken::decode::<SecretAdminClaims>(token, &decoding_key, &validation)?.claims;

        if claims.exp < now {
            anyhow::bail!("secret-admin token has expired");
        }
        if claims.typ != TYP_SECRET_ADMIN {
            anyhow::bail!("token typ '{}' is not a secret-admin token", claims.typ);
        }
        let lifetime = claims
            .exp
            .checked_sub(claims.iat)
            .ok_or_else(|| anyhow::anyhow!("secret-admin token timestamps overflow"))?;
        if !(1..=SECRET_ADMIN_MAX_LIFETIME_SECS).contains(&lifetime) {
            anyhow::bail!(
                "secret-admin token lifetime {lifetime}s is outside 1..={SECRET_ADMIN_MAX_LIFETIME_SECS}s"
            );
        }
        if claims.jti.is_empty() || claims.jti.len() > SECRET_ADMIN_MAX_JTI_LEN {
            anyhow::bail!("secret-admin token has no usable jti");
        }
        if claims.iat > now.saturating_add(SECRET_ADMIN_MAX_IAT_SKEW_SECS) {
            anyhow::bail!("secret-admin token iat is in the future");
        }
        Ok(claims)
    }
}

/// `typ` of the broker-to-coordinator egress-event report token (cycle E1, spec V3).
pub const TYP_EGRESS_REPORT: &str = "egress-report";
/// The `aud` an `egress-report` token is pinned to.
pub const EGRESS_REPORT_AUDIENCE: &str = "coordinator";
/// How long a minted `egress-report` token lives (spec V3: 120 s; the reporter re-mints at most every 60 s).
pub const EGRESS_REPORT_TTL_SECS: i64 = 120;
const EGRESS_REPORT_MAX_JTI_LEN: usize = 64;

/// Claims of an `egress-report` token: `{typ:"egress-report", aud:"coordinator", jti, iat, exp}` and nothing else. It
/// authorises exactly one thing: posting a batch of denied-egress events to the coordinator's `/v1/egress-events`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EgressReportClaims {
    pub typ: String,
    pub aud: String,
    pub jti: String,
    pub iat: i64,
    pub exp: i64,
}

impl KeyRing {
    /// Mints an `egress-report` token (`typ` `egress-report`, `aud` `coordinator`, 120 s TTL). No other verifier accepts it.
    pub fn mint_egress_report(&self) -> anyhow::Result<String> {
        let iat = kubeclaw_capability_sdk::KeyRing::expiry_secs(Duration::ZERO)?;
        let exp = iat
            .checked_add(EGRESS_REPORT_TTL_SECS)
            .ok_or_else(|| anyhow::anyhow!("egress-report token expiry overflows i64"))?;
        self.sign(&EgressReportClaims {
            typ: TYP_EGRESS_REPORT.to_string(),
            aud: EGRESS_REPORT_AUDIENCE.to_string(),
            jti: uuid::Uuid::new_v4().to_string(),
            iat,
            exp,
        })
    }
}

/// The coordinator-side verifier of `egress-report` tokens, as an extension trait on the SDK's `VerifyingKeyRing`.
pub trait EgressReportVerify {
    /// Fully fail-closed verification against the current clock.
    fn verify_egress_report(&self, token: &str) -> anyhow::Result<EgressReportClaims>;
}

impl EgressReportVerify for VerifyingKeyRing {
    /// Unknown `kid`, bad signature, expiry (zero leeway), `aud != coordinator`, `typ != egress-report`, a lifetime
    /// outside `1..=120` seconds, or a missing/oversized `jti` are all `Err`.
    fn verify_egress_report(&self, token: &str) -> anyhow::Result<EgressReportClaims> {
        let decoding_key = self.decoding_key(token)?;
        let mut validation = Validation::new(Algorithm::EdDSA);
        validation.leeway = 0;
        validation.set_audience(&[EGRESS_REPORT_AUDIENCE]);
        validation.set_required_spec_claims(&["exp", "aud"]);
        let claims =
            jsonwebtoken::decode::<EgressReportClaims>(token, &decoding_key, &validation)?.claims;
        if claims.typ != TYP_EGRESS_REPORT {
            anyhow::bail!("token typ '{}' is not an egress-report token", claims.typ);
        }
        let lifetime = claims
            .exp
            .checked_sub(claims.iat)
            .ok_or_else(|| anyhow::anyhow!("egress-report token timestamps overflow"))?;
        if !(1..=EGRESS_REPORT_TTL_SECS).contains(&lifetime) {
            anyhow::bail!("egress-report token lifetime {lifetime}s is outside 1..={EGRESS_REPORT_TTL_SECS}s");
        }
        if claims.jti.is_empty() || claims.jti.len() > EGRESS_REPORT_MAX_JTI_LEN {
            anyhow::bail!("egress-report token has no usable jti");
        }
        Ok(claims)
    }
}

/// Claims of a `broker-job-query` token: `{typ:"broker-job-query", aud:"coordinator", jid, jti, iat, exp}` and nothing
/// else. It authorises exactly one thing: asking the coordinator's Job registry route about the Job `jid`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokerJobQueryClaims {
    pub typ: String,
    pub aud: String,
    pub jid: String,
    pub jti: String,
    pub iat: i64,
    pub exp: i64,
}

impl KeyRing {
    /// Mints a `broker-job-query` token for `jid` (`aud` `coordinator`, `BROKER_JOB_QUERY_TTL_SECS` lifetime). No other
    /// verifier accepts it.
    pub fn mint_job_query(&self, jid: Uuid) -> anyhow::Result<String> {
        let iat = kubeclaw_capability_sdk::KeyRing::expiry_secs(Duration::ZERO)?;
        let exp = iat
            .checked_add(BROKER_JOB_QUERY_TTL_SECS)
            .ok_or_else(|| anyhow::anyhow!("broker-job-query token expiry overflows i64"))?;
        self.sign(&BrokerJobQueryClaims {
            typ: TYP_BROKER_JOB_QUERY.to_string(),
            aud: BROKER_JOB_QUERY_AUDIENCE.to_string(),
            jid: jid.to_string(),
            jti: Uuid::new_v4().to_string(),
            iat,
            exp,
        })
    }
}

/// The coordinator-side verifier of `broker-job-query` tokens, as an extension trait on the SDK's `VerifyingKeyRing`.
pub trait BrokerJobQueryVerify {
    /// Fully fail-closed verification against the current clock. The caller compares `jid` with the route's path.
    fn verify_broker_job_query(&self, token: &str) -> anyhow::Result<BrokerJobQueryClaims>;
}

impl BrokerJobQueryVerify for VerifyingKeyRing {
    /// Unknown `kid`, bad signature, expiry (zero leeway), `aud != coordinator`, `typ != broker-job-query`, a lifetime
    /// outside `1..=30` seconds, a `jid` that is not a canonical uuid, or a missing/oversized `jti` are all `Err`.
    fn verify_broker_job_query(&self, token: &str) -> anyhow::Result<BrokerJobQueryClaims> {
        let decoding_key = self.decoding_key(token)?;
        let mut validation = Validation::new(Algorithm::EdDSA);
        validation.leeway = 0;
        validation.set_audience(&[BROKER_JOB_QUERY_AUDIENCE]);
        validation.set_required_spec_claims(&["exp", "aud"]);
        let claims =
            jsonwebtoken::decode::<BrokerJobQueryClaims>(token, &decoding_key, &validation)?.claims;
        if claims.typ != TYP_BROKER_JOB_QUERY {
            anyhow::bail!("token typ '{}' is not a broker-job-query token", claims.typ);
        }
        let lifetime = claims
            .exp
            .checked_sub(claims.iat)
            .ok_or_else(|| anyhow::anyhow!("broker-job-query token timestamps overflow"))?;
        if !(1..=BROKER_JOB_QUERY_TTL_SECS).contains(&lifetime) {
            anyhow::bail!(
                "broker-job-query token lifetime {lifetime}s is outside 1..={BROKER_JOB_QUERY_TTL_SECS}s"
            );
        }
        if !is_canonical_uuid(&claims.jid) {
            anyhow::bail!("broker-job-query token job id is not a canonical uuid");
        }
        let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())?;
        if claims.exp > now.saturating_add(BROKER_JOB_QUERY_TTL_SECS) {
            anyhow::bail!("broker-job-query token expires more than {BROKER_JOB_QUERY_TTL_SECS}s from now");
        }
        if claims.jti.is_empty() || claims.jti.len() > BROKER_JOB_QUERY_MAX_JTI_LEN {
            anyhow::bail!("broker-job-query token has no usable jti");
        }
        Ok(claims)
    }
}

/// `typ` of a file retrieval token (docs/specs/2026-12-30-v2-run-file-export.md 8.6).
pub const TYP_EXPORT_READ: &str = "export-read";
/// The `aud` a file retrieval token is pinned to: never the gateway's, so it can never act as a delegation, and no delegation as it.
pub const EXPORT_AUDIENCE: &str = "kubeclaw-export";
/// Longest `exp - iat` a file retrieval token may have: 30 days plus the longest export retention (90 days).
pub const EXPORT_READ_MAX_LIFETIME_SECS: i64 = 30 * 86400 + 7_776_000;
/// How far in the future a retrieval token's `iat` may be (clock skew between replicas).
const EXPORT_READ_MAX_IAT_SKEW_SECS: i64 = 60;
const EXPORT_READ_MAX_JTI_LEN: usize = 64;
const EXPORT_READ_MAX_CAP_LEN: usize = 128;

/// The one anchor a retrieval token reads: a capability task or a capability-started run. A turn is never one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExportAnchorClaim {
    Task(Uuid),
    Run(Uuid),
}

/// Claims of a file retrieval token. It authorises exactly: list, read and delete the exports of `anchor` whose owning capability is
/// `cap`, while `sub` (that capability's service principal) is active and its `token_epoch` is not above `epoch`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportReadClaims {
    pub typ: String,
    pub aud: String,
    pub sub: String,
    pub cap: String,
    pub anchor: ExportAnchorClaim,
    pub epoch: i32,
    pub iat: i64,
    pub exp: i64,
    pub jti: String,
}

/// The shape rules of a retrieval token, at mint and at verify.
fn check_export_read_shape(c: &ExportReadClaims) -> anyhow::Result<()> {
    if c.typ != TYP_EXPORT_READ {
        anyhow::bail!("token typ '{}' is not an export-read token", c.typ);
    }
    if c.aud != EXPORT_AUDIENCE {
        anyhow::bail!("export-read token audience is not {EXPORT_AUDIENCE}");
    }
    if !is_canonical_uuid(&c.sub) {
        anyhow::bail!("export-read token sub is not a canonical uuid");
    }
    if c.cap.is_empty() || c.cap.len() > EXPORT_READ_MAX_CAP_LEN {
        anyhow::bail!("export-read token has no usable cap");
    }
    if c.epoch < 0 {
        anyhow::bail!("export-read token epoch must not be negative");
    }
    let lifetime = c
        .exp
        .checked_sub(c.iat)
        .ok_or_else(|| anyhow::anyhow!("export-read token timestamps overflow"))?;
    if !(1..=EXPORT_READ_MAX_LIFETIME_SECS).contains(&lifetime) {
        anyhow::bail!(
            "export-read token lifetime {lifetime}s is outside 1..={EXPORT_READ_MAX_LIFETIME_SECS}s"
        );
    }
    if c.jti.is_empty() || c.jti.len() > EXPORT_READ_MAX_JTI_LEN {
        anyhow::bail!("export-read token has no usable jti");
    }
    Ok(())
}

impl KeyRing {
    /// Mints a file retrieval token (`typ` `export-read`, `aud` `kubeclaw-export`) for the capability `cap`, whose service principal
    /// is `sub` at `epoch`, over the exports of `anchor`. No other verifier accepts it. Coordinator-side only.
    pub fn mint_export_read(
        &self,
        sub: Uuid,
        cap: &str,
        anchor: ExportAnchorClaim,
        epoch: i32,
        ttl: Duration,
    ) -> anyhow::Result<String> {
        let iat = kubeclaw_capability_sdk::KeyRing::expiry_secs(Duration::ZERO)?;
        let secs = i64::try_from(ttl.as_secs())
            .map_err(|_| anyhow::anyhow!("export-read token ttl overflows i64"))?;
        let exp = iat
            .checked_add(secs)
            .ok_or_else(|| anyhow::anyhow!("export-read token expiry overflows i64"))?;
        let claims = ExportReadClaims {
            typ: TYP_EXPORT_READ.to_string(),
            aud: EXPORT_AUDIENCE.to_string(),
            sub: sub.hyphenated().to_string(),
            cap: cap.to_string(),
            anchor,
            epoch,
            iat,
            exp,
            jti: Uuid::new_v4().to_string(),
        };
        check_export_read_shape(&claims)?;
        self.sign(&claims)
    }

    /// Fully fail-closed verification of a file retrieval token: unknown `kid`, bad signature, expiry (zero leeway), `aud` other
    /// than `kubeclaw-export` (absent included), `typ` other than `export-read`, a lifetime outside `1..=EXPORT_READ_MAX_LIFETIME_SECS`,
    /// an `iat` more than a minute ahead, a `sub` that is not a canonical uuid, an empty `cap`, a negative `epoch`, an anchor that is
    /// not exactly one of `{"task": uuid}` / `{"run": uuid}`, or a missing or oversized `jti` are all `Err`. A retired signing key
    /// still verifies: revocation is the caller's state check (the service principal active, its epoch not above `epoch`).
    pub fn verify_export_read(&self, token: &str) -> anyhow::Result<ExportReadClaims> {
        let decoding_key = self.decoding_key(token)?;
        let mut validation = Validation::new(Algorithm::EdDSA);
        validation.leeway = 0;
        validation.set_audience(&[EXPORT_AUDIENCE]);
        validation.set_required_spec_claims(&["exp", "aud"]);
        let claims =
            jsonwebtoken::decode::<ExportReadClaims>(token, &decoding_key, &validation)?.claims;
        check_export_read_shape(&claims)?;
        let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())?;
        if claims.iat > now.saturating_add(EXPORT_READ_MAX_IAT_SKEW_SECS) {
            anyhow::bail!("export-read token iat is in the future");
        }
        Ok(claims)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::CredentialId;
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    use kubeclaw_capability_sdk::IdentityTokenClaims;
    use std::time::Duration;

    /// The Job id the fixtures mint tokens for.
    const JOB_ID: Uuid = Uuid::from_u128(0x6a0b_1d00_0000_4000_8000_0000_0000_0001);

    fn sdk_expiry_secs(ttl: Duration) -> anyhow::Result<i64> {
        kubeclaw_capability_sdk::KeyRing::expiry_secs(ttl)
    }

    fn payload_json(token: &str) -> serde_json::Value {
        let p = token
            .split('.')
            .nth(1)
            .expect("a compact JWS has three parts");
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(p).expect("base64url payload"))
            .expect("JSON payload")
    }

    #[test]
    fn a_freshly_minted_token_verifies_and_carries_the_requested_creds() {
        let ring = KeyRing::generate("k1");
        let token = ring
            .mint(
                "tool-abc123",
                "user:alice",
                &[CredentialId("anthropic".into())],
                Duration::from_secs(60),
                &ScopeClaim::Unscoped,
            )
            .expect("mint should succeed");
        let claims = ring
            .verify(&token)
            .expect("a freshly minted token should verify");
        assert_eq!(claims.sub, "user:alice");
        assert_eq!(claims.workload, "tool-abc123");
        assert_eq!(claims.creds, vec!["anthropic".to_string()]);
    }

    #[test]
    fn a_token_signed_by_a_retired_key_still_verifies() {
        let mut ring = KeyRing::generate("k1");
        let token = ring
            .mint(
                "tool-abc123",
                "user:alice",
                &[CredentialId("anthropic".into())],
                Duration::from_secs(60),
                &ScopeClaim::Unscoped,
            )
            .unwrap();
        ring.rotate("k2");
        // k1 is retired (no longer the active signing key) but a token it
        // signed before rotation must not be stranded.
        let claims = ring
            .verify(&token)
            .expect("a retired key must still verify existing tokens");
        assert_eq!(claims.workload, "tool-abc123");
    }

    #[test]
    fn a_token_signed_by_an_unknown_kid_does_not_verify() {
        let ring_a = KeyRing::generate("k1");
        let ring_b = KeyRing::generate("k2"); // an entirely separate ring of trust
        let token = ring_b
            .mint(
                "tool-abc123",
                "user:alice",
                &[CredentialId("anthropic".into())],
                Duration::from_secs(60),
                &ScopeClaim::Unscoped,
            )
            .unwrap();
        let err = ring_a
            .verify(&token)
            .expect_err("a kid ring_a never issued must not verify");
        assert!(err.to_string().contains("unknown signing key id"));
    }

    #[test]
    fn an_expired_token_is_rejected() {
        let ring = KeyRing::generate("k1");
        let token = ring
            .mint(
                "tool-abc123",
                "user:alice",
                &[CredentialId("anthropic".into())],
                Duration::from_secs(0),
                &ScopeClaim::Unscoped,
            )
            .unwrap();
        // exp is truncated to whole seconds and verify() uses zero leeway;
        // sleep past the second boundary so "now > exp" is unambiguous
        // rather than a same-second race.
        std::thread::sleep(Duration::from_millis(1100));
        assert!(ring.verify(&token).is_err());
    }

    #[test]
    fn a_tampered_payload_fails_signature_verification() {
        let ring = KeyRing::generate("k1");
        let token = ring
            .mint(
                "tool-abc123",
                "user:alice",
                &[CredentialId("anthropic".into())],
                Duration::from_secs(60),
                &ScopeClaim::Unscoped,
            )
            .unwrap();

        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 3, "a JWT is header.payload.signature");

        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
        let mut claims_json: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        // Escalate our own privileges by adding a credential we were never
        // granted. The signature was computed over the original payload, so
        // this must be caught even though the resulting JSON is well-formed.
        claims_json["creds"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!("stolen-credential"));
        let tampered_payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims_json).unwrap());
        let tampered = format!("{}.{}.{}", parts[0], tampered_payload, parts[2]);

        assert!(ring.verify(&tampered).is_err());
        // sanity: the original, untampered token still verifies fine.
        assert!(ring.verify(&token).is_ok());
    }

    #[test]
    fn keyring_round_trips_through_json_and_still_verifies() {
        // This is the property the whole cross-process design rests on: the
        // coordinator (M2) mints in one process, the broker verifies in
        // another, and JSON on disk is the only thing connecting them.
        let ring_a = KeyRing::generate("k1");
        let token = ring_a
            .mint(
                "tool-abc123",
                "user:alice",
                &[CredentialId("anthropic".into())],
                Duration::from_secs(60),
                &ScopeClaim::Unscoped,
            )
            .unwrap();
        let ring_b = KeyRing::from_json(&ring_a.to_json().unwrap()).unwrap();
        let claims = ring_b
            .verify(&token)
            .expect("a token minted by ring_a must verify under ring_b");
        assert_eq!(claims.workload, "tool-abc123");
    }

    #[test]
    fn retired_keys_survive_a_json_round_trip() {
        let mut ring = KeyRing::generate("k1");
        let token = ring
            .mint(
                "tool-abc123",
                "user:alice",
                &[CredentialId("anthropic".into())],
                Duration::from_secs(60),
                &ScopeClaim::Unscoped,
            )
            .unwrap();
        ring.rotate("k2");
        let reloaded = KeyRing::from_json(&ring.to_json().unwrap()).unwrap();
        // k1 was retired before the round trip; rotation is worthless if a
        // restart silently drops what it retired.
        let claims = reloaded
            .verify(&token)
            .expect("a retired key must survive a JSON round trip, not just an in-memory rotation");
        assert_eq!(claims.workload, "tool-abc123");
    }

    #[test]
    fn a_broker_token_cannot_be_used_as_an_identity_token() {
        let ring = KeyRing::generate("k1");
        let broker_tok = ring
            .mint(
                "job-1",
                "user:alice",
                &[CredentialId("anthropic".to_string())],
                Duration::from_secs(60),
                &ScopeClaim::Unscoped,
            )
            .unwrap();
        // Positive control: it IS a valid broker token.
        assert!(
            ring.verify(&broker_tok).is_ok(),
            "control: a broker token must verify as one"
        );
        // The claim under test.
        let vonly = ring.verifying_only();
        assert!(
            vonly.verify_identity(&broker_tok, "rag").is_err(),
            "a broker token must not satisfy identity verification"
        );
    }

    #[test]
    fn an_identity_token_cannot_be_used_as_a_broker_token() {
        let ring = KeyRing::generate("k1");
        let ident = ring
            .mint_identity("alice", "chan-1", "conv-1", "rag", Duration::from_secs(60))
            .unwrap();
        // Positive control: it IS a valid identity token for its audience.
        assert!(
            ring.verifying_only().verify_identity(&ident, "rag").is_ok(),
            "control: an identity token must verify for its own audience"
        );
        assert!(
            ring.verify(&ident).is_err(),
            "an identity token must not satisfy broker verification"
        );
    }

    /// The symmetric half of `a_typ_flipped_but_otherwise_well_formed_
    /// identity_token_is_rejected`, closing the same blind spot on the
    /// broker side.
    ///
    /// `an_identity_token_cannot_be_used_as_a_broker_token` above is
    /// satisfied by a structural mismatch, exactly as its identity-side
    /// sibling was: a real `IdentityTokenClaims` has no `workload`/`creds`,
    /// so it never deserializes as `Claims` and `verify`'s `typ` comparison
    /// is never reached. Confirmed during review by disabling that check,
    /// after which all 39 broker tests still passed.
    ///
    /// This forges a `Claims`-shaped, correctly-signed token whose ONLY
    /// defect is `typ`, so nothing but the `typ` check can reject it. Guards
    /// against a future change that lets the two claim shapes converge —
    /// at which point the structural accident that currently does the work
    /// would quietly stop doing it.
    #[test]
    fn a_typ_flipped_but_otherwise_well_formed_broker_token_is_rejected() {
        let ring = KeyRing::generate("k1");
        let exp = sdk_expiry_secs(Duration::from_secs(60)).unwrap();
        let forged = ring
            .sign(&Claims {
                tsc: None,
                typ: TYP_IDENTITY.to_string(),
                pri: String::new(),
                svc: Vec::new(),
                svc_exp: 0,
                tid: String::new(),
                sub: "user:alice".to_string(),
                workload: "job-1".to_string(),
                creds: vec!["anthropic".to_string()],
                exp,
                jid: String::new(),
            })
            .unwrap();
        assert!(
            ring.verify(&forged).is_err(),
            "a correctly-shaped, correctly-signed token with typ=\"identity\" must still be \
             rejected by broker verification"
        );
        // Positive control: the identical shape with typ="broker" (what
        // `mint` actually produces) verifies fine, so the rejection above is
        // about `typ` and not about `verify` being broken outright.
        let genuine = ring
            .mint(
                "job-1",
                "user:alice",
                &[CredentialId("anthropic".to_string())],
                Duration::from_secs(60),
                &ScopeClaim::Unscoped,
            )
            .unwrap();
        assert!(ring.verify(&genuine).is_ok());
    }

    #[test]
    fn a_freshly_minted_tunnel_token_verifies_and_carries_the_requested_creds() {
        let ring = KeyRing::generate("k1");
        let token = ring
            .mint_tunnel(
                "channel-local-1",
                "channel:signal-1",
                &[CredentialId("tunnel-echo".into())],
                Duration::from_secs(60),
            )
            .expect("mint_tunnel should succeed");
        let claims = ring
            .verify_tunnel(&token)
            .expect("a fresh tunnel token must verify");
        assert_eq!(claims.creds, vec!["tunnel-echo".to_string()]);
        assert_eq!(claims.typ, TYP_TUNNEL);
    }

    #[test]
    fn a_broker_token_is_rejected_by_verify_tunnel() {
        let ring = KeyRing::generate("k1");
        let broker_tok = ring
            .mint(
                "job-1",
                "user:alice",
                &[CredentialId("anthropic".into())],
                Duration::from_secs(60),
                &ScopeClaim::Unscoped,
            )
            .unwrap();
        // Positive control: it IS a valid broker token.
        assert!(
            ring.verify(&broker_tok).is_ok(),
            "control: a broker token must verify as one"
        );
        assert!(
            ring.verify_tunnel(&broker_tok).is_err(),
            "a broker token (typ=broker) must not satisfy tunnel verification"
        );
    }

    #[test]
    fn a_tunnel_token_is_rejected_by_verify() {
        let ring = KeyRing::generate("k1");
        let tunnel_tok = ring
            .mint_tunnel(
                "channel-local-1",
                "channel:signal-1",
                &[CredentialId("tunnel-echo".into())],
                Duration::from_secs(60),
            )
            .unwrap();
        // Positive control: it IS a valid tunnel token.
        assert!(
            ring.verify_tunnel(&tunnel_tok).is_ok(),
            "control: a tunnel token must verify as one"
        );
        assert!(
            ring.verify(&tunnel_tok).is_err(),
            "a tunnel token (typ=tunnel) must not satisfy broker verification"
        );
    }

    #[test]
    fn a_typ_flipped_but_otherwise_well_formed_tunnel_token_is_rejected() {
        // Same discipline as the existing broker/identity typ-flip tests: a
        // Claims-shaped, correctly-signed token differing ONLY in typ must be
        // caught by the typ check specifically, not by a structural mismatch
        // (Claims is the SAME struct for a broker and a tunnel token, so there
        // is no structural difference to accidentally catch this instead).
        let ring = KeyRing::generate("k1");
        let exp = sdk_expiry_secs(Duration::from_secs(60)).unwrap();
        let forged = ring
            .sign(&Claims {
                tsc: None,
                sub: "channel:signal-1".to_string(),
                workload: "channel-local-1".to_string(),
                creds: vec!["tunnel-echo".to_string()],
                exp,
                typ: TYP_BROKER.to_string(),
                pri: String::new(),
                svc: Vec::new(),
                svc_exp: 0,
                tid: String::new(),
                jid: String::new(),
            })
            .unwrap();
        assert!(
            ring.verify_tunnel(&forged).is_err(),
            "a correctly-shaped, correctly-signed token with typ=\"broker\" must still be rejected by verify_tunnel"
        );
        let genuine = ring
            .mint_tunnel(
                "channel-local-1",
                "channel:signal-1",
                &[CredentialId("tunnel-echo".into())],
                Duration::from_secs(60),
            )
            .unwrap();
        assert!(ring.verify_tunnel(&genuine).is_ok());
    }

    #[test]
    fn mint_workload_token_style_mint_never_produces_a_tunnel_token() {
        // T16: KeyRing::mint (the function backing the offline
        // mint-workload-token CLI) keeps hardcoding TYP_BROKER -- confirmed
        // structurally, not just by reading the source, so a future edit that
        // parameterized `typ` would be caught here.
        let ring = KeyRing::generate("k1");
        let token = ring
            .mint(
                "job-1",
                "user:alice",
                &[CredentialId("tunnel-echo".into())],
                Duration::from_secs(60),
                &ScopeClaim::Unscoped,
            )
            .unwrap();
        assert!(
            ring.verify_tunnel(&token).is_err(),
            "KeyRing::mint must never produce a token verify_tunnel accepts"
        );
    }

    #[test]
    fn a_tunnel_token_cannot_be_used_as_an_identity_token() {
        let ring = KeyRing::generate("k1");
        let tunnel_tok = ring
            .mint_tunnel(
                "channel-local-1",
                "channel:signal-1",
                &[CredentialId("tunnel-echo".into())],
                Duration::from_secs(60),
            )
            .unwrap();
        // Positive control: it IS a valid tunnel token.
        assert!(
            ring.verify_tunnel(&tunnel_tok).is_ok(),
            "control: a tunnel token must verify as one"
        );
        // The claim under test.
        let vonly = ring.verifying_only();
        assert!(
            vonly.verify_identity(&tunnel_tok, "rag").is_err(),
            "a tunnel token must not satisfy identity verification"
        );
    }

    /// BLOCKING fix, spec review round 2: `expiry_secs` used to compute
    /// `SystemTime::now() + ttl` directly, which panics on overflow --
    /// reachable from `mint`/`mint_tunnel` with a caller-supplied `ttl` (the
    /// admin tunnel-token mint route, T18, accepts one straight from the
    /// request body). `Duration::from_secs(u64::MAX)` is about as far past
    /// `SystemTime`'s representable range as a `Duration` can express; this
    /// must return `Err`, not panic, from both `mint` and `mint_tunnel` --
    /// confirming the fix lives in the shared `expiry_secs` helper both call
    /// through, not duplicated (or missed) in one of the two callers.
    /// Positive control: an ordinary 60s ttl still succeeds for both.
    #[test]
    fn a_huge_ttl_is_rejected_not_panicked_by_mint_and_mint_tunnel() {
        let ring = KeyRing::generate("k1");
        let huge = Duration::from_secs(u64::MAX);

        assert!(
            ring.mint(
                "job-1",
                "user:alice",
                &[CredentialId("anthropic".into())],
                huge,
                &ScopeClaim::Unscoped,
            )
            .is_err(),
            "mint must reject a ttl that would overflow SystemTime, not panic"
        );
        assert!(
            ring.mint_tunnel(
                "channel-local-1",
                "channel:signal-1",
                &[CredentialId("tunnel-echo".into())],
                huge,
            )
            .is_err(),
            "mint_tunnel must reject a ttl that would overflow SystemTime, not panic"
        );

        // Positive control: a 60s ttl succeeds for both.
        assert!(ring
            .mint(
                "job-1",
                "user:alice",
                &[CredentialId("anthropic".into())],
                Duration::from_secs(60),
                &ScopeClaim::Unscoped,
            )
            .is_ok());
        assert!(ring
            .mint_tunnel(
                "channel-local-1",
                "channel:signal-1",
                &[CredentialId("tunnel-echo".into())],
                Duration::from_secs(60),
            )
            .is_ok());
    }

    fn turn_claims(via: &str) -> DelegationClaims {
        DelegationClaims { tree: None, cid: Some(DelegationClaims::test_turn_cid()),
            scope: ScopeClaim::Unscoped,
            agent_run: None,
            guard_hops: None,
            sub: "11111111-1111-1111-1111-111111111111".to_string(),
            via: via.to_string(),
            mode: DelegationMode::Turn,
            turn_id: Some("t-1".to_string()),
            channel_instance: Some("chan-1".to_string()),
            conversation_ref: Some("conv-1".to_string()),
            depth: 1,
            epoch: None,
            task_id: None,
        }
    }

    fn service_claims() -> DelegationClaims {
        DelegationClaims { tree: None, cid: None,
            scope: ScopeClaim::Unscoped,
            agent_run: None,
            guard_hops: None,
            sub: "22222222-2222-2222-2222-222222222222".to_string(),
            via: "capability:rag".to_string(),
            mode: DelegationMode::Service,
            turn_id: None,
            channel_instance: None,
            conversation_ref: None,
            depth: 1,
            epoch: Some(3),
            task_id: None,
        }
    }

    /// Wire-shape twin of `DelegationTokenClaims` (turn mode) so a forged token
    /// can differ from a genuine one in exactly one claim (`typ`, `aud`, `exp`).
    fn forged(ring: &KeyRing, typ: &str, aud: Option<&str>, exp: i64) -> String {
        #[derive(Serialize)]
        struct Wire<'a> {
            typ: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            aud: Option<&'a str>,
            sub: &'a str,
            via: &'a str,
            mode: &'a str,
            turn_id: &'a str,
            channel_instance: &'a str,
            conversation_ref: &'a str,
            cid: &'a str,
            depth: u8,
            exp: i64,
        }
        ring.sign(&Wire {
            typ,
            aud,
            sub: "11111111-1111-1111-1111-111111111111",
            via: "capability:rag",
            mode: "turn",
            turn_id: "t-1",
            channel_instance: "chan-1",
            conversation_ref: "conv-1",
            cid: "00000000-0000-4000-8000-0000000000c1",
            depth: 1,
            exp,
        })
        .unwrap()
    }

    fn with_cid(mut c: DelegationClaims, cid: Option<&str>) -> DelegationClaims {
        c.cid = cid.map(str::to_string);
        c
    }

    #[test]
    fn delegation_cid_shape_table() {
        let ring = KeyRing::generate("k1");
        let ttl = Duration::from_secs(60);
        let ok = DelegationClaims::test_turn_cid();
        // Positive controls: a canonical cid on a turn token; none on task and service tokens.
        assert!(ring.mint_delegation(&turn_claims("capability:rag"), ttl).is_ok());
        assert!(ring.mint_delegation(&service_claims(), ttl).is_ok());
        assert!(ring.mint_delegation(&task_claims(), ttl).is_ok());
        // Turn mode requires one, and only a canonical lower-case hyphenated uuid.
        for bad in [None, Some("X"), Some(""), Some("00000000-0000-4000-8000-0000000000C1"), Some("{00000000-0000-4000-8000-0000000000c1}"), Some("000000000000400080000000000000c1")] {
            assert!(ring.mint_delegation(&with_cid(turn_claims("capability:rag"), bad), ttl).is_err(), "turn cid {bad:?}");
        }
        // Task and service modes forbid it.
        for c in [service_claims(), task_claims()] {
            assert!(ring.mint_delegation(&with_cid(c, Some(&ok)), ttl).is_err());
        }
    }

    /// Signs a delegation wire with the given `cid` and mode, bypassing the mint-side shape check.
    fn signed_with_cid(ring: &KeyRing, c: &DelegationClaims, cid: Option<&str>) -> String {
        let exp = kubeclaw_capability_sdk::KeyRing::expiry_secs(Duration::from_secs(60)).unwrap();
        ring.sign(&DelegationTokenClaims {
            tree: None,
            typ: TYP_DELEGATION.to_string(),
            aud: GATEWAY_AUDIENCE.to_string(),
            sub: c.sub.clone(),
            via: c.via.clone(),
            mode: c.mode,
            turn_id: c.turn_id.clone(),
            channel_instance: c.channel_instance.clone(),
            conversation_ref: c.conversation_ref.clone(),
            task_id: c.task_id.clone(),
            agent_run: None,
            guard_hops: None,
            cid: cid.map(str::to_string),
            depth: c.depth,
            epoch: c.epoch,
            tsc: None,
            exp,
        })
        .unwrap()
    }

    #[test]
    fn delegation_without_cid_in_turn_mode_is_refused_at_verify() {
        let ring = KeyRing::generate("k1");
        let good = signed_with_cid(&ring, &turn_claims("capability:rag"), Some(&DelegationClaims::test_turn_cid()));
        assert_eq!(ring.verify_delegation(&good).unwrap().cid, Some(DelegationClaims::test_turn_cid()));
        for bad in [None, Some("X"), Some("00000000-0000-4000-8000-0000000000C1")] {
            let t = signed_with_cid(&ring, &turn_claims("capability:rag"), bad);
            assert!(ring.verify_delegation(&t).is_err(), "turn cid {bad:?}");
        }
        for c in [service_claims(), task_claims()] {
            let t = signed_with_cid(&ring, &c, Some(&DelegationClaims::test_turn_cid()));
            assert!(ring.verify_delegation(&t).is_err(), "{:?} mode with a cid", c.mode);
        }
    }

    #[test]
    fn task_and_service_delegations_stay_byte_identical() {
        let ring = KeyRing::generate("k1");
        for c in [service_claims(), task_claims()] {
            let token = ring.mint_delegation(&c, Duration::from_secs(60)).unwrap();
            let payload = token.split('.').nth(1).unwrap();
            let json = String::from_utf8(base64::Engine::decode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, payload).unwrap()).unwrap();
            assert!(!json.contains("cid"), "no cid on the wire for {:?}: {json}", c.mode);
            assert_eq!(ring.verify_delegation(&token).unwrap(), c);
        }
    }

    fn far_future() -> i64 {
        sdk_expiry_secs(Duration::from_secs(600)).unwrap()
    }

    #[test]
    fn delegation_round_trips_in_turn_and_service_mode() {
        let ring = KeyRing::generate("k1");
        let t = ring
            .mint_delegation(&turn_claims("capability:rag"), Duration::from_secs(60))
            .unwrap();
        assert_eq!(
            ring.verify_delegation(&t).unwrap(),
            turn_claims("capability:rag")
        );
        let s = ring
            .mint_delegation(&service_claims(), Duration::from_secs(60))
            .unwrap();
        assert_eq!(ring.verify_delegation(&s).unwrap(), service_claims());
    }

    #[test]
    fn verify_delegation_with_exp_returns_the_verified_tokens_own_exp() {
        let ring = KeyRing::generate("k1");
        let claims = turn_claims("capability:rag");
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
        for ttl in [60u64, 3600] {
            let t = ring.mint_delegation(&claims, Duration::from_secs(ttl)).unwrap();
            let (got, exp) = ring.verify_delegation_with_exp(&t).unwrap();
            assert_eq!(got, claims);
            assert!((exp - (now + ttl as i64)).abs() <= 2, "exp {exp} for a ttl of {ttl}");
            assert_eq!(ring.verify_delegation(&t).unwrap(), claims, "the plain verify agrees");
        }
        assert!(ring.verify_delegation_with_exp("garbage").is_err());
    }

    const RUN: &str = "33333333-3333-3333-3333-333333333333";

    #[test]
    fn agent_run_claim_round_trips_and_is_turn_only() {
        let ring = KeyRing::generate("k1");
        let ttl = Duration::from_secs(60);
        let with_run = DelegationClaims {
            agent_run: Some(RUN.to_string()),
            ..turn_claims("capability:rag")
        };
        let t = ring.mint_delegation(&with_run, ttl).unwrap();
        assert_eq!(ring.verify_delegation(&t).unwrap(), with_run, "the run id round-trips in turn mode");
        // Not a UUID.
        for bad in ["", "not-a-uuid", "33333333"] {
            assert!(
                ring.mint_delegation(
                    &DelegationClaims { agent_run: Some(bad.to_string()), ..turn_claims("capability:rag") },
                    ttl
                )
                .is_err(),
                "agent_run {bad:?} must be refused"
            );
        }
        // Service and task modes may not carry it.
        assert!(ring
            .mint_delegation(&DelegationClaims { agent_run: Some(RUN.to_string()), ..service_claims() }, ttl)
            .is_err());
        let task = DelegationClaims {
            mode: DelegationMode::Task,
            turn_id: None,
            task_id: Some("44444444-4444-4444-4444-444444444444".into()),
            cid: None,
            epoch: Some(0),
            ..turn_claims("tool:t")
        };
        assert!(ring.mint_delegation(&task, ttl).is_ok(), "positive control: the task shape itself is valid");
        assert!(ring
            .mint_delegation(&DelegationClaims { agent_run: Some(RUN.to_string()), ..task }, ttl)
            .is_err());

        // Verify enforces the same rule on a forged token.
        #[derive(Serialize)]
        struct Wire<'a> {
            typ: &'a str,
            aud: &'a str,
            sub: &'a str,
            via: &'a str,
            mode: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            turn_id: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            channel_instance: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            conversation_ref: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            epoch: Option<i32>,
            #[serde(skip_serializing_if = "Option::is_none")]
            task_id: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            agent_run: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            cid: Option<&'a str>,
            depth: u8,
            exp: i64,
        }
        let exp = (std::time::SystemTime::now() + Duration::from_secs(60))
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let forged = |mode, turn: bool, epoch, task_id, agent_run| {
            ring.sign(&Wire {
                typ: "delegation",
                aud: "kubeclaw-gateway",
                sub: "11111111-1111-1111-1111-111111111111",
                via: "capability:rag",
                mode,
                turn_id: (mode == "turn").then_some("t-1"),
                channel_instance: turn.then_some("chan-1"),
                conversation_ref: turn.then_some("conv-1"),
                epoch,
                task_id,
                agent_run,
                cid: (mode == "turn").then_some("00000000-0000-4000-8000-0000000000c1"),
                depth: 1,
                exp,
            })
            .unwrap()
        };
        assert!(ring.verify_delegation(&forged("turn", true, None, None, Some(RUN))).is_ok(), "positive control");
        assert!(ring.verify_delegation(&forged("turn", true, None, None, Some("nope"))).is_err());
        assert!(ring.verify_delegation(&forged("service", false, Some(1), None, Some(RUN))).is_err());
        assert!(ring.verify_delegation(&forged("service", false, Some(1), None, None)).is_ok(), "positive control");
        // Task mode: valid without the claim (a task token needs task_id, channel, conversation and epoch), refused with it.
        let tid = Some("44444444-4444-4444-4444-444444444444");
        assert!(ring.verify_delegation(&forged("task", true, Some(0), tid, None)).is_ok(), "positive control");
        assert!(ring.verify_delegation(&forged("task", true, Some(0), tid, Some(RUN))).is_err());
    }

    fn payload_of(token: &str) -> serde_json::Value {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(token.split('.').nth(1).unwrap()).unwrap()).unwrap()
    }

    const TREE_ROOT: &str = "00000000-0000-4000-8000-0000000000e1";

    #[test]
    fn delegation_tree_shape_table() {
        let ring = KeyRing::generate("k1");
        let ttl = Duration::from_secs(60);
        let with = |mut c: DelegationClaims, tree: &str| {
            c.tree = Some(tree.to_string());
            c
        };
        // Turn and Task accept a canonical tree; Service refuses.
        assert!(ring.mint_delegation(&with(turn_claims("capability:rag"), TREE_ROOT), ttl).is_ok());
        assert!(ring.mint_delegation(&with(task_claims(), TREE_ROOT), ttl).is_ok());
        let err = ring.mint_delegation(&with(service_claims(), TREE_ROOT), ttl).unwrap_err().to_string();
        assert!(err.contains("service-mode delegation must not carry a tree"), "{err}");
        for bad in [
            "00000000-0000-4000-8000-0000000000E1",
            "{00000000-0000-4000-8000-0000000000e1}",
            "000000000000400080000000000000e1",
            "urn:uuid:00000000-0000-4000-8000-0000000000e1",
            "00000000-0000-4000-8000-0000000000e",
            "00000000-0000-4000-8000-0000000000e10",
            "",
        ] {
            for base in [turn_claims("capability:rag"), task_claims()] {
                let err = ring.mint_delegation(&with(base.clone(), bad), ttl).unwrap_err().to_string();
                assert!(err.contains("tree is not a canonical uuid"), "{bad:?}: {err}");
                // The same forged claim signed directly is refused at verify.
                let forged = with_raw_tree(&ring, &base, bad);
                let err = ring.verify_delegation(&forged).unwrap_err().to_string();
                assert!(err.contains("tree is not a canonical uuid"), "{bad:?}: {err}");
            }
        }
        // A forged service-mode token carrying a tree is refused at verify.
        let forged = with_raw_tree(&ring, &service_claims(), TREE_ROOT);
        let err = ring.verify_delegation(&forged).unwrap_err().to_string();
        assert!(err.contains("service-mode delegation must not carry a tree"), "{err}");
    }

    /// Signs a delegation wire payload with `tree` set, bypassing the mint-side shape check.
    fn with_raw_tree(ring: &KeyRing, c: &DelegationClaims, tree: &str) -> String {
        ring.sign(&DelegationTokenClaims {
            typ: TYP_DELEGATION.to_string(),
            aud: GATEWAY_AUDIENCE.to_string(),
            sub: c.sub.clone(),
            via: c.via.clone(),
            mode: c.mode,
            turn_id: c.turn_id.clone(),
            channel_instance: c.channel_instance.clone(),
            conversation_ref: c.conversation_ref.clone(),
            task_id: c.task_id.clone(),
            agent_run: None,
            guard_hops: None,
            cid: c.cid.clone(),
            tree: Some(tree.to_string()),
            depth: c.depth,
            epoch: c.epoch,
            tsc: None,
            exp: kubeclaw_capability_sdk::KeyRing::expiry_secs(Duration::from_secs(60)).unwrap(),
        })
        .unwrap()
    }

    #[test]
    fn tokens_without_tree_stay_byte_identical() {
        let ring = KeyRing::generate("k1");
        let ttl = Duration::from_secs(60);
        let expected = |mode: &str, extra: serde_json::Value| {
            let mut v = serde_json::json!({
                "typ": "delegation", "aud": GATEWAY_AUDIENCE, "mode": mode, "depth": 1,
            });
            for (k, val) in extra.as_object().unwrap() {
                v[k] = val.clone();
            }
            v
        };
        let cases = [
            (
                turn_claims("capability:rag"),
                expected(
                    "turn",
                    serde_json::json!({
                        "sub": "11111111-1111-1111-1111-111111111111", "via": "capability:rag",
                        "turn_id": "t-1", "channel_instance": "chan-1", "conversation_ref": "conv-1",
                        "cid": DelegationClaims::test_turn_cid(),
                    }),
                ),
            ),
            (
                task_claims(),
                expected(
                    "task",
                    serde_json::json!({
                        "sub": "11111111-1111-1111-1111-111111111111", "via": "capability:rag",
                        "channel_instance": "chan-1", "conversation_ref": "conv-1",
                        "task_id": "22222222-2222-2222-2222-222222222222", "epoch": 0,
                    }),
                ),
            ),
            (
                service_claims(),
                expected(
                    "service",
                    serde_json::json!({
                        "sub": "22222222-2222-2222-2222-222222222222", "via": "capability:rag", "epoch": 3,
                    }),
                ),
            ),
        ];
        for (claims, want) in cases {
            assert!(claims.tree.is_none());
            let token = ring.mint_delegation(&claims, ttl).unwrap();
            let mut got = payload_of(&token);
            got.as_object_mut().unwrap().remove("exp");
            assert_eq!(got, want, "the wire payload of a tree-less {:?} token is unchanged", claims.mode);
            assert!(!token_payload_text(&token).contains("tree"));
            // Re-minting the verified claims reproduces the same payload bytes.
            let back = ring.verify_delegation(&token).unwrap();
            assert_eq!(back.tree, None);
            let again = ring.mint_delegation(&back, ttl).unwrap();
            assert_eq!(token_payload_text(&again).len(), token_payload_text(&token).len());
        }
    }

    fn token_payload_text(token: &str) -> String {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
        String::from_utf8(URL_SAFE_NO_PAD.decode(token.split('.').nth(1).unwrap()).unwrap()).unwrap()
    }

    #[test]
    fn a_token_with_tree_verifies_and_roundtrips() {
        let ring = KeyRing::generate("k1");
        let ttl = Duration::from_secs(60);
        for base in [turn_claims("capability:rag"), task_claims()] {
            let with = DelegationClaims { tree: Some(DelegationClaims::test_tree()), ..base };
            let token = ring.mint_delegation(&with, ttl).unwrap();
            assert_eq!(payload_of(&token)["tree"], TREE_ROOT);
            assert_eq!(DelegationClaims::test_tree(), TREE_ROOT);
            assert_eq!(ring.verify_delegation(&token).unwrap(), with, "tree survives mint and verify in {:?} mode", with.mode);
        }
    }

    /// The largest canonical scope the parser accepts: 16 targets sized to exactly 2048 canonical bytes.
    fn max_scope() -> ScopeClaim {
        let sized = |extra: usize| {
            let mut targets: Vec<_> = (0..16)
                .map(|i| serde_json::json!({"host": format!("h{i:02}.example.com")}))
                .collect();
            let (mut remaining, mut i) = (extra, 0usize);
            while remaining > 0 {
                let take = remaining.min(60);
                let cur = targets[i % 16]["host"].as_str().unwrap().to_string();
                targets[i % 16] = serde_json::json!({"host": format!("{}.{cur}", "x".repeat(take))});
                remaining = remaining.saturating_sub(take + 1);
                i += 1;
            }
            serde_json::json!({ "targets": targets })
        };
        let scope = (1000..1600usize)
            .filter_map(|e| TargetScope::parse(&sized(e)).ok())
            .find(|s| s.canonical_string().len() == 2048)
            .expect("a scope of exactly 2048 canonical bytes exists");
        ScopeClaim::Scoped { root: Uuid::parse_str(SCOPE_ROOT).unwrap(), scope: std::sync::Arc::new(scope) }
    }

    #[test]
    fn scoped_delegation_with_tree_stays_within_the_ceiling() {
        let ring = KeyRing::generate("k1");
        let ttl = Duration::from_secs(60);
        // The largest real shape: the maximal scope, the longest capability name (61 characters), a tree.
        let via = format!("capability:{}", "n".repeat(61));
        for base in [turn_claims(&via), task_claims()] {
            let mut c = DelegationClaims { tree: Some(DelegationClaims::test_tree()), ..base };
            c.via = via.clone();
            c.scope = max_scope();
            let token = ring.mint_delegation(&c, ttl).expect("the largest real scoped delegation mints");
            eprintln!("largest real scoped delegation: {} of {SCOPED_TOKEN_MAX_BYTES} bytes", token.len());
            assert!(token.len() < SCOPED_TOKEN_MAX_BYTES, "{} bytes", token.len());
            let margin = SCOPED_TOKEN_MAX_BYTES - token.len();
            // Measured at about 3.4 KiB; at least half of the ceiling stays free.
            assert!(margin > SCOPED_TOKEN_MAX_BYTES / 2, "margin {margin} of {SCOPED_TOKEN_MAX_BYTES}");
            assert_eq!(ring.verify_delegation(&token).unwrap(), c);
            // The cap is what refuses: the same token against a cap just under its size is too large.
            assert!(check_scoped_len(&token, token.len()).is_ok());
            assert!(check_scoped_len(&token, token.len() - 1).is_err());
        }
        // Padding `via` until the ceiling is reached refuses with the named error, with or without the tree.
        let pad_mint = |pad: usize| {
            let mut c = turn_claims(&format!("capability:{}", "v".repeat(pad)));
            c.scope = max_scope();
            c.tree = Some(DelegationClaims::test_tree());
            ring.mint_delegation(&c, ttl)
        };
        let err = pad_mint(SCOPED_TOKEN_MAX_BYTES).unwrap_err().to_string();
        assert!(err.contains("scoped token too large"), "{err}");
        assert_eq!(SCOPED_TOKEN_MAX_BYTES, 16 * 1024);
    }

    #[test]
    fn guard_hops_round_trips_and_is_omitted_when_none() {
        let ring = KeyRing::generate("k1");
        let ttl = Duration::from_secs(60);
        for base in [turn_claims("capability:g"), service_claims()] {
            let with = DelegationClaims { guard_hops: Some(2), ..base.clone() };
            let t = ring.mint_delegation(&with, ttl).unwrap();
            assert_eq!(payload_of(&t)["guard_hops"], 2);
            assert_eq!(ring.verify_delegation(&t).unwrap(), with, "guard_hops round-trips in {:?} mode", base.mode);
            let t = ring.mint_delegation(&base, ttl).unwrap();
            assert!(payload_of(&t).get("guard_hops").is_none(), "None is omitted from the wire");
            assert_eq!(ring.verify_delegation(&t).unwrap().guard_hops, None);
        }
    }

    #[test]
    fn a_token_without_guard_hops_verifies_unchanged() {
        let ring = KeyRing::generate("k1");
        let old = ring.mint_delegation(&turn_claims("capability:g"), Duration::from_secs(60)).unwrap();
        let claims = ring.verify_delegation(&old).unwrap();
        assert_eq!(claims, turn_claims("capability:g"));
        // Re-minted from the verified claims: the same claim set, still no `guard_hops` key.
        let again = ring.mint_delegation(&claims, Duration::from_secs(60)).unwrap();
        let (mut a, mut b) = (payload_of(&old), payload_of(&again));
        a.as_object_mut().unwrap().remove("exp");
        b.as_object_mut().unwrap().remove("exp");
        assert_eq!(a, b);
    }

    #[test]
    fn a_turn_token_minted_before_the_cid_claim_is_refused() {
        // A token minted before the claim existed has no `agent_run` key at all.
        #[derive(Serialize)]
        struct OldWire {
            typ: &'static str,
            aud: &'static str,
            sub: &'static str,
            via: &'static str,
            mode: &'static str,
            turn_id: &'static str,
            channel_instance: &'static str,
            conversation_ref: &'static str,
            depth: u8,
            exp: i64,
        }
        let ring = KeyRing::generate("k1");
        let exp = (std::time::SystemTime::now() + Duration::from_secs(60))
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let tok = ring
            .sign(&OldWire {
                typ: "delegation",
                aud: "kubeclaw-gateway",
                sub: "11111111-1111-1111-1111-111111111111",
                via: "capability:rag",
                mode: "turn",
                turn_id: "t-1",
                channel_instance: "chan-1",
                conversation_ref: "conv-1",
                depth: 1,
                exp,
            })
            .unwrap();
        // A turn token with no `cid` is no longer valid: the claim is mandatory in turn mode.
        let err = ring.verify_delegation(&tok).unwrap_err().to_string();
        assert!(err.contains("requires a cid"), "{err}");
    }

    #[test]
    fn mint_refuses_every_shape_violation_each_with_a_valid_sibling() {
        let ring = KeyRing::generate("k1");
        let ttl = Duration::from_secs(60);
        // positive controls
        assert!(ring.mint_delegation(&turn_claims("tool:t"), ttl).is_ok());
        assert!(ring.mint_delegation(&service_claims(), ttl).is_ok());
        // turn without turn_id
        let mut c = turn_claims("tool:t");
        c.turn_id = None;
        assert!(ring.mint_delegation(&c, ttl).is_err());
        // turn with an empty conversation_ref
        let mut c = turn_claims("tool:t");
        c.conversation_ref = Some(String::new());
        assert!(ring.mint_delegation(&c, ttl).is_err());
        // a turn-mode epoch is the turn's execution epoch (SR5): a positive one is valid, a negative one is forged
        let mut c = turn_claims("tool:t");
        c.epoch = Some(1);
        assert!(ring.mint_delegation(&c, ttl).is_ok(), "the execution epoch of a re-executed turn");
        c.epoch = Some(-1);
        assert!(ring.mint_delegation(&c, ttl).is_err());
        // service without epoch
        let mut c = service_claims();
        c.epoch = None;
        assert!(ring.mint_delegation(&c, ttl).is_err());
        // service carrying channel_instance
        let mut c = service_claims();
        c.channel_instance = Some("chan".into());
        assert!(ring.mint_delegation(&c, ttl).is_err());
        // depth 0
        let mut c = turn_claims("tool:t");
        c.depth = 0;
        assert!(ring.mint_delegation(&c, ttl).is_err());
    }

    #[test]
    fn verify_refuses_a_token_with_a_shape_violation_even_when_correctly_signed() {
        // A token minted by a (buggy/older) signer: service mode with turn fields.
        let ring = KeyRing::generate("k1");
        #[derive(Serialize)]
        struct W {
            typ: &'static str,
            aud: &'static str,
            sub: &'static str,
            via: &'static str,
            mode: &'static str,
            turn_id: &'static str,
            depth: u8,
            epoch: i32,
            exp: i64,
        }
        let bad = ring
            .sign(&W {
                typ: TYP_DELEGATION,
                aud: GATEWAY_AUDIENCE,
                sub: "s",
                via: "capability:x",
                mode: "service",
                turn_id: "leaked",
                depth: 1,
                epoch: 0,
                exp: far_future(),
            })
            .unwrap();
        assert!(ring.verify_delegation(&bad).is_err());
        let good = ring
            .mint_delegation(&service_claims(), Duration::from_secs(60))
            .unwrap();
        assert!(ring.verify_delegation(&good).is_ok());
    }

    /// F12: jsonwebtoken validates `aud` only when the claim is PRESENT, so a
    /// WRONG `aud` is what `set_audience` rejects (mutation 2 targets this).
    #[test]
    fn a_present_but_wrong_aud_is_refused() {
        let ring = KeyRing::generate("k1");
        assert!(
            ring.verify_delegation(&forged(
                &ring,
                TYP_DELEGATION,
                Some(GATEWAY_AUDIENCE),
                far_future()
            ))
            .is_ok(),
            "positive control"
        );
        assert!(
            ring.verify_delegation(&forged(
                &ring,
                TYP_DELEGATION,
                Some("kubeclaw-other"),
                far_future()
            ))
            .is_err(),
            "wrong aud"
        );
        assert!(
            ring.verify_delegation(&forged(&ring, TYP_DELEGATION, Some("rag"), far_future()))
                .is_err(),
            "wrong aud (capability name)"
        );
    }

    /// F12: a token with NO `aud` is rejected by the required `aud` serde
    /// field of the private claims struct, not by `set_audience`.
    #[test]
    fn a_missing_aud_is_refused_by_the_required_field() {
        let ring = KeyRing::generate("k1");
        assert!(ring
            .verify_delegation(&forged(
                &ring,
                TYP_DELEGATION,
                Some(GATEWAY_AUDIENCE),
                far_future()
            ))
            .is_ok());
        assert!(ring
            .verify_delegation(&forged(&ring, TYP_DELEGATION, None, far_future()))
            .is_err());
    }

    #[test]
    fn an_expired_delegation_is_refused_with_no_leeway() {
        let ring = KeyRing::generate("k1");
        let now = sdk_expiry_secs(Duration::from_secs(0)).unwrap();
        assert!(ring
            .verify_delegation(&forged(
                &ring,
                TYP_DELEGATION,
                Some(GATEWAY_AUDIENCE),
                now - 1
            ))
            .is_err());
        assert!(
            ring.verify_delegation(&forged(
                &ring,
                TYP_DELEGATION,
                Some(GATEWAY_AUDIENCE),
                now + 60
            ))
            .is_ok(),
            "positive control"
        );
    }

    /// Isolates `kid`: the token's signature is valid under key material the
    /// verifier holds, but under a kid it does not know.
    #[test]
    fn a_delegation_under_an_unknown_kid_is_refused_even_with_the_right_key_material() {
        let a = KeyRing::generate("k1");
        // The very same keypair, filed under a different kid.
        let renamed =
            KeyRing::from_json(&a.to_json().unwrap().replace("\"k1\"", "\"k2\"")).unwrap();
        let t = a
            .mint_delegation(&turn_claims("tool:t"), Duration::from_secs(60))
            .unwrap();
        assert!(
            a.verify_delegation(&t).is_ok(),
            "positive control: known kid"
        );
        let err = renamed.verify_delegation(&t).unwrap_err().to_string();
        assert!(err.contains("unknown signing key id"), "got: {err}");
        // and the reverse: renamed ring's token (kid k2) is unknown to `a`
        let t2 = renamed
            .mint_delegation(&turn_claims("tool:t"), Duration::from_secs(60))
            .unwrap();
        assert!(renamed.verify_delegation(&t2).is_ok(), "positive control");
        assert!(a.verify_delegation(&t2).is_err());
    }

    /// §4.1 confusion matrix, direction 1: other token types presented to
    /// `verify_delegation`. Each token is correctly signed, has the delegation
    /// wire shape and `aud`, and differs ONLY in `typ`.
    fn assert_typ_refused_by_verify_delegation(typ: &str) {
        let ring = KeyRing::generate("k1");
        assert!(
            ring.verify_delegation(&forged(&ring, typ, Some(GATEWAY_AUDIENCE), far_future()))
                .is_err(),
            "typ={typ} must be refused by verify_delegation"
        );
        assert!(
            ring.verify_delegation(&forged(
                &ring,
                TYP_DELEGATION,
                Some(GATEWAY_AUDIENCE),
                far_future()
            ))
            .is_ok(),
            "positive control"
        );
    }

    #[test]
    fn identity_typ_is_refused_by_verify_delegation() {
        assert_typ_refused_by_verify_delegation(TYP_IDENTITY);
    }

    #[test]
    fn broker_typ_is_refused_by_verify_delegation() {
        assert_typ_refused_by_verify_delegation(TYP_BROKER);
    }

    #[test]
    fn tunnel_typ_is_refused_by_verify_delegation() {
        assert_typ_refused_by_verify_delegation(TYP_TUNNEL);
    }

    fn real_delegation(ring: &KeyRing) -> String {
        ring.mint_delegation(&turn_claims("capability:rag"), Duration::from_secs(60))
            .unwrap()
    }

    fn forged_as_claims(ring: &KeyRing) -> String {
        ring.sign(&Claims {
            tsc: None,
            sub: "p".into(),
            workload: "w".into(),
            creds: vec!["anthropic".into()],
            exp: far_future(),
            typ: TYP_DELEGATION.to_string(),
            pri: String::new(),
            svc: Vec::new(),
            svc_exp: 0,
            tid: String::new(),
            jid: String::new(),
        })
        .unwrap()
    }

    /// Direction 2: a delegation presented to each other verifier. The
    /// `Claims` / `IdentityTokenClaims` shapes are forged with
    /// `typ="delegation"` so only the `typ` check can reject; a REAL
    /// delegation token is refused too. Each keeps a positive control.
    #[test]
    fn a_delegation_typ_is_refused_by_broker_verify() {
        let ring = KeyRing::generate("k1");
        assert!(ring.verify(&forged_as_claims(&ring)).is_err());
        assert!(ring.verify(&real_delegation(&ring)).is_err());
        let broker = ring
            .mint(
                "w",
                "p",
                &[CredentialId("anthropic".into())],
                Duration::from_secs(60),
                &ScopeClaim::Unscoped,
            )
            .unwrap();
        assert!(ring.verify(&broker).is_ok(), "positive control");
    }

    #[test]
    fn a_delegation_typ_is_refused_by_verify_tunnel() {
        let ring = KeyRing::generate("k1");
        assert!(ring.verify_tunnel(&forged_as_claims(&ring)).is_err());
        assert!(ring.verify_tunnel(&real_delegation(&ring)).is_err());
        let tunnel = ring
            .mint_tunnel(
                "w",
                "p",
                &[CredentialId("t".into())],
                Duration::from_secs(60),
            )
            .unwrap();
        assert!(ring.verify_tunnel(&tunnel).is_ok(), "positive control");
    }

    #[test]
    fn a_delegation_typ_is_refused_by_identity_verify() {
        let ring = KeyRing::generate("k1");
        let as_identity = ring
            .sign(&IdentityTokenClaims {
                typ: TYP_DELEGATION.to_string(),
                aud: "rag".into(),
                sub: "p".into(),
                channel_instance: "c".into(),
                conversation_ref: "r".into(),
                exp: far_future(),
                channel_verified: None,
                channel_trust: None,
                username: None,
                email: None,
                groups: None,
                conversation_kind: None,
                purpose: None,
            })
            .unwrap();
        let v = ring.verifying_only();
        assert!(v.verify_identity(&as_identity, "rag").is_err());
        let real = real_delegation(&ring);
        assert!(v.verify_identity(&real, "rag").is_err());
        assert!(v.verify_identity(&real, GATEWAY_AUDIENCE).is_err());
        let ident = ring
            .mint_identity("p", "c", "r", "rag", Duration::from_secs(60))
            .unwrap();
        assert!(v.verify_identity(&ident, "rag").is_ok(), "positive control");
    }

    #[test]
    fn mint_refuses_an_empty_sub_or_via() {
        let ring = KeyRing::generate("k1");
        let ttl = Duration::from_secs(60);
        assert!(ring.mint_delegation(&turn_claims("tool:t"), ttl).is_ok());
        let mut c = turn_claims("tool:t");
        c.sub = String::new();
        assert!(ring.mint_delegation(&c, ttl).is_err());
        assert!(ring.mint_delegation(&turn_claims(""), ttl).is_err());
    }

    /// Wire twin with every shape field free, so a correctly signed token can
    /// violate exactly one shape rule.
    #[derive(Serialize, Clone)]
    struct ShapeWire {
        typ: &'static str,
        aud: &'static str,
        sub: &'static str,
        via: &'static str,
        mode: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        turn_id: Option<&'static str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        channel_instance: Option<&'static str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        conversation_ref: Option<&'static str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cid: Option<&'static str>,
        depth: u8,
        #[serde(skip_serializing_if = "Option::is_none")]
        epoch: Option<i32>,
        exp: i64,
    }

    fn valid_turn_wire() -> ShapeWire {
        ShapeWire {
            typ: TYP_DELEGATION,
            aud: GATEWAY_AUDIENCE,
            sub: "s",
            via: "capability:x",
            mode: "turn",
            turn_id: Some("t"),
            channel_instance: Some("c"),
            conversation_ref: Some("r"),
            cid: Some("00000000-0000-4000-8000-0000000000c1"),
            depth: 1,
            epoch: None,
            exp: far_future(),
        }
    }

    fn valid_service_wire() -> ShapeWire {
        ShapeWire {
            mode: "service",
            turn_id: None,
            channel_instance: None,
            conversation_ref: None,
            cid: None,
            epoch: Some(0),
            ..valid_turn_wire()
        }
    }

    #[test]
    fn verify_refuses_every_shape_violation_in_a_correctly_signed_token() {
        let ring = KeyRing::generate("k1");
        // positive controls: the unmodified wires verify
        assert!(ring
            .verify_delegation(&ring.sign(&valid_turn_wire()).unwrap())
            .is_ok());
        assert!(ring
            .verify_delegation(&ring.sign(&valid_service_wire()).unwrap())
            .is_ok());
        let cases: Vec<(&str, ShapeWire)> = vec![
            (
                "depth 0",
                ShapeWire {
                    depth: 0,
                    ..valid_turn_wire()
                },
            ),
            (
                "turn without turn_id",
                ShapeWire {
                    turn_id: None,
                    ..valid_turn_wire()
                },
            ),
            (
                "turn without channel_instance",
                ShapeWire {
                    channel_instance: None,
                    ..valid_turn_wire()
                },
            ),
            (
                "turn without conversation_ref",
                ShapeWire {
                    conversation_ref: None,
                    ..valid_turn_wire()
                },
            ),
            (
                "turn with a negative execution epoch",
                ShapeWire {
                    epoch: Some(-1),
                    ..valid_turn_wire()
                },
            ),
            (
                "service without epoch",
                ShapeWire {
                    epoch: None,
                    ..valid_service_wire()
                },
            ),
            (
                "service with turn_id",
                ShapeWire {
                    turn_id: Some("t"),
                    ..valid_service_wire()
                },
            ),
            (
                "service with channel_instance",
                ShapeWire {
                    channel_instance: Some("c"),
                    ..valid_service_wire()
                },
            ),
            (
                "service with conversation_ref",
                ShapeWire {
                    conversation_ref: Some("r"),
                    ..valid_service_wire()
                },
            ),
            (
                "empty sub",
                ShapeWire {
                    sub: "",
                    ..valid_turn_wire()
                },
            ),
            (
                "empty via",
                ShapeWire {
                    via: "",
                    ..valid_turn_wire()
                },
            ),
        ];
        for (name, wire) in cases {
            let t = ring.sign(&wire).unwrap();
            assert!(
                ring.verify_delegation(&t).is_err(),
                "{name} must be refused at verify"
            );
        }
    }

    #[test]
    fn the_budget_boundary_is_inclusive_and_the_error_carries_the_code() {
        let tok = "x".repeat(100);
        assert!(
            within_token_budget(&tok, 100).is_ok(),
            "exactly at the limit passes"
        );
        let err = within_token_budget(&tok, 99).unwrap_err();
        assert_eq!((err.size, err.max), (100, 99));
        assert!(err.to_string().contains(IDENTITY_CLAIMS_TOO_LARGE), "{err}");
        assert_eq!(IDENTITY_CLAIMS_TOO_LARGE, "identity_claims_too_large");
        assert!(
            within_token_budget("", 0).is_ok(),
            "an empty token fits a zero budget (degenerate control)"
        );
        assert!(within_token_budget("x", 0).is_err());
    }
    fn task_claims() -> DelegationClaims {
        DelegationClaims { tree: None, cid: None,
            scope: ScopeClaim::Unscoped,
            agent_run: None,
            guard_hops: None,
            sub: "11111111-1111-1111-1111-111111111111".to_string(),
            via: "capability:rag".to_string(),
            mode: DelegationMode::Task,
            turn_id: None,
            channel_instance: Some("chan-1".to_string()),
            conversation_ref: Some("conv-1".to_string()),
            depth: 1,
            epoch: Some(0),
            task_id: Some("22222222-2222-2222-2222-222222222222".to_string()),
        }
    }

    #[test]
    fn a_task_delegation_round_trips_every_claim() {
        let ring = KeyRing::generate("k1");
        let token = ring
            .mint_delegation(&task_claims(), Duration::from_secs(60))
            .unwrap();
        assert_eq!(ring.verify_delegation(&token).unwrap(), task_claims());
        // Positive control for the shape tests below: the turn and service tokens still work.
        assert!(ring
            .mint_delegation(&turn_claims("capability:rag"), Duration::from_secs(60))
            .is_ok());
        assert!(ring
            .mint_delegation(&service_claims(), Duration::from_secs(60))
            .is_ok());
    }

    #[test]
    fn the_task_mode_shape_rules_are_enforced_at_mint() {
        let ring = KeyRing::generate("k1");
        let mint = |c: &DelegationClaims| ring.mint_delegation(c, Duration::from_secs(60));
        for (what, bad) in [
            (
                "no task_id",
                DelegationClaims {
                    task_id: None,
                    ..task_claims()
                },
            ),
            (
                "empty task_id",
                DelegationClaims {
                    task_id: Some(String::new()),
                    ..task_claims()
                },
            ),
            (
                "a turn_id",
                DelegationClaims {
                    turn_id: Some("t".into()),
                    ..task_claims()
                },
            ),
            (
                "no epoch",
                DelegationClaims {
                    epoch: None,
                    ..task_claims()
                },
            ),
            (
                "no channel",
                DelegationClaims {
                    channel_instance: None,
                    ..task_claims()
                },
            ),
            (
                "no conversation",
                DelegationClaims {
                    conversation_ref: None,
                    ..task_claims()
                },
            ),
        ] {
            assert!(mint(&bad).is_err(), "task mode with {what} must be refused");
        }
        // The other modes may not carry a task_id (a turn token must not double as a task token).
        assert!(mint(&DelegationClaims {
            task_id: Some("x".into()),
            ..turn_claims("capability:rag")
        })
        .is_err());
        assert!(mint(&DelegationClaims {
            task_id: Some("x".into()),
            ..service_claims()
        })
        .is_err());
    }

    #[test]
    fn a_forged_task_token_without_a_task_id_or_a_turn_token_with_one_is_refused_at_verify() {
        #[derive(Serialize)]
        struct Wire<'a> {
            typ: &'a str,
            aud: &'a str,
            sub: &'a str,
            via: &'a str,
            mode: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            turn_id: Option<&'a str>,
            channel_instance: &'a str,
            conversation_ref: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            task_id: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            epoch: Option<i32>,
            #[serde(skip_serializing_if = "Option::is_none")]
            cid: Option<&'a str>,
            depth: u8,
            exp: i64,
        }
        let ring = KeyRing::generate("k1");
        let exp = (std::time::SystemTime::now() + Duration::from_secs(60))
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let wire_with = |mode, turn_id, task_id, epoch| {
            ring.sign(&Wire {
                typ: "delegation",
                aud: "kubeclaw-gateway",
                sub: "11111111-1111-1111-1111-111111111111",
                via: "capability:rag",
                mode,
                turn_id,
                channel_instance: "chan-1",
                conversation_ref: "conv-1",
                task_id,
                epoch,
                cid: (mode == "turn").then_some("00000000-0000-4000-8000-0000000000c1"),
                depth: 1,
                exp,
            })
            .unwrap()
        };
        // A task token carries the service principal's epoch; the others never gain one by being forged here.
        let wire = |mode, turn_id, task_id| {
            wire_with(mode, turn_id, task_id, (mode == "task").then_some(0))
        };
        assert!(
            ring.verify_delegation(&wire_with("task", None, Some("t-1"), None))
                .is_err(),
            "a task token without an epoch is refused at verify"
        );
        assert!(
            ring.verify_delegation(&wire("task", None, Some("t-1")))
                .is_ok(),
            "positive control"
        );
        assert!(ring.verify_delegation(&wire("task", None, None)).is_err());
        assert!(ring
            .verify_delegation(&wire("task", Some("turn"), Some("t-1")))
            .is_err());
        assert!(ring
            .verify_delegation(&wire("turn", Some("turn"), Some("t-1")))
            .is_err());
        assert!(
            ring.verify_delegation(&wire("turn", Some("turn"), None))
                .is_ok(),
            "a plain turn token still verifies"
        );
    }

    #[test]
    fn mint_until_signs_exactly_the_given_exp_and_claims() {
        let ring = KeyRing::generate("k1");
        let exp = 1_900_000_000; // a fixed instant in the future: the argument is used as given
        let principal = "00000000-0000-0000-0000-000000000007";
        let token = ring
            .mint_until(
                "capability:docs",
                principal,
                &[CredentialId("a".into()), CredentialId("b".into())],
                exp,
                &ScopeClaim::Unscoped,
            )
            .unwrap();
        assert_eq!(
            ring.verify(&token).unwrap(),
            Claims {
                tsc: None,
                sub: principal.into(),
                workload: "capability:docs".into(),
                creds: vec!["a".into(), "b".into()],
                exp,
                typ: TYP_BROKER.into(),
                pri: String::new(),
                svc: Vec::new(),
                svc_exp: 0,
                tid: String::new(),
                jid: String::new(),
            }
        );
    }

    #[test]
    fn mint_is_mint_until_with_the_ttl_expiry() {
        let ring = KeyRing::generate("k1");
        let t0 = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let token = ring.mint("w", "p", &[], Duration::from_secs(60), &ScopeClaim::Unscoped).unwrap();
        let exp = ring.verify(&token).unwrap().exp;
        assert!(
            (t0 + 59..=t0 + 61).contains(&exp),
            "ttl 60 s: exp {exp} vs now {t0}"
        );
    }

    #[test]
    fn mint_until_a_past_exp_is_refused_by_verify_and_a_delegation_is_not_a_broker_token() {
        let ring = KeyRing::generate("k1");
        let past = ring
            .mint_until("w", "p", &[CredentialId("a".into())], 1, &ScopeClaim::Unscoped)
            .unwrap();
        assert!(
            ring.verify(&past).is_err(),
            "expired: the broker would answer 401"
        );
        let delegation = ring
            .mint_delegation(
                &DelegationClaims { tree: None, cid: None,
                    scope: ScopeClaim::Unscoped,
                    agent_run: None,
                    guard_hops: None,
                    sub: "p".into(),
                    via: "capability:docs".into(),
                    mode: DelegationMode::Service,
                    turn_id: None,
                    channel_instance: None,
                    conversation_ref: None,
                    depth: 1,
                    epoch: Some(0),
                    task_id: None,
                },
                Duration::from_secs(60),
            )
            .unwrap();
        assert!(
            ring.verify(&delegation).is_err(),
            "typ delegation is refused on the credential path"
        );
        let ok = ring.mint_until("w", "p", &[], 4_000_000_000, &ScopeClaim::Unscoped).unwrap();
        assert!(ring.verify(&ok).is_ok(), "positive control");
    }

    // ---- secret backends: descriptors in the broker token (spec 4.3) ----

    fn svc_desc(n: u128) -> SvcDescriptor {
        SvcDescriptor {
            id: uuid::Uuid::from_u128(n),
            owner: None,
            host: "api.acme.test".into(),
            port: 443,
            path_prefix: String::new(),
            position: ServicePosition::Bearer,
            secret: SvcSecret::Managed {
                key: "shared-key".into(),
            },
            template: false,
        }
    }

    #[test]
    fn a_legacy_token_without_pri_or_svc_still_verifies_with_empty_defaults() {
        #[derive(Serialize)]
        struct LegacyClaims {
            sub: String,
            workload: String,
            creds: Vec<String>,
            exp: i64,
            typ: String,
        }
        let ring = KeyRing::generate("k1");
        let token = ring
            .sign(&LegacyClaims {
                sub: "p".into(),
                workload: "w".into(),
                creds: vec!["anthropic".into()],
                exp: sdk_expiry_secs(Duration::from_secs(60)).unwrap(),
                typ: TYP_BROKER.into(),
            })
            .unwrap();
        let c = ring.verify(&token).unwrap();
        assert_eq!(c.pri, "");
        assert!(c.svc.is_empty());
    }

    #[test]
    fn empty_pri_and_svc_are_omitted_from_the_wire_so_existing_tokens_do_not_grow() {
        let ring = KeyRing::generate("k1");
        let token = ring.mint("w", "p", &[], Duration::from_secs(60), &ScopeClaim::Unscoped).unwrap();
        let p = payload_json(&token);
        assert!(p.get("pri").is_none(), "{p}");
        assert!(p.get("svc").is_none(), "{p}");
    }

    #[test]
    fn mint_with_services_round_trips_every_position_and_secret_kind() {
        let ring = KeyRing::generate("k1");
        let user = uuid::Uuid::from_u128(0xAA);
        let svc = vec![
            svc_desc(1),
            SvcDescriptor {
                id: uuid::Uuid::from_u128(2),
                owner: Some(user),
                position: ServicePosition::Header {
                    name: "X-Api-Key".into(),
                },
                secret: SvcSecret::Managed {
                    key: uuid::Uuid::from_u128(2).to_string(),
                },
                path_prefix: "/v1".into(),
                port: 8443,
                ..svc_desc(2)
            },
            SvcDescriptor {
                position: ServicePosition::Basic {
                    username: "bot".into(),
                },
                secret: SvcSecret::External {
                    r#ref: "k8s:creds#token".into(),
                },
                ..svc_desc(3)
            },
            SvcDescriptor {
                position: ServicePosition::Body {
                    field: "client_secret".into(),
                },
                ..svc_desc(4)
            },
            // R-C: an operator per_user template instantiated for the principal.
            SvcDescriptor {
                owner: Some(user),
                secret: SvcSecret::Managed {
                    key: uuid::Uuid::from_u128(5).to_string(),
                },
                template: true,
                ..svc_desc(5)
            },
        ];
        let token = ring
            .mint_job_with_services(
                JOB_ID,
                "user:alice",
                &[CredentialId("anthropic".into())],
                &user.to_string(),
                &svc,
                Duration::from_secs(60),
                &ScopeClaim::Unscoped,
            )
            .unwrap();
        let c = ring.verify(&token).unwrap();
        assert_eq!(c.pri, user.to_string());
        assert_eq!(c.svc, svc);
        assert_eq!(c.creds, vec!["anthropic".to_string()]);
        assert_eq!(c.typ, TYP_BROKER_JOB);
        assert_eq!((c.jid.as_str(), c.workload.as_str()), (JOB_ID.to_string().as_str(), JOB_ID.to_string().as_str()));
    }

    #[test]
    fn template_defaults_to_false_on_the_wire_and_survives_when_true() {
        let mut v = serde_json::to_value(svc_desc(1)).unwrap();
        assert_eq!(v["template"], serde_json::json!(false));
        v.as_object_mut().unwrap().remove("template");
        let d: SvcDescriptor = serde_json::from_value(v).unwrap();
        assert!(
            !d.template,
            "a descriptor without `template` decodes as a non-template"
        );
        let t = SvcDescriptor {
            template: true,
            ..svc_desc(1)
        };
        let back: SvcDescriptor =
            serde_json::from_value(serde_json::to_value(&t).unwrap()).unwrap();
        assert!(back.template);
    }

    #[test]
    fn the_owner_must_equal_the_principal_even_for_a_template_descriptor() {
        let ring = KeyRing::generate("k1");
        let alice = uuid::Uuid::from_u128(0xA1);
        let bob = uuid::Uuid::from_u128(0xB0);
        let tmpl = |owner| SvcDescriptor {
            owner: Some(owner),
            template: true,
            ..svc_desc(1)
        };
        assert!(ring
            .mint_job_with_services(
                JOB_ID,
                "p",
                &[],
                &alice.to_string(),
                &[tmpl(alice)],
                Duration::from_secs(60), &ScopeClaim::Unscoped
            )
            .is_ok());
        assert!(ring
            .mint_job_with_services(
                JOB_ID,
                "p",
                &[],
                &alice.to_string(),
                &[tmpl(bob)],
                Duration::from_secs(60), &ScopeClaim::Unscoped
            )
            .is_err());
    }

    #[test]
    fn the_descriptor_wire_shapes_are_pinned() {
        assert_eq!(
            serde_json::to_value(ServicePosition::Bearer).unwrap(),
            serde_json::json!({"type": "bearer"})
        );
        assert_eq!(
            serde_json::to_value(ServicePosition::Header {
                name: "X-Api-Key".into()
            })
            .unwrap(),
            serde_json::json!({"type": "header", "name": "X-Api-Key"})
        );
        assert_eq!(
            serde_json::to_value(ServicePosition::Basic {
                username: "u".into()
            })
            .unwrap(),
            serde_json::json!({"type": "basic", "username": "u"})
        );
        assert_eq!(
            serde_json::to_value(ServicePosition::Body { field: "f".into() }).unwrap(),
            serde_json::json!({"type": "body", "field": "f"})
        );
        assert_eq!(
            serde_json::to_value(SvcSecret::Managed { key: "k".into() }).unwrap(),
            serde_json::json!({"managed": {"key": "k"}})
        );
        assert_eq!(
            serde_json::to_value(SvcSecret::External {
                r#ref: "k8s:a#b".into()
            })
            .unwrap(),
            serde_json::json!({"external": {"ref": "k8s:a#b"}})
        );
        // Unknown position types and secret kinds are a decode error, never a default.
        assert!(
            serde_json::from_value::<ServicePosition>(serde_json::json!({"type": "cookie"}))
                .is_err()
        );
        assert!(
            serde_json::from_value::<SvcSecret>(serde_json::json!({"vault": {"path": "x"}}))
                .is_err()
        );
    }

    #[test]
    fn mint_with_services_refuses_more_than_sixteen_descriptors() {
        let ring = KeyRing::generate("k1");
        let sixteen: Vec<_> = (1..=16).map(svc_desc).collect();
        assert!(ring
            .mint_job_with_services(JOB_ID, "p", &[], "", &sixteen, Duration::from_secs(60), &ScopeClaim::Unscoped)
            .is_ok());
        let seventeen: Vec<_> = (1..=17).map(svc_desc).collect();
        let err = ring
            .mint_job_with_services(JOB_ID, "p", &[], "", &seventeen, Duration::from_secs(60), &ScopeClaim::Unscoped)
            .unwrap_err();
        assert!(err.to_string().contains("at most 16"), "{err}");
    }

    fn unix_now() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    fn owned_desc(n: u128, owner: uuid::Uuid) -> SvcDescriptor {
        SvcDescriptor {
            owner: Some(owner),
            template: true,
            ..svc_desc(n)
        }
    }

    #[test]
    fn mint_user_credentials_round_trips_tid_pri_svc_and_bounds_svc_exp_to_exp() {
        let ring = KeyRing::generate("k1");
        let pri = uuid::Uuid::from_u128(7);
        let svc = vec![owned_desc(1, pri), owned_desc(2, pri)];
        let tok = ring
            .mint_user_credentials(
                "capability:crm",
                &pri.to_string(),
                &svc,
                "turn-42",
                USER_CREDENTIAL_TTL,
                &ScopeClaim::Unscoped,
            )
            .unwrap();
        let c = ring.verify(&tok).unwrap();
        assert_eq!(c.typ, TYP_BROKER);
        assert_eq!(c.tid, "turn-42");
        assert_eq!(c.pri, pri.to_string());
        assert_eq!(c.sub, pri.to_string());
        assert_eq!(c.workload, "capability:crm");
        assert!(
            c.creds.is_empty(),
            "a user-credential token names no catalog credential"
        );
        assert_eq!(c.svc, svc);
        assert_eq!(
            c.svc_exp, c.exp,
            "descriptors live exactly as long as the token"
        );
        assert!(
            (unix_now() + 115..=unix_now() + 121).contains(&c.exp),
            "ttl is 120 s, got {}",
            c.exp - unix_now()
        );
    }

    #[test]
    fn mint_user_credentials_refuses_what_it_must_never_sign() {
        let ring = KeyRing::generate("k1");
        let pri = uuid::Uuid::from_u128(7);
        let other = uuid::Uuid::from_u128(8);
        let p = pri.to_string();
        let ok = vec![owned_desc(1, pri)];
        let w = "capability:crm";
        let ttl = USER_CREDENTIAL_TTL;
        assert_eq!(USER_CREDENTIAL_TTL, Duration::from_secs(120));
        assert!(
            ring.mint_user_credentials(w, &p, &ok, "t", ttl + Duration::from_secs(1), &ScopeClaim::Unscoped)
                .is_err(),
            "ttl above 120 s"
        );
        assert!(
            ring.mint_user_credentials(w, &p, &[], "t", ttl, &ScopeClaim::Unscoped).is_err(),
            "empty svc"
        );
        assert!(
            ring.mint_user_credentials(w, "", &ok, "t", ttl, &ScopeClaim::Unscoped).is_err(),
            "empty pri"
        );
        assert!(
            ring.mint_user_credentials(w, "not-a-uuid", &ok, "t", ttl, &ScopeClaim::Unscoped)
                .is_err(),
            "pri not a uuid"
        );
        assert!(
            ring.mint_user_credentials(w, &p, &ok, "", ttl, &ScopeClaim::Unscoped).is_err(),
            "empty turn id"
        );
        assert!(
            ring.mint_user_credentials(w, &p, &[owned_desc(1, other)], "t", ttl, &ScopeClaim::Unscoped)
                .is_err(),
            "a descriptor owned by another user"
        );
        assert!(
            ring.mint_user_credentials(w, &p, &[svc_desc(1)], "t", ttl, &ScopeClaim::Unscoped)
                .is_err(),
            "an ownerless (shared) descriptor does not belong in a per-user token"
        );
        assert!(
            ring.mint_user_credentials(w, &p, &[owned_desc(1, pri), owned_desc(1, pri)], "t", ttl, &ScopeClaim::Unscoped)
                .is_err(),
            "duplicate descriptor ids"
        );
        let many: Vec<_> = (0..17u128).map(|n| owned_desc(n + 1, pri)).collect();
        assert!(
            ring.mint_user_credentials(w, &p, &many, "t", ttl, &ScopeClaim::Unscoped).is_err(),
            "more than 16"
        );
    }

    #[test]
    fn a_token_without_tid_serialises_byte_identically_and_verifies() {
        let ring = KeyRing::generate("k1");
        // The wire form of every pre-existing mint path has no `tid` member.
        let plain = ring
            .mint_job_with_services(JOB_ID, "u", &[], "", &[], Duration::from_secs(60), &ScopeClaim::Unscoped)
            .unwrap();
        let payload = plain.split('.').nth(1).unwrap();
        let json: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap();
        assert!(json.get("tid").is_none(), "{json}");
        let c = ring.verify(&plain).unwrap();
        assert_eq!(c.tid, "");
        // An old token (no `tid` on the wire) deserialises to the empty default.
        let old = r#"{"sub":"u","workload":"w","creds":[],"exp":1,"typ":"broker"}"#;
        assert_eq!(serde_json::from_str::<Claims>(old).unwrap().tid, "");
        // Serialising an empty `tid` writes no member at all.
        let s = serde_json::to_string(&serde_json::from_str::<Claims>(old).unwrap()).unwrap();
        assert!(!s.contains("tid"), "{s}");
        // And a user-credential token does carry it.
        let pri = uuid::Uuid::from_u128(7);
        let user = ring
            .mint_user_credentials(
                "capability:c",
                &pri.to_string(),
                &[owned_desc(1, pri)],
                "turn-9",
                USER_CREDENTIAL_TTL,
                &ScopeClaim::Unscoped,
            )
            .unwrap();
        let payload = user.split('.').nth(1).unwrap();
        let json: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap();
        assert_eq!(json["tid"], "turn-9");
    }

    /// The verifier bounds a scoped user-credential token against its own clock (the token has no `iat`), so the mint stays
    /// `SCOPED_USER_CREDENTIAL_SKEW` short of that bound: a verifier whose clock runs that far behind the minter's still
    /// accepts a token minted a moment ago. An unscoped one has no such bound and keeps the full lifetime.
    #[test]
    fn a_scoped_user_credential_token_is_minted_inside_the_verifiers_bound() {
        let ring = KeyRing::generate("k1");
        let pri = uuid::Uuid::from_u128(7);
        let svc = vec![owned_desc(1, pri)];
        let mint = |scope: &ScopeClaim| {
            let before = sdk_expiry_secs(Duration::ZERO).unwrap();
            let tok = ring
                .mint_user_credentials("capability:crm", &pri.to_string(), &svc, "turn-1", USER_CREDENTIAL_TTL, scope)
                .unwrap();
            let c = ring.verify(&tok).unwrap();
            assert_eq!(c.svc_exp, c.exp);
            (c, before)
        };
        let ttl = USER_CREDENTIAL_TTL.as_secs() as i64;
        let skew = SCOPED_USER_CREDENTIAL_SKEW.as_secs() as i64;
        assert!(skew >= 5, "a margin below the usual clock tolerance of a cluster is no margin");
        let (c, before) = mint(&scoped(&["api.test"]));
        assert_eq!(c.typ, TYP_BROKER_SCOPED);
        // `before + 1` allows the second to turn over between the two clock reads.
        assert!(c.exp <= before + 1 + ttl - skew, "scoped: {} s", c.exp - before);
        assert!(c.exp >= before + ttl - skew);
        let (c, before) = mint(&ScopeClaim::Unscoped);
        assert_eq!(c.typ, TYP_BROKER);
        assert!(c.exp >= before + ttl, "unscoped: {} s", c.exp - before);
    }

    #[test]
    fn only_the_descriptors_are_capped_at_fifteen_minutes_not_the_token() {
        let ring = KeyRing::generate("k1");
        let svc = vec![svc_desc(1)];
        let creds = [CredentialId("anthropic".into())];
        let long = ring
            .mint_job_with_services(JOB_ID, "u", &creds, "", &svc, Duration::from_secs(3600), &ScopeClaim::Unscoped)
            .unwrap();
        let c = ring.verify(&long).unwrap();
        assert!(
            (unix_now() + 3590..=unix_now() + 3601).contains(&c.exp),
            "the token keeps its full ttl, got {} s",
            c.exp - unix_now()
        );
        assert!(
            (unix_now() + 890..=unix_now() + 901).contains(&c.svc_exp),
            "descriptors capped at 15 min, got {} s",
            c.svc_exp - unix_now()
        );
        assert_eq!(c.svc, svc);
        assert_eq!(c.creds, vec!["anthropic".to_string()]);
        let short = ring
            .mint_job_with_services(JOB_ID, "u", &[], "", &svc, Duration::from_secs(60), &ScopeClaim::Unscoped)
            .unwrap();
        let c = ring.verify(&short).unwrap();
        assert!(c.exp <= unix_now() + 61);
        assert_eq!(c.svc_exp, c.exp, "a shorter ttl bounds the descriptors too");
        // Without descriptors there is no svc_exp at all, on the wire or in the claims.
        let plain = ring
            .mint_job_with_services(JOB_ID, "u", &[], "", &[], Duration::from_secs(3600), &ScopeClaim::Unscoped)
            .unwrap();
        let c = ring.verify(&plain).unwrap();
        assert!(c.exp > unix_now() + 3000);
        assert_eq!(c.svc_exp, 0);
        let payload = plain.split('.').nth(1).unwrap();
        let json: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap();
        assert!(
            json.get("svc_exp").is_none() && json.get("svc").is_none(),
            "{json}"
        );
    }

    #[cfg(feature = "test-support")]
    fn forged_svc_claims(svc_exp: i64, exp: i64, svc: Vec<SvcDescriptor>) -> Claims {
        Claims {
            tsc: None,
            sub: "u".into(),
            workload: "w".into(),
            creds: vec!["anthropic".into()],
            exp,
            typ: TYP_BROKER.into(),
            pri: String::new(),
            svc,
            svc_exp,
            tid: String::new(),
            jid: String::new(),
        }
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn verify_fails_closed_on_a_bad_svc_exp() {
        let ring = KeyRing::generate("k1");
        let now = unix_now();
        let svc = vec![svc_desc(1)];
        let missing = ring
            .sign_claims_unchecked_for_tests(&forged_svc_claims(0, now + 600, svc.clone()))
            .unwrap();
        assert!(
            ring.verify(&missing).is_err(),
            "descriptors without svc_exp"
        );
        let beyond = ring
            .sign_claims_unchecked_for_tests(&forged_svc_claims(now + 601, now + 600, svc.clone()))
            .unwrap();
        assert!(ring.verify(&beyond).is_err(), "svc_exp after exp");
        let ok = ring
            .sign_claims_unchecked_for_tests(&forged_svc_claims(now + 300, now + 600, svc))
            .unwrap();
        assert_eq!(ring.verify(&ok).unwrap().svc.len(), 1);
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn verify_drops_expired_descriptors_but_keeps_the_token_and_its_creds() {
        let ring = KeyRing::generate("k1");
        let now = unix_now();
        let t = ring
            .sign_claims_unchecked_for_tests(&forged_svc_claims(
                now - 1,
                now + 3600,
                vec![svc_desc(1)],
            ))
            .unwrap();
        let c = ring.verify(&t).unwrap();
        assert!(c.svc.is_empty(), "expired descriptors are cleared");
        assert_eq!(c.creds, vec!["anthropic".to_string()]);
        assert!(c.exp > now + 3000);
    }

    #[test]
    fn the_until_variant_refuses_an_exp_beyond_fifteen_minutes_when_it_carries_descriptors() {
        let ring = KeyRing::generate("k1");
        let svc = vec![svc_desc(1)];
        assert!(ring
            .mint_with_services_until("w", "u", &[], "", &svc, unix_now() + 3600, &ScopeClaim::Unscoped)
            .is_err());
        let ok = ring
            .mint_with_services_until("w", "u", &[], "", &svc, unix_now() + 900, &ScopeClaim::Unscoped)
            .unwrap();
        assert_eq!(ring.verify(&ok).unwrap().svc, svc);
        assert!(
            ring.mint_with_services_until("w", "u", &[], "", &[], unix_now() + 3600, &ScopeClaim::Unscoped)
                .is_ok(),
            "no descriptors, no cap"
        );
        // The checks of mint_job_with_services apply to the _until form too (owner must be the principal).
        let mut owned = svc_desc(2);
        owned.owner = Some(uuid::Uuid::from_u128(7));
        assert!(ring
            .mint_with_services_until(
                "w",
                "u",
                &[],
                &uuid::Uuid::from_u128(8).to_string(),
                &[owned],
                unix_now() + 60, &ScopeClaim::Unscoped
            )
            .is_err());
    }

    #[test]
    fn mint_with_services_refuses_an_owner_that_is_not_the_principal_and_a_malformed_principal() {
        let ring = KeyRing::generate("k1");
        let alice = uuid::Uuid::from_u128(0xA1);
        let bob = uuid::Uuid::from_u128(0xB0);
        let owned_by_bob = SvcDescriptor {
            owner: Some(bob),
            ..svc_desc(1)
        };
        let err = ring
            .mint_job_with_services(
                JOB_ID,
                "p",
                &[],
                &alice.to_string(),
                std::slice::from_ref(&owned_by_bob),
                Duration::from_secs(60),
                &ScopeClaim::Unscoped,
            )
            .unwrap_err();
        assert!(
            err.to_string().contains("other than the token's principal"),
            "{err}"
        );
        // No principal at all + an owned descriptor is the same refusal.
        assert!(ring
            .mint_job_with_services(JOB_ID, "p", &[], "", &[owned_by_bob], Duration::from_secs(60), &ScopeClaim::Unscoped)
            .is_err());
        // A principal that is not a uuid is refused even with no descriptors.
        assert!(ring
            .mint_job_with_services(JOB_ID, "p", &[], "user:alice", &[], Duration::from_secs(60), &ScopeClaim::Unscoped)
            .is_err());
        // Duplicate descriptor ids are ambiguous.
        assert!(ring
            .mint_job_with_services(
                JOB_ID,
                "p",
                &[],
                "",
                &[svc_desc(1), svc_desc(1)],
                Duration::from_secs(60), &ScopeClaim::Unscoped
            )
            .is_err());
    }

    #[test]
    fn verify_refuses_a_correctly_signed_token_with_more_than_sixteen_descriptors() {
        let ring = KeyRing::generate("k1");
        let forged = ring
            .sign(&Claims {
                tsc: None,
                sub: "p".into(),
                workload: "w".into(),
                creds: vec![],
                exp: sdk_expiry_secs(Duration::from_secs(60)).unwrap(),
                typ: TYP_BROKER.into(),
                pri: String::new(),
                svc: (1..=17).map(svc_desc).collect(),
                svc_exp: 0,
                tid: String::new(),
                jid: String::new(),
            })
            .unwrap();
        assert!(ring.verify(&forged).is_err());
    }

    // ---- secret-admin claim types and the op hash (spec 4.6) ----

    #[test]
    fn secret_admin_constants_are_the_documented_strings() {
        assert_eq!(TYP_SECRET_ADMIN, "secret-admin");
        assert_eq!(BROKER_INTERNAL_AUDIENCE, "broker-internal");
    }

    #[test]
    fn the_op_hash_is_deterministic_hex_and_binds_every_input() {
        let owner = Some(uuid::Uuid::from_u128(7));
        let b = HostBinding {
            host: "api.acme.test".into(),
            port: 443,
        };
        let base = secret_admin_op_hash("PUT", owner, "k", Some(&b), Some("v"));
        assert_eq!(base.len(), 64);
        assert!(base
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_eq!(
            base,
            secret_admin_op_hash("PUT", owner, "k", Some(&b), Some("v"))
        );

        let b2 = HostBinding {
            host: "api.acme.test".into(),
            port: 444,
        };
        let b3 = HostBinding {
            host: "evil.test".into(),
            port: 443,
        };
        let variants = [
            secret_admin_op_hash("DELETE", owner, "k", Some(&b), Some("v")),
            secret_admin_op_hash("PUT", None, "k", Some(&b), Some("v")),
            secret_admin_op_hash(
                "PUT",
                Some(uuid::Uuid::from_u128(8)),
                "k",
                Some(&b),
                Some("v"),
            ),
            secret_admin_op_hash("PUT", owner, "k2", Some(&b), Some("v")),
            secret_admin_op_hash("PUT", owner, "k", None, Some("v")),
            secret_admin_op_hash("PUT", owner, "k", Some(&b2), Some("v")),
            secret_admin_op_hash("PUT", owner, "k", Some(&b3), Some("v")),
            secret_admin_op_hash("PUT", owner, "k", Some(&b), Some("v2")),
            secret_admin_op_hash("PUT", owner, "k", Some(&b), None),
            secret_admin_op_hash("PUT", owner, "k", Some(&b), Some("")),
        ];
        for (i, v) in variants.iter().enumerate() {
            assert_ne!(v, &base, "variant {i} must change the hash");
        }
        let unique: std::collections::HashSet<_> = variants.iter().collect();
        assert_eq!(
            unique.len(),
            variants.len(),
            "variants must differ from each other too"
        );
    }

    #[test]
    fn the_op_hash_is_not_confusable_by_moving_bytes_between_fields() {
        let b = |host: &str| HostBinding {
            host: host.into(),
            port: 443,
        };
        let a1 = secret_admin_op_hash("PUT", None, "ab", Some(&b("c")), Some("v"));
        let a2 = secret_admin_op_hash("PUT", None, "a", Some(&b("bc")), Some("v"));
        assert_ne!(a1, a2);
        let m1 = secret_admin_op_hash("PUT", None, "k", None, None);
        let m2 = secret_admin_op_hash("PU", None, "Tk", None, None);
        assert_ne!(m1, m2);
    }

    #[test]
    fn secret_admin_claims_round_trip_through_json() {
        let c = SecretAdminClaims {
            typ: TYP_SECRET_ADMIN.into(),
            aud: BROKER_INTERNAL_AUDIENCE.into(),
            jti: "j-1".into(),
            iat: 100,
            exp: 125,
            op: "ab".repeat(32),
        };
        let back: SecretAdminClaims =
            serde_json::from_value(serde_json::to_value(&c).unwrap()).unwrap();
        assert_eq!(back, c);
    }

    // ---- secret-admin tokens (Task 4, spec §4.6) --------------------------------------------

    fn now_secs() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    /// Signs a `SecretAdminClaims` with arbitrary typ / aud / timing, the way an attacker (or a
    /// buggy coordinator) holding no signing key could NOT, but a compromised signer could.
    fn forged_secret_admin(
        ring: &KeyRing,
        typ: &str,
        aud: &str,
        iat_offset: i64,
        lifetime: i64,
        jti: &str,
    ) -> String {
        let iat = now_secs() + iat_offset;
        ring.sign(&SecretAdminClaims {
            typ: typ.to_string(),
            aud: aud.to_string(),
            jti: jti.to_string(),
            iat,
            exp: iat + lifetime,
            op: "b".repeat(64),
        })
        .unwrap()
    }

    fn good_forged(ring: &KeyRing, iat_offset: i64, lifetime: i64) -> String {
        forged_secret_admin(
            ring,
            TYP_SECRET_ADMIN,
            BROKER_INTERNAL_AUDIENCE,
            iat_offset,
            lifetime,
            "jti-1",
        )
    }

    #[test]
    fn secret_admin_token_round_trips_and_is_short_lived() {
        let ring = KeyRing::generate("k1");
        let op = "a".repeat(64);
        let token = ring.mint_secret_admin(&op).unwrap();
        let claims = ring.verifying_only().verify_secret_admin(&token).unwrap();
        assert_eq!(claims.typ, TYP_SECRET_ADMIN);
        assert_eq!(claims.aud, BROKER_INTERNAL_AUDIENCE);
        assert_eq!(claims.op, op);
        assert_eq!(claims.exp - claims.iat, SECRET_ADMIN_TOKEN_TTL_SECS);
        assert!(claims.exp - claims.iat <= SECRET_ADMIN_MAX_LIFETIME_SECS);
        assert!(!claims.jti.is_empty());
        let second = ring.mint_secret_admin(&op).unwrap();
        let second = ring.verifying_only().verify_secret_admin(&second).unwrap();
        assert_ne!(claims.jti, second.jti, "every mint has its own jti");
    }

    #[test]
    fn mint_secret_admin_refuses_a_malformed_op() {
        let ring = KeyRing::generate("k1");
        let (g64, a63, a65) = ("g".repeat(64), "a".repeat(63), "a".repeat(65));
        for bad in ["", "abc", g64.as_str(), a63.as_str(), a65.as_str()] {
            assert!(ring.mint_secret_admin(bad).is_err(), "{bad:?}");
        }
        assert!(
            ring.mint_secret_admin(&"A".repeat(64)).is_ok(),
            "uppercase hex digits are hex"
        );
    }

    #[test]
    fn p7_every_other_token_kind_is_refused_by_verify_secret_admin() {
        let ring = KeyRing::generate("k1");
        let vr = ring.verifying_only();
        let broker = ring
            .mint(
                "w",
                "p",
                &[CredentialId("a".into())],
                Duration::from_secs(60),
                &ScopeClaim::Unscoped,
            )
            .unwrap();
        let tunnel = ring
            .mint_tunnel(
                "w",
                "p",
                &[CredentialId("a".into())],
                Duration::from_secs(60),
            )
            .unwrap();
        let identity = ring
            .mint_identity("p", "chan", "conv", "aud", Duration::from_secs(60))
            .unwrap();
        let delegation = ring
            .mint_delegation(
                &DelegationClaims { tree: None, cid: None,
                    scope: ScopeClaim::Unscoped,
                    agent_run: None,
                    guard_hops: None,
                    sub: "p".into(),
                    via: "capability:docs".into(),
                    mode: DelegationMode::Service,
                    turn_id: None,
                    channel_instance: None,
                    conversation_ref: None,
                    depth: 1,
                    epoch: Some(0),
                    task_id: None,
                },
                Duration::from_secs(60),
            )
            .unwrap();
        for (name, token) in [
            ("broker", &broker),
            ("tunnel", &tunnel),
            ("identity", &identity),
            ("delegation", &delegation),
        ] {
            assert!(
                vr.verify_secret_admin(token).is_err(),
                "a {name} token must not be accepted on the internal listener"
            );
        }
        let ok = ring.mint_secret_admin(&"a".repeat(64)).unwrap();
        assert!(vr.verify_secret_admin(&ok).is_ok(), "positive control");
    }

    #[test]
    fn p7_a_secret_admin_token_is_refused_by_every_other_verifier() {
        let ring = KeyRing::generate("k1");
        let token = ring.mint_secret_admin(&"a".repeat(64)).unwrap();
        assert!(ring.verify(&token).is_err(), "8443 broker verifier");
        assert!(ring.verify_tunnel(&token).is_err(), "CONNECT verifier");
        assert!(ring.verify_delegation(&token).is_err(), "gateway verifier");
        assert!(
            ring.verifying_only()
                .verify_identity(&token, BROKER_INTERNAL_AUDIENCE)
                .is_err(),
            "identity verifier, even asked for the internal audience"
        );
    }

    #[test]
    fn p7_a_claims_shaped_token_with_typ_secret_admin_is_refused_by_the_broker_verifier() {
        // Shaped exactly like a broker token (sub/workload/creds/exp) so deserialization alone
        // cannot save us: only the `typ` check does.
        #[derive(Serialize)]
        struct Forged {
            sub: &'static str,
            workload: &'static str,
            creds: Vec<String>,
            exp: i64,
            typ: &'static str,
        }
        let ring = KeyRing::generate("k1");
        let forge = |typ: &'static str| {
            ring.sign(&Forged {
                sub: "p",
                workload: "w",
                creds: vec!["a".into()],
                exp: now_secs() + 60,
                typ,
            })
            .unwrap()
        };
        assert!(ring.verify(&forge(TYP_BROKER)).is_ok(), "positive control");
        assert!(ring.verify(&forge(TYP_SECRET_ADMIN)).is_err());
        assert!(ring.verify_tunnel(&forge(TYP_SECRET_ADMIN)).is_err());
    }

    #[test]
    fn p7_wrong_typ_with_the_secret_admin_shape_is_refused() {
        let ring = KeyRing::generate("k1");
        let vr = ring.verifying_only();
        assert!(
            vr.verify_secret_admin(&good_forged(&ring, 0, 20)).is_ok(),
            "positive control"
        );
        for typ in [TYP_BROKER, TYP_TUNNEL, "identity", ""] {
            let t = forged_secret_admin(&ring, typ, BROKER_INTERNAL_AUDIENCE, 0, 20, "jti-1");
            assert!(vr.verify_secret_admin(&t).is_err(), "typ {typ:?}");
        }
    }

    #[test]
    fn p7_wrong_or_missing_audience_is_refused() {
        let ring = KeyRing::generate("k1");
        let vr = ring.verifying_only();
        for aud in [GATEWAY_AUDIENCE, "broker", "broker-internal ", ""] {
            let t = forged_secret_admin(&ring, TYP_SECRET_ADMIN, aud, 0, 20, "jti-1");
            assert!(vr.verify_secret_admin(&t).is_err(), "aud {aud:?}");
        }
    }

    #[test]
    fn p7_lifetime_beyond_thirty_seconds_or_not_positive_is_refused() {
        let ring = KeyRing::generate("k1");
        let vr = ring.verifying_only();
        for lifetime in [1, 20, 30] {
            assert!(
                vr.verify_secret_admin(&good_forged(&ring, 0, lifetime))
                    .is_ok(),
                "lifetime {lifetime} is within the bound"
            );
        }
        // exp is still in the future (or just now) for these, so only the lifetime bound can
        // refuse them.
        for lifetime in [31, 60, 3600, 0, -5] {
            let t = good_forged(&ring, 0, lifetime);
            assert!(
                vr.verify_secret_admin(&t).is_err(),
                "lifetime {lifetime} must be refused"
            );
        }
    }

    #[test]
    fn p7_expired_token_is_refused() {
        let ring = KeyRing::generate("k1");
        let vr = ring.verifying_only();
        assert!(vr
            .verify_secret_admin(&good_forged(&ring, -100, 20))
            .is_err());
        assert!(
            vr.verify_secret_admin(&good_forged(&ring, -10, 20)).is_ok(),
            "positive control"
        );
    }

    #[test]
    fn p7_iat_far_in_the_future_is_refused() {
        let ring = KeyRing::generate("k1");
        let vr = ring.verifying_only();
        assert!(
            vr.verify_secret_admin(&good_forged(&ring, 5, 20)).is_ok(),
            "small skew is fine"
        );
        assert!(vr.verify_secret_admin(&good_forged(&ring, 60, 20)).is_err());
        assert!(vr
            .verify_secret_admin(&good_forged(&ring, 3600, 20))
            .is_err());
    }

    #[test]
    fn a_secret_admin_token_signed_by_another_key_ring_is_refused() {
        let ring = KeyRing::generate("k1");
        let other = KeyRing::generate("k1"); // same kid, different key
        let token = other.mint_secret_admin(&"a".repeat(64)).unwrap();
        assert!(ring.verifying_only().verify_secret_admin(&token).is_err());
        let unknown_kid = KeyRing::generate("zzz")
            .mint_secret_admin(&"a".repeat(64))
            .unwrap();
        assert!(ring
            .verifying_only()
            .verify_secret_admin(&unknown_kid)
            .is_err());
    }

    #[test]
    fn a_secret_admin_token_needs_a_bounded_non_empty_jti() {
        let ring = KeyRing::generate("k1");
        let vr = ring.verifying_only();
        let long = "j".repeat(65);
        for jti in ["", long.as_str()] {
            let t = forged_secret_admin(
                &ring,
                TYP_SECRET_ADMIN,
                BROKER_INTERNAL_AUDIENCE,
                0,
                20,
                jti,
            );
            assert!(vr.verify_secret_admin(&t).is_err(), "jti {jti:?}");
        }
    }

    // ---- the identity token's wire format as documented (docs/capability-author-guide.md, section 5b) ----


    #[test]
    fn egress_report_tokens_are_refused_by_every_other_verifier() {
        let ring = KeyRing::generate("k1");
        let vr = ring.verifying_only();
        let token = ring.mint_egress_report().unwrap();
        let claims = vr.verify_egress_report(&token).expect("positive control");
        assert_eq!(claims.typ, "egress-report");
        assert_eq!(claims.aud, "coordinator");
        assert_eq!(claims.exp - claims.iat, 120);
        assert!(ring.verify(&token).is_err(), "broker verifier");
        assert!(ring.verify_tunnel(&token).is_err(), "tunnel verifier");
        assert!(ring.verify_delegation(&token).is_err(), "delegation verifier");
        assert!(vr.verify_secret_admin(&token).is_err(), "secret-admin verifier");
        assert!(vr.verify_identity(&token, EGRESS_REPORT_AUDIENCE).is_err(), "identity verifier");
        assert!(vr.verify_identity(&token, GATEWAY_AUDIENCE).is_err(), "identity verifier");
    }

    #[test]
    fn other_tokens_are_refused_by_the_egress_report_verifier() {
        let ring = KeyRing::generate("k1");
        let vr = ring.verifying_only();
        let broker = ring
            .mint("w", "p", &[CredentialId("a".into())], Duration::from_secs(60), &ScopeClaim::Unscoped)
            .unwrap();
        let tunnel = ring
            .mint_tunnel("w", "p", &[CredentialId("a".into())], Duration::from_secs(60))
            .unwrap();
        let identity = ring
            .mint_identity("p", "chan", "conv", EGRESS_REPORT_AUDIENCE, Duration::from_secs(60))
            .unwrap();
        let delegation = ring
            .mint_delegation(
                &DelegationClaims { tree: None, cid: None,
                    scope: ScopeClaim::Unscoped,
                    agent_run: None,
                    guard_hops: None,
                    sub: "p".into(),
                    via: "capability:docs".into(),
                    mode: DelegationMode::Service,
                    turn_id: None,
                    channel_instance: None,
                    conversation_ref: None,
                    depth: 1,
                    epoch: Some(0),
                    task_id: None,
                },
                Duration::from_secs(60),
            )
            .unwrap();
        let admin = ring.mint_secret_admin(&"a".repeat(64)).unwrap();
        for (name, token) in [
            ("broker", &broker),
            ("tunnel", &tunnel),
            ("identity", &identity),
            ("delegation", &delegation),
            ("secret-admin", &admin),
        ] {
            assert!(
                vr.verify_egress_report(token).is_err(),
                "a {name} token must not be accepted as an egress-report token"
            );
        }
    }

    #[test]
    fn an_egress_report_token_with_the_wrong_audience_or_typ_is_refused() {
        let ring = KeyRing::generate("k1");
        let vr = ring.verifying_only();
        let iat = sdk_expiry_secs(Duration::ZERO).unwrap();
        for (typ, aud) in [("egress-report", "kubeclaw-gateway"), ("delegation", "coordinator")] {
            let t = ring
                .sign(&EgressReportClaims {
                    typ: typ.into(),
                    aud: aud.into(),
                    jti: "j".into(),
                    iat,
                    exp: iat + 60,
                })
                .unwrap();
            assert!(vr.verify_egress_report(&t).is_err(), "{typ}/{aud}");
        }
    }

    // ---- target scope claims (docs/specs/2026-12-24-v2-task-target-scope.md) ----

    const SCOPE_ROOT: &str = "5d0c7a30-2b0a-4c8e-9a41-0d2f6a1b7c11";

    fn scoped(hosts: &[&str]) -> ScopeClaim {
        let targets: Vec<_> = hosts.iter().map(|h| serde_json::json!({ "host": h })).collect();
        let scope = TargetScope::parse(&serde_json::json!({ "targets": targets })).unwrap();
        ScopeClaim::Scoped {
            root: Uuid::parse_str(SCOPE_ROOT).unwrap(),
            scope: std::sync::Arc::new(scope),
        }
    }

    fn tsc_json(hosts: &[&str]) -> serde_json::Value {
        let ScopeClaim::Scoped { scope, .. } = scoped(hosts) else {
            unreachable!()
        };
        let mut v = scope.canonical_json();
        v["root"] = serde_json::json!(SCOPE_ROOT);
        v
    }

    /// The `verify` this release replaced, frozen: an exact `typ == "broker"` check and nothing about `tsc`.
    fn frozen_old_verify(ring: &KeyRing, token: &str) -> anyhow::Result<Claims> {
        let key = ring.decoding_key(token)?;
        let mut validation = Validation::new(Algorithm::EdDSA);
        validation.leeway = 0;
        let data = jsonwebtoken::decode::<Claims>(token, &key, &validation)?;
        if data.claims.typ != "broker" {
            anyhow::bail!("token typ '{}' is not a broker token", data.claims.typ);
        }
        Ok(data.claims)
    }

    fn base_claims(typ: &str, tsc: Option<serde_json::Value>) -> serde_json::Value {
        let mut v = serde_json::json!({
            "sub": "u", "workload": "w", "creds": ["c"], "exp": far_future(), "typ": typ,
        });
        if let Some(t) = tsc {
            v["tsc"] = t;
        }
        if typ == "broker-scoped" || typ == "broker-job" {
            v["workload"] = JOB_ID.to_string().into();
            v["jid"] = JOB_ID.to_string().into();
        }
        v
    }

    #[test]
    fn scoped_mint_uses_the_scoped_typ_and_unscoped_does_not() {
        let ring = KeyRing::generate("k1");
        let creds = [CredentialId("c".to_string())];
        let ttl = Duration::from_secs(60);
        let plain = ring.mint("w", "u", &creds, ttl, &ScopeClaim::Unscoped).unwrap();
        let p = payload_json(&plain);
        assert_eq!(p["typ"], "broker");
        assert!(p.get("tsc").is_none(), "an unscoped token has no tsc member");
        // the exact bytes of an unscoped claims value do not change
        let c = Claims {
            sub: "u".into(),
            workload: "w".into(),
            creds: vec!["c".into()],
            exp: 1_900_000_000,
            typ: TYP_BROKER.into(),
            pri: String::new(),
            svc: Vec::new(),
            svc_exp: 0,
            tid: String::new(),
            tsc: None,
            jid: String::new(),
        };
        assert_eq!(
            serde_json::to_string(&c).unwrap(),
            r#"{"sub":"u","workload":"w","creds":["c"],"exp":1900000000,"typ":"broker"}"#
        );

        let sc = scoped(&["api.example.com"]);
        let tok = ring
            .mint_job_with_services(JOB_ID, "u", &creds, "", &[], ttl, &sc)
            .unwrap();
        let p = payload_json(&tok);
        assert_eq!(p["typ"], "broker-scoped");
        assert_eq!(p["tsc"], tsc_json(&["api.example.com"]));
        assert_eq!(p["jid"], JOB_ID.to_string());
        let claims = ring.verify(&tok).unwrap();
        assert_eq!(claims.typ, TYP_BROKER_SCOPED);
        assert_eq!(claims.scope_root(), SCOPE_ROOT);
        assert_eq!(ring.verify(&plain).unwrap().scope_root(), "");
        let svc = [svc_desc(1)];
        let ws = ring
            .mint_job_with_services(JOB_ID, "u", &creds, "", &svc, ttl, &sc)
            .unwrap();
        assert_eq!(payload_json(&ws)["typ"], "broker-scoped");
        let pri = "33333333-3333-3333-3333-333333333333";
        let mut d = svc_desc(2);
        d.owner = Some(Uuid::parse_str(pri).unwrap());
        let uc = ring
            .mint_user_credentials("capability:crm", pri, &[d.clone()], "t-1", Duration::from_secs(60), &sc)
            .unwrap();
        assert_eq!(payload_json(&uc)["typ"], "broker-scoped");
        assert!(payload_json(&uc).get("jid").is_none());
        let uc = ring
            .mint_user_credentials("w", pri, &[d], "t-1", Duration::from_secs(60), &ScopeClaim::Unscoped)
            .unwrap();
        assert_eq!(payload_json(&uc)["typ"], "broker");
    }

    #[test]
    fn verify_requires_tsc_exactly_for_the_scoped_typ() {
        let ring = KeyRing::generate("k1");
        let ok = tsc_json(&["a.example.com"]);
        let sign = |v: serde_json::Value| ring.sign(&v).unwrap();
        assert!(ring.verify(&sign(base_claims("broker-scoped", Some(ok.clone())))).is_ok());
        assert!(ring.verify(&sign(base_claims("broker", None))).is_ok());
        // a plain broker token that carries tsc
        assert!(ring.verify(&sign(base_claims("broker", Some(ok.clone())))).is_err());
        // a scoped token without one
        assert!(ring.verify(&sign(base_claims("broker-scoped", None))).is_err());
        // a root that is not a uuid, a missing root
        let mut bad_root = ok.clone();
        bad_root["root"] = serde_json::json!("not-a-uuid");
        assert!(ring.verify(&sign(base_claims("broker-scoped", Some(bad_root)))).is_err());
        let mut no_root = ok.clone();
        no_root.as_object_mut().unwrap().remove("root");
        assert!(ring.verify(&sign(base_claims("broker-scoped", Some(no_root)))).is_err());
        // targets that fail parse: empty, unknown member, a bad host, none at all
        for bad in [
            serde_json::json!({"root": SCOPE_ROOT, "targets": []}),
            serde_json::json!({"root": SCOPE_ROOT, "targets": [{"host": "a.example.com", "bogus": 1}]}),
            serde_json::json!({"root": SCOPE_ROOT, "targets": [{"host": "a b"}]}),
            serde_json::json!({"root": SCOPE_ROOT}),
            serde_json::json!({"root": SCOPE_ROOT, "targets": [{"host": "a.example.com"}], "extra": 1}),
        ] {
            assert!(
                ring.verify(&sign(base_claims("broker-scoped", Some(bad.clone())))).is_err(),
                "{bad}"
            );
        }
        // a null tsc is not a scope
        let mut n = base_claims("broker-scoped", None);
        n["tsc"] = serde_json::Value::Null;
        assert!(ring.verify(&sign(n)).is_err());
    }

    #[test]
    fn an_old_verifier_refuses_the_scoped_typ() {
        let ring = KeyRing::generate("k1");
        let creds = [CredentialId("c".to_string())];
        let sc = scoped(&["api.example.com"]);
        let tok = ring
            .mint_job_with_services(JOB_ID, "u", &creds, "", &[], Duration::from_secs(60), &sc)
            .unwrap();
        let err = frozen_old_verify(&ring, &tok).unwrap_err().to_string();
        assert!(err.contains("broker-scoped") && err.contains("not a broker token"), "{err}");
        // the frozen verifier still accepts an unscoped token (control)
        let plain = ring
            .mint("w", "u", &creds, Duration::from_secs(60), &ScopeClaim::Unscoped)
            .unwrap();
        assert!(frozen_old_verify(&ring, &plain).is_ok());
        // and an old delegation verifier (exact typ) refuses the scoped delegation
        let mut c = turn_claims("capability:rag");
        c.scope = sc;
        let d = ring.mint_delegation(&c, Duration::from_secs(60)).unwrap();
        assert_eq!(payload_json(&d)["typ"], "delegation-scoped");
        assert_ne!(payload_json(&d)["typ"], TYP_DELEGATION);
    }

    #[test]
    fn verify_tunnel_refuses_a_tsc() {
        let ring = KeyRing::generate("k1");
        let ok = ring.sign(&base_claims("tunnel", None)).unwrap();
        assert!(ring.verify_tunnel(&ok).is_ok());
        let with = ring
            .sign(&base_claims("tunnel", Some(tsc_json(&["a.example.com"]))))
            .unwrap();
        assert!(ring.verify_tunnel(&with).is_err());
        // a scoped broker token is not a tunnel token either
        let sb = ring
            .sign(&base_claims("broker-scoped", Some(tsc_json(&["a.example.com"]))))
            .unwrap();
        assert!(ring.verify_tunnel(&sb).is_err());
    }

    #[test]
    fn mint_tunnel_cannot_carry_a_scope() {
        // `mint_tunnel` has no scope parameter (a compile-level fact); its token has no tsc and `verify` refuses it.
        let ring = KeyRing::generate("k1");
        let t = ring
            .mint_tunnel("w", "u", &[CredentialId("c".into())], Duration::from_secs(60))
            .unwrap();
        assert!(payload_json(&t).get("tsc").is_none());
        assert!(ring.verify(&t).is_err());
        assert!(ring.verify_tunnel(&t).unwrap().tsc.is_none());
    }

    #[test]
    fn delegation_scoped_needs_turn_or_task_mode() {
        let ring = KeyRing::generate("k1");
        let ttl = Duration::from_secs(60);
        let sc = scoped(&["api.example.com"]);
        // mint: turn and task are fine, service is refused
        let mut t = turn_claims("capability:rag");
        t.scope = sc.clone();
        assert!(ring.mint_delegation(&t, ttl).is_ok());
        let mut k = task_claims();
        k.scope = sc.clone();
        assert!(ring.mint_delegation(&k, ttl).is_ok());
        let mut s = service_claims();
        s.scope = sc.clone();
        let err = ring.mint_delegation(&s, ttl).unwrap_err().to_string();
        assert!(err.contains("turn or task mode"), "{err}");
        assert!(ring.mint_delegation(&service_claims(), ttl).is_ok());
        // verify: forge each combination
        let wire = |typ: &str, mode: &str, tsc: Option<serde_json::Value>| {
            let mut v = serde_json::json!({
                "typ": typ, "aud": GATEWAY_AUDIENCE, "sub": "11111111-1111-1111-1111-111111111111",
                "via": "capability:rag", "mode": mode, "depth": 1, "exp": far_future(),
            });
            match mode {
                "turn" => {
                    v["turn_id"] = "t-1".into();
                    v["channel_instance"] = "chan-1".into();
                    v["conversation_ref"] = "conv-1".into();
                    v["cid"] = DelegationClaims::test_turn_cid().into();
                }
                "service" => v["epoch"] = 3.into(),
                _ => {
                    v["task_id"] = "22222222-2222-2222-2222-222222222222".into();
                    v["channel_instance"] = "chan-1".into();
                    v["conversation_ref"] = "conv-1".into();
                    v["epoch"] = 0.into();
                }
            }
            if let Some(t) = tsc {
                v["tsc"] = t;
            }
            ring.sign(&v).unwrap()
        };
        let ok = tsc_json(&["api.example.com"]);
        assert!(ring.verify_delegation(&wire("delegation-scoped", "turn", Some(ok.clone()))).is_ok());
        assert!(ring.verify_delegation(&wire("delegation-scoped", "task", Some(ok.clone()))).is_ok());
        assert!(ring.verify_delegation(&wire("delegation", "service", None)).is_ok());
        assert!(ring.verify_delegation(&wire("delegation-scoped", "service", Some(ok.clone()))).is_err());
        assert!(ring.verify_delegation(&wire("delegation", "turn", Some(ok.clone()))).is_err());
        assert!(ring.verify_delegation(&wire("delegation-scoped", "turn", None)).is_err());
        let mut bad_root = ok.clone();
        bad_root["root"] = "nope".into();
        assert!(ring.verify_delegation(&wire("delegation-scoped", "turn", Some(bad_root))).is_err());
        let mut bad_targets = ok;
        bad_targets["targets"] = serde_json::json!([]);
        assert!(ring.verify_delegation(&wire("delegation-scoped", "turn", Some(bad_targets))).is_err());
    }

    #[test]
    fn scoped_delegation_round_trips_its_claim() {
        let ring = KeyRing::generate("k1");
        let sc = scoped(&["api.example.com", "*.corp.example.net"]);
        let mut c = turn_claims("capability:rag");
        c.scope = sc.clone();
        let tok = ring.mint_delegation(&c, Duration::from_secs(60)).unwrap();
        let (back, _) = ring.verify_delegation_with_exp(&tok).unwrap();
        assert_eq!(back, c);
        assert_eq!(back.scope, sc);
        let plain = ring
            .mint_delegation(&turn_claims("capability:rag"), Duration::from_secs(60))
            .unwrap();
        assert_eq!(ring.verify_delegation(&plain).unwrap().scope, ScopeClaim::Unscoped);
        assert!(payload_json(&plain).get("tsc").is_none());
    }

    #[test]
    fn a_scope_in_a_token_is_the_canonical_form_not_the_stored_text() {
        // A scope built from a messy document is signed in canonical form (sorted, explicit default ports).
        let messy = serde_json::json!({"targets": [{"host": "B.Example.com."}, {"host": "a.example.com", "ports": [443, 80, 80]}]});
        let scope = TargetScope::parse(&messy).unwrap();
        let ring = KeyRing::generate("k1");
        let sc = ScopeClaim::Scoped {
            root: Uuid::parse_str(SCOPE_ROOT).unwrap(),
            scope: std::sync::Arc::new(scope.clone()),
        };
        let tok = ring
            .mint_job_with_services(JOB_ID, "u", &[CredentialId("c".into())], "", &[], Duration::from_secs(60), &sc)
            .unwrap();
        let p = payload_json(&tok);
        let mut want = scope.canonical_json();
        want["root"] = SCOPE_ROOT.into();
        assert_eq!(p["tsc"], want);
        assert_ne!(p["tsc"]["targets"], messy["targets"]);
        // and a token that carries a non-canonical scope verifies into the canonical value
        let mut raw = base_claims("broker-scoped", Some(serde_json::json!({"root": SCOPE_ROOT, "targets": messy["targets"]})));
        raw["exp"] = far_future().into();
        let back = ring.verify(&ring.sign(&raw).unwrap()).unwrap();
        assert_eq!(serde_json::to_value(back.tsc.unwrap().scope).unwrap(), scope.canonical_json());
    }

    #[test]
    fn the_scoped_size_check_is_inclusive_at_the_limit() {
        assert!(check_scoped_len(&"x".repeat(SCOPED_TOKEN_MAX_BYTES), SCOPED_TOKEN_MAX_BYTES).is_ok());
        let err = check_scoped_len(&"x".repeat(SCOPED_TOKEN_MAX_BYTES + 1), SCOPED_TOKEN_MAX_BYTES)
            .unwrap_err()
            .to_string();
        assert!(err.contains("scoped token too large"), "{err}");
        let typed = check_scoped_len(&"x".repeat(SCOPED_TOKEN_MAX_BYTES + 1), SCOPED_TOKEN_MAX_BYTES).unwrap_err();
        assert_eq!(
            typed.downcast_ref::<ScopedTokenTooLarge>(),
            Some(&ScopedTokenTooLarge { len: SCOPED_TOKEN_MAX_BYTES + 1, max: SCOPED_TOKEN_MAX_BYTES })
        );
        assert_eq!(SCOPED_TOKEN_MAX_BYTES, 16 * 1024);
    }

    /// The scope document that fills the 2 KiB ceiling as far as a few short targets can.
    fn big_scope() -> ScopeClaim {
        let targets: Vec<_> = (0..16)
            .map(|i| serde_json::json!({"host": format!("{}{i}.example.com", "h".repeat(50))}))
            .collect();
        let scope = TargetScope::parse(&serde_json::json!({ "targets": targets })).unwrap();
        assert!(scope.canonical_string().len() > 1000);
        ScopeClaim::Scoped {
            root: Uuid::parse_str(SCOPE_ROOT).unwrap(),
            scope: std::sync::Arc::new(scope),
        }
    }

    #[test]
    fn scoped_token_over_16_kib_is_refused_at_mint() {
        let ring = KeyRing::generate("k1");
        let sc = big_scope();
        let mint = |pad: usize, scope: &ScopeClaim| {
            let svc: Vec<SvcDescriptor> = (1..=16u128)
                .map(|n| {
                    let mut d = svc_desc(n);
                    d.host = format!("{}.example.com", "d".repeat(pad));
                    d
                })
                .collect();
            ring.mint_job_with_services(JOB_ID, "u", &[], "", &svc, Duration::from_secs(60), scope)
        };
        // find the largest pad that still mints; the next one is refused with the named error
        let mut pad = 0;
        while mint(pad + 1, &sc).is_ok() {
            pad += 1;
            assert!(pad < 2000, "the ceiling was never reached");
        }
        let last = mint(pad, &sc).unwrap();
        assert!(last.len() <= SCOPED_TOKEN_MAX_BYTES && last.len() + 400 > SCOPED_TOKEN_MAX_BYTES);
        let err = mint(pad + 1, &sc).unwrap_err().to_string();
        assert!(err.contains("scoped token too large"), "{err}");
        // the same size unscoped is not limited by the scoped ceiling
        assert!(mint(pad + 1, &ScopeClaim::Unscoped).is_ok());

        // a delegation: the `via` string carries the padding
        let dmint = |pad: usize, scope: &ScopeClaim| {
            let mut c = turn_claims(&format!("capability:{}", "v".repeat(pad)));
            c.scope = scope.clone();
            ring.mint_delegation(&c, Duration::from_secs(60))
        };
        let mut pad = 0;
        while dmint(pad + 100, &sc).is_ok() {
            pad += 100;
            assert!(pad < 40_000);
        }
        while dmint(pad + 1, &sc).is_ok() {
            pad += 1;
        }
        assert!(dmint(pad, &sc).unwrap().len() <= SCOPED_TOKEN_MAX_BYTES);
        let err = dmint(pad + 1, &sc).unwrap_err().to_string();
        assert!(err.contains("scoped token too large"), "{err}");
        assert!(dmint(pad + 1, &ScopeClaim::Unscoped).is_ok());
    }

    // ---- Job tokens: `jid`, the token types and the verify matrix (docs/specs/2026-12-25-v2-token-binding.md 4.8) ----

    const USER: &str = "33333333-3333-3333-3333-333333333333";

    fn job_id() -> String {
        JOB_ID.to_string()
    }

    /// The claims of a Job token of `typ`: `workload` and `jid` are the Job id, `tsc` present for the scoped type.
    fn job_claims(typ: &str) -> serde_json::Value {
        let mut v = base_claims(typ, None);
        v["workload"] = job_id().into();
        v["jid"] = job_id().into();
        if typ == "broker-scoped" {
            v["tsc"] = tsc_json(&["a.example.com"]);
        }
        v
    }

    /// The claims of the per-call user-credential token of a scoped capability call (shape ii).
    fn user_credential_claims() -> serde_json::Value {
        let mut d = svc_desc(1);
        d.owner = Some(Uuid::parse_str(USER).unwrap());
        let exp = sdk_expiry_secs(Duration::from_secs(60)).unwrap();
        serde_json::json!({
            "sub": USER, "workload": "capability:crm", "creds": [], "exp": exp, "typ": "broker-scoped",
            "pri": USER, "svc": [d], "svc_exp": exp, "tid": "turn-1", "tsc": tsc_json(&["a.example.com"]),
        })
    }

    fn with(mut v: serde_json::Value, key: &str, val: serde_json::Value) -> serde_json::Value {
        v[key] = val;
        v
    }

    fn without(mut v: serde_json::Value, key: &str) -> serde_json::Value {
        v.as_object_mut().unwrap().remove(key);
        v
    }

    #[test]
    fn typ_matrix_table() {
        let ring = KeyRing::generate("k1");
        let ok = |v: &serde_json::Value| ring.verify(&ring.sign(v).unwrap()).is_ok();
        let tsc = tsc_json(&["a.example.com"]);
        let uuid_workload = with(base_claims("broker", None), "workload", job_id().into());
        // (name, claims, accepted by `verify`)
        let rows: Vec<(&str, serde_json::Value, bool)> = vec![
            ("broker plain", base_claims("broker", None), true),
            ("broker uuid workload (legacy)", uuid_workload.clone(), true),
            ("broker with jid", with(uuid_workload.clone(), "jid", job_id().into()), false),
            ("broker with tsc", base_claims("broker", Some(tsc.clone())), false),
            ("broker-job", job_claims("broker-job"), true),
            ("broker-job without jid", without(job_claims("broker-job"), "jid"), false),
            ("broker-job with tsc", with(job_claims("broker-job"), "tsc", tsc.clone()), false),
            ("broker-job jid differs", with(job_claims("broker-job"), "jid", Uuid::from_u128(9).to_string().into()), false),
            ("broker-scoped job", job_claims("broker-scoped"), true),
            ("broker-scoped job without jid", without(job_claims("broker-scoped"), "jid"), false),
            ("broker-scoped without tsc", without(job_claims("broker-scoped"), "tsc"), false),
            ("broker-scoped user credential", user_credential_claims(), true),
            ("tunnel", base_claims("tunnel", None), false),
            ("tunnel with jid", with(base_claims("tunnel", None), "jid", job_id().into()), false),
            ("identity", base_claims("identity", None), false),
            ("delegation", base_claims("delegation", None), false),
            ("delegation-scoped", base_claims("delegation-scoped", None), false),
            ("egress-report", base_claims("egress-report", None), false),
            ("secret-admin", base_claims("secret-admin", None), false),
            ("broker-job-query", base_claims("broker-job-query", None), false),
            ("upper-case typ", base_claims("Broker", None), false),
            ("empty typ", base_claims("", None), false),
        ];
        for (name, claims, accepted) in &rows {
            assert_eq!(ok(claims), *accepted, "verify: {name}");
        }
        // the tunnel verifier accepts exactly the tunnel rows without a jid
        let tunnel_ok = |v: &serde_json::Value| ring.verify_tunnel(&ring.sign(v).unwrap()).is_ok();
        for (name, claims, _) in &rows {
            let want = *name == "tunnel";
            assert_eq!(tunnel_ok(claims), want, "verify_tunnel: {name}");
        }
    }

    #[test]
    fn broker_job_without_jid_is_refused() {
        let ring = KeyRing::generate("k1");
        let t = ring.sign(&without(job_claims("broker-job"), "jid")).unwrap();
        let err = ring.verify(&t).unwrap_err().to_string();
        assert!(err.contains("canonical uuid"), "{err}");
        let t = ring.sign(&with(job_claims("broker-job"), "jid", "".into())).unwrap();
        assert!(ring.verify(&t).is_err());
    }

    #[test]
    fn jid_must_be_a_uuid_equal_to_workload() {
        let ring = KeyRing::generate("k1");
        let id = job_id();
        let upper = id.to_uppercase();
        let braced = format!("{{{id}}}");
        let simple = id.replace('-', "");
        let urn = format!("urn:uuid:{id}");
        let short = id[..35].to_string();
        let long = format!("{id}0");
        for typ in ["broker-job", "broker-scoped"] {
            for bad in [&upper, &braced, &simple, &urn, &short, &long] {
                // both the claim and the workload spell it the same way: still not canonical
                let mut v = job_claims(typ);
                v["jid"] = bad.as_str().into();
                v["workload"] = bad.as_str().into();
                assert!(ring.verify(&ring.sign(&v).unwrap()).is_err(), "{typ}: {bad}");
            }
            // canonical, but not the workload
            let v = with(job_claims(typ), "workload", "w".into());
            assert!(ring.verify(&ring.sign(&v).unwrap()).is_err(), "{typ}: jid != workload");
            let v = with(job_claims(typ), "workload", Uuid::from_u128(9).to_string().into());
            assert!(ring.verify(&ring.sign(&v).unwrap()).is_err(), "{typ}: jid != other uuid");
            assert!(ring.verify(&ring.sign(&job_claims(typ)).unwrap()).is_ok(), "{typ}: control");
        }
    }

    #[test]
    fn broker_with_jid_is_refused() {
        let ring = KeyRing::generate("k1");
        let v = with(base_claims("broker", None), "jid", job_id().into());
        let err = ring.verify(&ring.sign(&v).unwrap()).unwrap_err().to_string();
        assert!(err.contains("must not carry a job id"), "{err}");
    }

    #[test]
    fn broker_scoped_shape_table() {
        let ring = KeyRing::generate("k1");
        let ok = |v: &serde_json::Value| ring.verify(&ring.sign(v).unwrap()).is_ok();
        assert!(ok(&job_claims("broker-scoped")), "job shape");
        assert!(ok(&user_credential_claims()), "user-credential shape");
        let uc = user_credential_claims;
        let now_plus = |s: u64| sdk_expiry_secs(Duration::from_secs(s)).unwrap();
        let mut late = uc();
        late["exp"] = now_plus(150).into();
        late["svc_exp"] = now_plus(150).into();
        let mut edge = uc();
        edge["exp"] = now_plus(120).into();
        edge["svc_exp"] = now_plus(120).into();
        assert!(ok(&edge), "120 s is the ceiling");
        let refused: Vec<(&str, serde_json::Value)> = vec![
            ("with a jid", with(uc(), "jid", job_id().into())),
            ("with creds", with(uc(), "creds", serde_json::json!(["c"]))),
            ("exp 150 s ahead", late),
            ("workload not a capability", with(uc(), "workload", "w".into())),
            ("pri differs from sub", with(uc(), "pri", Uuid::from_u128(5).to_string().into())),
            ("no pri", without(uc(), "pri")),
            ("empty tid", with(uc(), "tid", "".into())),
            ("no tid", without(uc(), "tid")),
            ("no svc", without(without(uc(), "svc"), "svc_exp")),
            ("job shape without jid", without(job_claims("broker-scoped"), "jid")),
        ];
        for (name, claims) in &refused {
            assert!(!ok(claims), "{name}");
        }
    }

    #[test]
    fn tunnel_token_with_jid_is_refused() {
        let ring = KeyRing::generate("k1");
        let creds = [CredentialId("c".into())];
        let minted = ring.mint_tunnel("w", "u", &creds, Duration::from_secs(60)).unwrap();
        assert!(ring.verify_tunnel(&minted).is_ok(), "control");
        let v = with(base_claims("tunnel", None), "jid", job_id().into());
        let err = ring.verify_tunnel(&ring.sign(&v).unwrap()).unwrap_err().to_string();
        assert!(err.contains("must not carry a job id"), "{err}");
    }

    #[test]
    fn tokens_without_jid_stay_byte_identical() {
        // The claims of a broker token and of a tunnel token, serialised: no `jid` member, no other change.
        let claims = |typ: &str| Claims {
            sub: "u".into(),
            workload: "w".into(),
            creds: vec!["c".into()],
            exp: 1_900_000_000,
            typ: typ.into(),
            pri: String::new(),
            svc: Vec::new(),
            svc_exp: 0,
            tid: String::new(),
            tsc: None,
            jid: String::new(),
        };
        assert_eq!(
            serde_json::to_string(&claims("broker")).unwrap(),
            r#"{"sub":"u","workload":"w","creds":["c"],"exp":1900000000,"typ":"broker"}"#
        );
        assert_eq!(
            serde_json::to_string(&claims("tunnel")).unwrap(),
            r#"{"sub":"u","workload":"w","creds":["c"],"exp":1900000000,"typ":"tunnel"}"#
        );
        // and the mints write exactly those members
        let ring = KeyRing::generate("k1");
        let creds = [CredentialId("c".into())];
        let ttl = Duration::from_secs(60);
        let broker = ring.mint("w", "u", &creds, ttl, &ScopeClaim::Unscoped).unwrap();
        let tunnel = ring.mint_tunnel("w", "u", &creds, ttl).unwrap();
        for (tok, typ) in [(broker, "broker"), (tunnel, "tunnel")] {
            let p = payload_json(&tok);
            let mut keys: Vec<_> = p.as_object().unwrap().keys().cloned().collect();
            keys.sort();
            assert_eq!(keys, ["creds", "exp", "sub", "typ", "workload"], "{typ}");
        }
    }

    #[test]
    fn scoped_token_with_jid_stays_within_the_16_kib_ceiling() {
        let ring = KeyRing::generate("k1");
        let sc = big_scope();
        let mint = |pad: usize| {
            let svc: Vec<SvcDescriptor> = (1..=16u128)
                .map(|n| {
                    let mut d = svc_desc(n);
                    d.host = format!("{}.example.com", "d".repeat(pad));
                    d
                })
                .collect();
            ring.mint_job_with_services(JOB_ID, "u", &[], "", &svc, Duration::from_secs(60), &sc)
        };
        let mut pad = 0;
        while mint(pad + 1).is_ok() {
            pad += 1;
            assert!(pad < 2000, "the ceiling was never reached");
        }
        let last = mint(pad).unwrap();
        assert!(last.len() <= SCOPED_TOKEN_MAX_BYTES);
        assert_eq!(payload_json(&last)["jid"], job_id());
        assert!(ring.verify(&last).is_ok());
        let err = mint(pad + 1).unwrap_err().to_string();
        assert!(err.contains("scoped token too large"), "{err}");
    }

    #[test]
    fn broker_job_query_token_roundtrip_and_refusals() {
        let ring = KeyRing::generate("k1");
        let vr = ring.verifying_only();
        let token = ring.mint_job_query(JOB_ID).unwrap();
        let c = vr.verify_broker_job_query(&token).expect("positive control");
        assert_eq!((c.typ.as_str(), c.aud.as_str()), ("broker-job-query", "coordinator"));
        assert_eq!(c.jid, job_id());
        assert_eq!(c.exp - c.iat, BROKER_JOB_QUERY_TTL_SECS);
        assert!(!c.jti.is_empty());
        // no other verifier accepts it
        assert!(ring.verify(&token).is_err(), "broker verifier");
        assert!(ring.verify_tunnel(&token).is_err(), "tunnel verifier");
        assert!(ring.verify_delegation(&token).is_err(), "delegation verifier");
        assert!(vr.verify_secret_admin(&token).is_err(), "secret-admin verifier");
        assert!(vr.verify_egress_report(&token).is_err(), "egress-report verifier");
        assert!(vr.verify_identity(&token, "coordinator").is_err(), "identity verifier");
        // and it accepts nothing else
        assert!(vr.verify_broker_job_query(&ring.mint_egress_report().unwrap()).is_err());
        let iat = sdk_expiry_secs(Duration::ZERO).unwrap();
        let sign = |typ: &str, aud: &str, jid: &str, jti: &str, life: i64| {
            ring.sign(&BrokerJobQueryClaims {
                typ: typ.into(),
                aud: aud.into(),
                jid: jid.into(),
                jti: jti.into(),
                iat,
                exp: iat + life,
            })
            .unwrap()
        };
        let id = job_id();
        assert!(vr.verify_broker_job_query(&sign("broker-job-query", "coordinator", &id, "j", 30)).is_ok());
        let refused = [
            ("wrong typ", sign("egress-report", "coordinator", &id, "j", 30)),
            ("wrong aud", sign("broker-job-query", "kubeclaw-gateway", &id, "j", 30)),
            ("lifetime 0", sign("broker-job-query", "coordinator", &id, "j", 0)),
            ("lifetime 31", sign("broker-job-query", "coordinator", &id, "j", 31)),
            ("empty jti", sign("broker-job-query", "coordinator", &id, "", 30)),
            ("65-byte jti", sign("broker-job-query", "coordinator", &id, &"j".repeat(65), 30)),
            ("upper-case jid", sign("broker-job-query", "coordinator", &id.to_uppercase(), "j", 30)),
            ("jid not a uuid", sign("broker-job-query", "coordinator", "job", "j", 30)),
            (
                "future iat widens the window",
                ring.sign(&BrokerJobQueryClaims {
                    typ: "broker-job-query".into(),
                    aud: "coordinator".into(),
                    jid: id.clone(),
                    jti: "j".into(),
                    iat: iat + 100,
                    exp: iat + 130,
                })
                .unwrap(),
            ),
        ];
        for (name, t) in &refused {
            assert!(vr.verify_broker_job_query(t).is_err(), "{name}");
        }
        assert!(vr.verify_broker_job_query(&sign("broker-job-query", "coordinator", &id, &"j".repeat(64), 30)).is_ok());
    }

    #[test]
    fn scoped_scope_never_yields_broker_job() {
        let ring = KeyRing::generate("k1");
        let sc = scoped(&["a.example.com"]);
        let tok = ring
            .mint_job_with_services(JOB_ID, "u", &[], "", &[], Duration::from_secs(60), &sc)
            .unwrap();
        assert_eq!(payload_json(&tok)["typ"], "broker-scoped");
        let plain = ring
            .mint_job_with_services(JOB_ID, "u", &[], "", &[], Duration::from_secs(60), &ScopeClaim::Unscoped)
            .unwrap();
        assert_eq!(payload_json(&plain)["typ"], "broker-job");
        assert!(payload_json(&plain).get("tsc").is_none());
    }

    #[test]
    fn mint_refuses_a_scope_outside_the_job_and_user_credential_mints() {
        let ring = KeyRing::generate("k1");
        let sc = scoped(&["a.example.com"]);
        let creds = [CredentialId("c".into())];
        let ttl = Duration::from_secs(60);
        assert!(ring.mint("w", "u", &creds, ttl, &sc).is_err());
        assert!(ring.mint_until("w", "u", &creds, far_future(), &sc).is_err());
        assert!(ring.mint_with_services_until("w", "u", &creds, "", &[], far_future(), &sc).is_err());
        // the unscoped forms still work, as plain broker tokens
        assert_eq!(payload_json(&ring.mint("w", "u", &creds, ttl, &ScopeClaim::Unscoped).unwrap())["typ"], "broker");
        assert_eq!(
            payload_json(&ring.mint_until("w", "u", &creds, far_future(), &ScopeClaim::Unscoped).unwrap())["typ"],
            "broker"
        );
        // a scoped user-credential token is only for a capability call
        let mut d = svc_desc(2);
        d.owner = Some(Uuid::parse_str(USER).unwrap());
        assert!(ring.mint_user_credentials("w", USER, &[d.clone()], "t", ttl, &sc).is_err());
        let t = ring.mint_user_credentials("capability:crm", USER, &[d], "t", ttl, &sc).unwrap();
        assert!(ring.verify(&t).is_ok());
    }

    #[test]
    fn job_kind_table() {
        let ring = KeyRing::generate("k1");
        let kind = |v: &serde_json::Value| ring.verify(&ring.sign(v).unwrap()).unwrap().job_kind();
        assert_eq!(kind(&job_claims("broker-job")), JobTokenKind::Unscoped);
        assert_eq!(kind(&job_claims("broker-scoped")), JobTokenKind::Scoped);
        assert_eq!(kind(&user_credential_claims()), JobTokenKind::NotJob);
        assert_eq!(kind(&base_claims("broker", None)), JobTokenKind::NotJob);
        let legacy = with(base_claims("broker", None), "workload", job_id().into());
        assert_eq!(kind(&legacy), JobTokenKind::Legacy);
        let capability = with(base_claims("broker", None), "workload", "capability:x".into());
        assert_eq!(kind(&capability), JobTokenKind::NotJob);
        // a tunnel token is never a Job token, whatever its workload
        let tunnel = ring
            .verify_tunnel(&ring.sign(&with(base_claims("tunnel", None), "workload", job_id().into())).unwrap())
            .unwrap();
        assert_eq!(tunnel.job_kind(), JobTokenKind::NotJob);
    }

    // ---- file retrieval tokens (`export-read`) ----

    const EXPORT_SUB: Uuid = Uuid::from_u128(0x5e5e_0000_0000_4000_8000_0000_0000_0001);
    const EXPORT_TASK: Uuid = Uuid::from_u128(0x7a5c_0000_0000_4000_8000_0000_0000_0002);
    const EXPORT_TTL: Duration = Duration::from_secs(30 * 86_400 + 259_200);

    fn export_now() -> i64 {
        sdk_expiry_secs(Duration::ZERO).unwrap()
    }

    /// An `export-read` wire claim set signed as-is (no mint-side checks), so one claim at a time can be wrong.
    fn signed_export(ring: &KeyRing, patch: impl FnOnce(&mut serde_json::Value)) -> String {
        let iat = export_now();
        let mut v = serde_json::json!({
            "typ": TYP_EXPORT_READ,
            "aud": EXPORT_AUDIENCE,
            "sub": EXPORT_SUB.to_string(),
            "cap": "echo",
            "anchor": {"task": EXPORT_TASK.to_string()},
            "epoch": 2,
            "iat": iat,
            "exp": iat + 3600,
            "jti": Uuid::new_v4().to_string(),
        });
        patch(&mut v);
        ring.sign(&v).unwrap()
    }

    #[test]
    fn export_read_round_trips() {
        let ring = KeyRing::generate("k1");
        for anchor in [ExportAnchorClaim::Task(EXPORT_TASK), ExportAnchorClaim::Run(EXPORT_TASK)] {
            let token = ring.mint_export_read(EXPORT_SUB, "echo", anchor.clone(), 4, EXPORT_TTL).unwrap();
            let c = ring.verify_export_read(&token).unwrap();
            assert_eq!(
                (c.typ.as_str(), c.aud.as_str(), c.sub.clone(), c.cap.as_str(), c.anchor.clone(), c.epoch),
                (TYP_EXPORT_READ, EXPORT_AUDIENCE, EXPORT_SUB.to_string(), "echo", anchor, 4)
            );
            assert_eq!(c.exp - c.iat, i64::try_from(EXPORT_TTL.as_secs()).unwrap());
            assert!(!c.jti.is_empty());
        }
        // The anchor's wire form is `{"task": uuid}` / `{"run": uuid}`.
        let token = ring.mint_export_read(EXPORT_SUB, "echo", ExportAnchorClaim::Run(EXPORT_TASK), 0, EXPORT_TTL).unwrap();
        assert_eq!(payload_of(&token)["anchor"], serde_json::json!({"run": EXPORT_TASK.to_string()}));
        assert_eq!(payload_of(&token)["typ"], "export-read");
        assert_eq!(payload_of(&token)["aud"], "kubeclaw-export");
        // Each mint is a distinct token.
        let a = ring.mint_export_read(EXPORT_SUB, "echo", ExportAnchorClaim::Task(EXPORT_TASK), 0, EXPORT_TTL).unwrap();
        let b = ring.mint_export_read(EXPORT_SUB, "echo", ExportAnchorClaim::Task(EXPORT_TASK), 0, EXPORT_TTL).unwrap();
        assert_ne!(payload_of(&a)["jti"], payload_of(&b)["jti"]);
        // A retired key still verifies what it signed: key rotation is not revocation.
        let mut rotated = ring.clone();
        rotated.rotate("k2");
        assert!(rotated.verify_export_read(&a).is_ok());
        // The mint refuses what the verifier would refuse.
        assert!(ring.mint_export_read(EXPORT_SUB, "", ExportAnchorClaim::Task(EXPORT_TASK), 0, EXPORT_TTL).is_err());
        assert!(ring.mint_export_read(EXPORT_SUB, "echo", ExportAnchorClaim::Task(EXPORT_TASK), -1, EXPORT_TTL).is_err());
        assert!(ring.mint_export_read(EXPORT_SUB, "echo", ExportAnchorClaim::Task(EXPORT_TASK), 0, Duration::ZERO).is_err());
        let over = Duration::from_secs(u64::try_from(EXPORT_READ_MAX_LIFETIME_SECS).unwrap() + 1);
        assert!(ring.mint_export_read(EXPORT_SUB, "echo", ExportAnchorClaim::Task(EXPORT_TASK), 0, over).is_err());
        let max = Duration::from_secs(u64::try_from(EXPORT_READ_MAX_LIFETIME_SECS).unwrap());
        let longest = ring.mint_export_read(EXPORT_SUB, "echo", ExportAnchorClaim::Task(EXPORT_TASK), 0, max).unwrap();
        assert!(ring.verify_export_read(&longest).is_ok(), "the longest allowed lifetime verifies");
    }

    #[test]
    fn a_delegation_never_verifies_as_export_read_and_the_reverse() {
        let ring = KeyRing::generate("k1");
        let export = ring.mint_export_read(EXPORT_SUB, "rag", ExportAnchorClaim::Task(EXPORT_TASK), 3, EXPORT_TTL).unwrap();
        // An export-read token is refused by every other verifier of the ring.
        assert!(ring.verify_delegation(&export).is_err(), "gateway, task and service delegations");
        assert!(ring.verify(&export).is_err(), "broker tokens");
        assert!(ring.verify_tunnel(&export).is_err(), "tunnel tokens");
        let verifying = ring.verifying_only();
        for aud in [GATEWAY_AUDIENCE, EXPORT_AUDIENCE, "capability:rag"] {
            assert!(verifying.verify_identity(&export, aud).is_err(), "identity tokens ({aud})");
        }
        assert!(verifying.verify_secret_admin(&export).is_err());
        assert!(verifying.verify_egress_report(&export).is_err());
        assert!(verifying.verify_broker_job_query(&export).is_err());
        // No delegation of any mode verifies as an export-read token.
        let mut task = service_claims();
        task.mode = DelegationMode::Task;
        task.task_id = Some(EXPORT_TASK.to_string());
        task.channel_instance = Some("chan-1".into());
        task.conversation_ref = Some("conv-1".into());
        for c in [turn_claims("capability:rag"), service_claims(), task] {
            let token = ring.mint_delegation(&c, Duration::from_secs(600)).unwrap();
            assert!(ring.verify_delegation(&token).is_ok(), "positive control: {:?}", c.mode);
            assert!(ring.verify_export_read(&token).is_err(), "{:?}", c.mode);
        }
        // Nor does a broker, tunnel or identity token.
        let creds = [CredentialId("x".into())];
        assert!(ring.verify_export_read(&ring.mint("w", "u", &creds, Duration::from_secs(60), &ScopeClaim::Unscoped).unwrap()).is_err());
        assert!(ring.verify_export_read(&ring.mint_tunnel("w", "u", &creds, Duration::from_secs(60)).unwrap()).is_err());
        assert!(ring.verify_export_read(&ring.mint_egress_report().unwrap()).is_err());
        // An export-read body with the delegation's audience, or a delegation `typ` with the export audience, is refused by both.
        let gw_aud = signed_export(&ring, |v| v["aud"] = GATEWAY_AUDIENCE.into());
        assert!(ring.verify_export_read(&gw_aud).is_err());
        assert!(ring.verify_delegation(&gw_aud).is_err());
        let deleg_typ = signed_export(&ring, |v| v["typ"] = TYP_DELEGATION.into());
        assert!(ring.verify_export_read(&deleg_typ).is_err());
        assert!(ring.verify_delegation(&deleg_typ).is_err());
    }

    #[test]
    fn expired_and_overlong_and_wrong_typ_are_refused() {
        let ring = KeyRing::generate("k1");
        assert!(ring.verify_export_read(&signed_export(&ring, |_| {})).is_ok(), "positive control");
        let now = export_now();
        type Patch = Box<dyn Fn(&mut serde_json::Value)>;
        let cases: Vec<(&str, Patch)> = vec![
            ("expired", Box::new(move |v| { v["iat"] = (now - 7200).into(); v["exp"] = (now - 1).into(); })),
            ("overlong", Box::new(move |v| v["exp"] = (now + EXPORT_READ_MAX_LIFETIME_SECS + 1).into())),
            ("exp before iat", Box::new(move |v| { v["iat"] = (now + 10).into(); v["exp"] = (now + 5).into(); })),
            ("iat in the future", Box::new(move |v| { v["iat"] = (now + 86_400).into(); v["exp"] = (now + 90_000).into(); })),
            ("wrong typ", Box::new(|v| v["typ"] = "export".into())),
            ("broker typ", Box::new(|v| v["typ"] = TYP_BROKER.into())),
            ("wrong aud", Box::new(|v| v["aud"] = "kubeclaw-exports".into())),
            ("no aud", Box::new(|v| { v.as_object_mut().unwrap().remove("aud"); })),
            ("no exp", Box::new(|v| { v.as_object_mut().unwrap().remove("exp"); })),
            ("no iat", Box::new(|v| { v.as_object_mut().unwrap().remove("iat"); })),
            ("no jti", Box::new(|v| { v.as_object_mut().unwrap().remove("jti"); })),
            ("empty jti", Box::new(|v| v["jti"] = "".into())),
            ("long jti", Box::new(|v| v["jti"] = "j".repeat(65).into())),
            ("sub not a uuid", Box::new(|v| v["sub"] = "svc:echo".into())),
            ("upper-case sub", Box::new(|v| v["sub"] = EXPORT_SUB.to_string().to_uppercase().into())),
            ("empty cap", Box::new(|v| v["cap"] = "".into())),
            ("no cap", Box::new(|v| { v.as_object_mut().unwrap().remove("cap"); })),
            ("negative epoch", Box::new(|v| v["epoch"] = (-1).into())),
            ("no epoch", Box::new(|v| { v.as_object_mut().unwrap().remove("epoch"); })),
        ];
        for (what, patch) in cases {
            let token = signed_export(&ring, |v| patch(v));
            assert!(ring.verify_export_read(&token).is_err(), "{what}");
        }
        // Another ring's signature, and a tampered payload, are refused.
        let other = KeyRing::generate("k1");
        assert!(ring.verify_export_read(&signed_export(&other, |_| {})).is_err());
        let token = signed_export(&ring, |_| {});
        let mut parts: Vec<String> = token.split('.').map(str::to_string).collect();
        let mut payload = payload_of(&token);
        payload["cap"] = "other".into();
        parts[1] = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());
        assert!(ring.verify_export_read(&parts.join(".")).is_err());
    }

    #[test]
    fn the_anchor_claim_is_task_or_run_only() {
        let ring = KeyRing::generate("k1");
        let id = EXPORT_TASK.to_string();
        let ok = |anchor: serde_json::Value| ring.verify_export_read(&signed_export(&ring, |v| v["anchor"] = anchor)).map(|c| c.anchor);
        assert_eq!(ok(serde_json::json!({"task": id})).unwrap(), ExportAnchorClaim::Task(EXPORT_TASK));
        assert_eq!(ok(serde_json::json!({"run": id})).unwrap(), ExportAnchorClaim::Run(EXPORT_TASK));
        for bad in [
            serde_json::json!({"turn": "t-1"}),
            serde_json::json!({"turn": id}),
            serde_json::json!({"Task": id}),
            serde_json::json!({"task": id, "run": id}),
            serde_json::json!({"task": "not-a-uuid"}),
            serde_json::json!({}),
            serde_json::json!(id),
            serde_json::json!("task"),
            serde_json::Value::Null,
        ] {
            assert!(ok(bad.clone()).is_err(), "{bad}");
        }
        let missing = signed_export(&ring, |v| { v.as_object_mut().unwrap().remove("anchor"); });
        assert!(ring.verify_export_read(&missing).is_err());
    }

}
