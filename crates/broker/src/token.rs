//! Capability tokens: broker credential tokens (`KeyRing::mint`/`verify`),
//! capability identity tokens (`KeyRing::mint_identity`,
//! `VerifyingKeyRing::verify_identity`), and tunnel tokens
//! (`KeyRing::mint_tunnel`/`verify_tunnel`). The `typ` claim keeps all three
//! from being interchangeable even though all are signed by the same key.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ed25519_dalek::pkcs8::EncodePrivateKey;
use ed25519_dalek::SigningKey;
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::catalog::CredentialId;
use crate::secrets::{hex_lower, HostBinding};

/// Existing broker credential tokens get `typ: "broker"`.
/// Capability identity tokens get `typ: "identity"` plus `aud`.
/// Tunnel tokens get `typ: "tunnel"` — same `Claims` shape as a broker
/// token, minted only via the coordinator's admin surface (never offline).
pub const TYP_BROKER: &str = "broker";
pub const TYP_IDENTITY: &str = "identity";

/// G6c: the reserved identity subject and purpose of the coordinator's capability health probes (spec section 8). The
/// subject is deliberately NOT a UUID, so no `PrincipalId` can equal it and the workload gateway (which parses a delegation
/// `sub` with `Uuid::parse_str`) fails closed on it.
pub const PROBE_SUBJECT: &str = "kubeclaw-probe";
pub const PROBE_PURPOSE: &str = "probe";
/// Forgejo #99: the reserved identity subject and purpose of the coordinator's principal-lifecycle deliveries
/// (`kubeclaw/on_principal_*`). Like `PROBE_SUBJECT` the subject is deliberately NOT a UUID, so no `PrincipalId` can equal it.
pub const LIFECYCLE_SUBJECT: &str = "kubeclaw-lifecycle";
pub const LIFECYCLE_PURPOSE: &str = "lifecycle";
/// docs/specs/2026-10-28-v2-task-complete-hook.md 4.3: the purpose of the identity token of a `kubeclaw.on_task_complete` delivery.
/// Unlike the probe and lifecycle tokens its `sub` is the TASK's principal (a real UUID), its `conversation_ref` is empty (the
/// adapter-native conversation reference stays out of the token and the payload) and it carries the capability's declared claims.
/// `verify_identity` accepts any purpose, so a capability fences it itself (author guide 5o; conformance C18).
pub const TASK_EVENT_PURPOSE: &str = "task_event";
pub const TYP_TUNNEL: &str = "tunnel";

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
    /// treated as whichever type is convenient.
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
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

/// The most descriptors one broker token may carry (`mint_with_services` refuses more; `verify` rejects more).
pub const MAX_SVC_DESCRIPTORS: usize = 16;

/// The service descriptors in a broker token (`Claims::svc_exp`) stop being honoured at most this long after minting
/// (spec section 8, accepted risk 4: a disabled / deleted / rejected service or user stops working within 15 minutes).
/// The token itself (and its catalog credentials) may live longer.
pub const SERVICE_TOKEN_MAX_TTL: Duration = Duration::from_secs(15 * 60);

/// The lifetime of a per-call user-credential token (`KeyRing::mint_user_credentials`), and its hard ceiling: the token is a
/// pure bearer sent to a capability for ONE `tools/call`, so it must outlive the call by seconds, not minutes.
pub const USER_CREDENTIAL_TTL: Duration = Duration::from_secs(120);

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

/// A group membership as disclosed to a workload (spec §3.1, D5). `source` is
/// `"local"` or `"oidc:<issuer>"` (the `group_member.source` value).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct GroupClaim {
    pub name: String,
    pub source: String,
}

impl GroupClaim {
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
pub struct PrincipalClaims {
    pub channel_verified: Option<bool>,
    /// `verified` / `attested` / `unverified`; `None` outside a channel context.
    pub channel_trust: Option<String>,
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
#[derive(Debug, Clone, Serialize, Deserialize)]
struct IdentityTokenClaims {
    typ: String,
    aud: String,
    sub: String,
    channel_instance: String,
    conversation_ref: String,
    exp: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    channel_verified: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    channel_trust: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    username: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "double_option"
    )]
    email: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    groups: Option<Vec<GroupClaim>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    conversation_kind: Option<String>,
    /// G6c: `probe` on health-probe tokens, absent on every other identity token; older verifiers ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    purpose: Option<String>,
}

/// What a capability learns after successfully verifying an identity token:
/// exactly the pinned turn context it needs, plus whichever principal claims
/// its manifest declared and the channel's trust level allowed (spec §6),
/// nothing about tokens or keys. `#[non_exhaustive]`: construct only through
/// `verify_identity`; read fields freely.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct IdentityClaims {
    pub principal: String,
    pub channel_instance: String,
    pub conversation_ref: String,
    pub channel_verified: Option<bool>,
    pub channel_trust: Option<String>,
    pub username: Option<String>,
    /// `None` = not disclosed; `Some(None)` = declared, no email on record.
    pub email: Option<Option<String>>,
    pub groups: Option<Vec<GroupClaim>>,
    /// `"direct"` or `"group"`; `None` = the capability did not declare it.
    pub conversation_kind: Option<String>,
    /// `Some("probe")` for the coordinator's health probes.
    pub purpose: Option<String>,
}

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
    depth: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    epoch: Option<i32>,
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
}

fn nonempty(v: &Option<String>) -> bool {
    v.as_deref().is_some_and(|s| !s.is_empty())
}

/// Shape rules (spec §4.1; task mode: background-tasks spec §8), enforced at BOTH mint and verify. Three
/// modes: turn (turn_id), service (epoch) and task (task_id + the service epoch); each forbids the other modes' fields.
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
            if c.epoch.is_some() {
                anyhow::bail!("turn-mode delegation must not carry an epoch");
            }
            if c.task_id.is_some() {
                anyhow::bail!("turn-mode delegation must not carry a task_id");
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

/// Ed25519 signing/verification keys, addressed by `kid`. Every token
/// carries its signer's `kid` in the header; `verify` looks the key up by
/// that id rather than trying every known key, so an unknown kid is a
/// one-line rejection rather than N failed signature checks.
///
/// This struct — and its `to_json`/`from_json`/`load` form — is the only
/// place the broker's private signing key exists outside process memory.
/// The serialised form contains that private key **in the clear**: it is
/// written only to a Kubernetes Secret mounted at mode 0400, and the file
/// must never be logged. `load` refuses to read a file that is group- or
/// world-readable, which catches the most common way that mount goes wrong.
/// `Clone` (Task 10 M2a review fix): the coordinator loads one `KeyRing`
/// at startup and hands independent copies to `K8sJobRunner` and
/// `AnthropicProvider` alike (both mint their own tokens against it) --
/// needed the moment a second consumer of the same loaded ring showed up,
/// which nothing before Task 10 exercised. Cloning key material in memory
/// is fine; the sensitive operation this type already guards against is
/// writing it to disk or a wire, which `Clone` has no bearing on.
#[derive(Debug, Clone)]
pub struct KeyRing {
    active_kid: String,
    active_signing_key: SigningKey,
    verifying_keys: BTreeMap<String, [u8; 32]>,
}

/// The on-disk / on-wire form of a `KeyRing`. Kept as a private mirror
/// struct rather than deriving `Serialize`/`Deserialize` on `KeyRing`
/// itself, because the in-memory type is shaped for how keys are *used*
/// (a `SigningKey`, raw verifying-key bytes looked up by kid) while this
/// one is shaped for how they're *stored* (plain base64url text — no
/// binary blobs inside a Secret).
#[derive(Serialize, Deserialize)]
struct KeyRingFile {
    active_kid: String,
    /// base64url (no padding) of the 32-byte Ed25519 signing key seed.
    signing_key_seed: String,
    /// kid -> base64url (no padding) of the 32-byte Ed25519 public key.
    /// Every retired key lives here too, not just the active one — losing a
    /// retired key on restart would make `rotate` meaningless.
    verifying_keys: BTreeMap<String, String>,
}

/// The verify-only half of a `KeyRing`: every known public key, addressed by
/// `kid`, and nothing else — no `active_kid`, no `SigningKey`. This is what a
/// T2 capability actually receives (via `GET /keys`): enough to check "is
/// this really the broker speaking for this principal", never enough to mint
/// a token of its own. Serialises to the same `kid -> base64url public key`
/// shape `KeyRingFile` uses for its verifying half, so the two stay legible
/// side by side; unlike `KeyRingFile` there is no `signing_key_seed` field to
/// even accidentally leave empty — the type has no private-key-shaped slot at
/// all.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyingKeyRing {
    /// kid -> base64url (no padding) of the 32-byte Ed25519 public key.
    verifying_keys: BTreeMap<String, String>,
}

impl VerifyingKeyRing {
    /// The same keys as a standard JWK Set (RFC 7517 / RFC 8037): one `OKP`/`Ed25519` JWK per `kid`, in `kid`
    /// order, each `use: sig`, `alg: EdDSA`. `x` is the same base64url public key `/keys` publishes.
    pub fn to_jwks(&self) -> serde_json::Value {
        let keys: Vec<serde_json::Value> = self
            .verifying_keys
            .iter()
            .map(|(kid, x)| {
                serde_json::json!({
                    "kty": "OKP",
                    "crv": "Ed25519",
                    "kid": kid,
                    "x": x,
                    "use": "sig",
                    "alg": "EdDSA",
                })
            })
            .collect();
        serde_json::json!({ "keys": keys })
    }

    /// Verifies an identity token, fully fail-closed: unknown `kid`, bad
    /// signature, expiry, `typ != TYP_IDENTITY`, or an `aud` that isn't
    /// `expected_audience` are all `Err`, never an `IdentityClaims` built
    /// from a token that failed any one of those checks. Mirrors
    /// `KeyRing::verify`'s structure and error style deliberately.
    pub fn verify_identity(
        &self,
        token: &str,
        expected_audience: &str,
    ) -> anyhow::Result<IdentityClaims> {
        let header = jsonwebtoken::decode_header(token)?;
        let kid = header
            .kid
            .ok_or_else(|| anyhow::anyhow!("token has no kid header"))?;
        let x = self
            .verifying_keys
            .get(&kid)
            .ok_or_else(|| anyhow::anyhow!("unknown signing key id: {kid}"))?;

        // Already stored base64url-encoded (no padding) — exactly the form
        // `DecodingKey::from_ed_components` wants for its "x" parameter — so
        // no decode/re-encode round trip is needed here, unlike `verify`
        // which starts from raw bytes.
        let decoding_key = DecodingKey::from_ed_components(x)
            .map_err(|e| anyhow::anyhow!("verifying key for kid {kid} is invalid: {e}"))?;

        // Same reasoning as `KeyRing::verify`: no clock-skew leeway to grant.
        // `set_audience` turns on jsonwebtoken's own `aud` check (off by
        // default when no audience is configured) — this is the one check
        // in this function delegated to the library rather than done by
        // hand, since it's exactly the built-in "claims.aud must be a member
        // of this set" semantics we want.
        let mut validation = Validation::new(Algorithm::EdDSA);
        validation.leeway = 0;
        validation.set_audience(&[expected_audience]);

        let data = jsonwebtoken::decode::<IdentityTokenClaims>(token, &decoding_key, &validation)?;
        let claims = data.claims;

        if claims.typ != TYP_IDENTITY {
            anyhow::bail!("token typ '{}' is not an identity token", claims.typ);
        }

        Ok(IdentityClaims {
            principal: claims.sub,
            channel_instance: claims.channel_instance,
            conversation_ref: claims.conversation_ref,
            channel_verified: claims.channel_verified,
            channel_trust: claims.channel_trust,
            username: claims.username,
            email: claims.email,
            groups: claims.groups,
            conversation_kind: claims.conversation_kind,
            purpose: claims.purpose,
        })
    }
}

/// Generates a fresh Ed25519 keypair. Only the raw key material is kept:
/// `EncodingKey`/`DecodingKey` (the jsonwebtoken wrapper types) implement
/// neither `Serialize` nor `Deserialize`, so a `KeyRing` that stored them
/// directly could never survive a restart. `mint`, `verify` and `to_json`
/// each build the wrapper they need from this raw material on demand.
fn fresh_keypair() -> (SigningKey, [u8; 32]) {
    let signing_key = SigningKey::generate(&mut rand::rngs::OsRng);
    let verifying_key_bytes = signing_key.verifying_key().to_bytes();
    (signing_key, verifying_key_bytes)
}

impl KeyRing {
    /// Generates a fresh keypair as the sole, active key under `active_kid`.
    /// This is what tests use to build a self-contained ring of trust, and
    /// what an operator uses (via `kubeclaw-broker init-keyring`, Task 10)
    /// to create the file a running broker loads.
    pub fn generate(active_kid: &str) -> KeyRing {
        let (signing_key, verifying_key_bytes) = fresh_keypair();
        let mut verifying_keys = BTreeMap::new();
        verifying_keys.insert(active_kid.to_string(), verifying_key_bytes);
        KeyRing {
            active_kid: active_kid.to_string(),
            active_signing_key: signing_key,
            verifying_keys,
        }
    }

    /// Serializes this ring — active kid, active signing key, and every
    /// retired verification key — to JSON. The output contains a private
    /// key in the clear; treat it exactly like the secret material it is.
    pub fn to_json(&self) -> anyhow::Result<String> {
        let file = KeyRingFile {
            active_kid: self.active_kid.clone(),
            signing_key_seed: URL_SAFE_NO_PAD.encode(self.active_signing_key.to_bytes()),
            verifying_keys: self
                .verifying_keys
                .iter()
                .map(|(kid, bytes)| (kid.clone(), URL_SAFE_NO_PAD.encode(bytes)))
                .collect(),
        };
        Ok(serde_json::to_string_pretty(&file)?)
    }

    /// Reconstructs a ring from `to_json`'s output. Retired verification
    /// keys round-trip along with the active signing key — rotation is only
    /// meaningful if a token signed before a rotation still verifies after
    /// the process that rotated it has restarted.
    pub fn from_json(s: &str) -> anyhow::Result<KeyRing> {
        let file: KeyRingFile = serde_json::from_str(s)?;
        let seed = URL_SAFE_NO_PAD
            .decode(&file.signing_key_seed)
            .map_err(|e| anyhow::anyhow!("signing key seed is not valid base64url: {e}"))?;
        let seed: [u8; 32] = seed
            .try_into()
            .map_err(|_| anyhow::anyhow!("signing key seed must be exactly 32 bytes"))?;
        let active_signing_key = SigningKey::from_bytes(&seed);

        let mut verifying_keys = BTreeMap::new();
        for (kid, encoded) in file.verifying_keys {
            let raw = URL_SAFE_NO_PAD.decode(&encoded).map_err(|e| {
                anyhow::anyhow!("verifying key for kid {kid} is not valid base64url: {e}")
            })?;
            let raw: [u8; 32] = raw.try_into().map_err(|_| {
                anyhow::anyhow!("verifying key for kid {kid} must be exactly 32 bytes")
            })?;
            verifying_keys.insert(kid, raw);
        }
        Ok(KeyRing {
            active_kid: file.active_kid,
            active_signing_key,
            verifying_keys,
        })
    }

    /// Loads a ring from a file on disk — the only way the `kubeclaw-broker`
    /// binary ever obtains one; it never generates its own (Task 10).
    /// Refuses to read a file that is world-readable, but permits
    /// group-readable: this file holds a plaintext private key, and the
    /// threat model this check defends against is other users on a shared
    /// host, or another container/pod entirely - `0o007` (reject any
    /// "other" bit) still covers that. Group-read is not a meaningful
    /// exposure here: a Kubernetes Secret volume is always root-owned, so
    /// group-read plus `fsGroup` is the *only* way a non-root container can
    /// ever read it, and the only processes sharing that group are other
    /// containers in the same pod's own mount namespace - not a privilege
    /// boundary this key needs to defend against.
    ///
    /// This was originally `mode & 0o077 != 0` (reject group- *or*
    /// world-readable), which forces root: the sole permission combination
    /// satisfying "group- and world-readable both forbidden" on a
    /// root-owned Secret-volume file is 0400 read by root itself. That
    /// made the one component holding every plaintext secret in the system
    /// run as root - strictly worse than the world-readable file this check
    /// was written to prevent. Relaxed after e2e testing against a real
    /// Kubernetes Secret volume surfaced exactly that chain (Tasks 15/16).
    pub fn load(path: &std::path::Path) -> anyhow::Result<KeyRing> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path)
                .map_err(|e| anyhow::anyhow!("statting keyring at {}: {e}", path.display()))?
                .permissions()
                .mode();
            if mode & 0o007 != 0 {
                anyhow::bail!(
                    "refusing to load keyring at {}: mode {:o} is world-readable; it must be at most \
                     0440 (owner/group read only) because it contains a plaintext private signing key",
                    path.display(),
                    mode & 0o777
                );
            }
        }
        let raw = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("reading keyring at {}: {e}", path.display()))?;
        KeyRing::from_json(&raw)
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
    ) -> anyhow::Result<String> {
        self.mint_until(workload, principal, creds, Self::expiry_secs(ttl)?)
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
    ) -> anyhow::Result<String> {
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
        };
        self.sign(&claims)
    }

    /// Like `mint`, but also names the principal this token acts for and the dynamic services it may spend (spec 4.3).
    /// Refuses more than `MAX_SVC_DESCRIPTORS` descriptors, a `pri` that is neither empty nor a uuid, a duplicate
    /// descriptor id, and any descriptor whose `owner` is not exactly `pri`: the coordinator can never sign a token
    /// that acts for one user with another user's service (property P4, first half; the broker re-checks).
    /// The token lives the full `ttl`; only the descriptors are capped: `svc_exp = min(now + SERVICE_TOKEN_MAX_TTL,
    /// exp)` (zero when there are none), so a long-running job keeps its catalog credentials but its services stop
    /// within 15 minutes.
    pub fn mint_with_services(
        &self,
        workload: &str,
        principal: &str,
        creds: &[CredentialId],
        pri: &str,
        svc: &[SvcDescriptor],
        ttl: Duration,
    ) -> anyhow::Result<String> {
        let exp = Self::expiry_secs(ttl)?;
        let svc_exp = if svc.is_empty() {
            0
        } else {
            let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())?;
            exp.min(now + SERVICE_TOKEN_MAX_TTL.as_secs() as i64)
        };
        self.mint_services_signed(workload, principal, creds, pri, svc, exp, svc_exp, "")
    }

    /// `mint_with_services` with the caller stating the absolute expiry (the G6b exchange reports the same `exp`). With
    /// descriptors an `exp` more than `SERVICE_TOKEN_MAX_TTL` (+1 s) ahead is refused rather than clamped: the caller
    /// owns the sanity of a value it also reports to the client. The descriptors then live exactly as long as the
    /// token (`svc_exp = exp`).
    pub fn mint_with_services_until(
        &self,
        workload: &str,
        principal: &str,
        creds: &[CredentialId],
        pri: &str,
        svc: &[SvcDescriptor],
        exp: i64,
    ) -> anyhow::Result<String> {
        if !svc.is_empty() {
            let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())?;
            anyhow::ensure!(
                exp <= now + SERVICE_TOKEN_MAX_TTL.as_secs() as i64 + 1,
                "a token with service descriptors may not live longer than {} seconds",
                SERVICE_TOKEN_MAX_TTL.as_secs()
            );
        }
        let svc_exp = if svc.is_empty() { 0 } else { exp };
        self.mint_services_signed(workload, principal, creds, pri, svc, exp, svc_exp, "")
    }

    /// The per-call token of a capability's `user_credentials` (forgejo #118): `typ` broker, `sub = pri = <principal uuid>`,
    /// `creds = []`, the user's descriptors, `tid = <turn id>`, `exp = now + ttl` and `svc_exp = exp`. Refuses a `ttl` above
    /// `USER_CREDENTIAL_TTL`, an empty `svc`, an empty or non-uuid `pri`, an empty `turn_id`, and any descriptor whose
    /// `owner` is not exactly `Some(pri)` (the coordinator can never sign another user's, or a shared, descriptor into a
    /// per-user token; the broker re-checks `owner == pri` on every `/s/` request). Duplicate ids and more than
    /// `MAX_SVC_DESCRIPTORS` are refused by `check_service_descriptors`.
    pub fn mint_user_credentials(
        &self,
        workload: &str,
        pri: &str,
        svc: &[SvcDescriptor],
        turn_id: &str,
        ttl: Duration,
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
        let owner = Uuid::parse_str(pri)
            .map_err(|_| anyhow::anyhow!("token principal '{pri}' is not a user uuid"))?;
        anyhow::ensure!(
            svc.iter().all(|d| d.owner == Some(owner)),
            "every descriptor in a user-credential token must be owned by its principal"
        );
        let exp = Self::expiry_secs(ttl)?;
        self.mint_services_signed(workload, pri, &[], pri, svc, exp, exp, turn_id)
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
    ) -> anyhow::Result<String> {
        check_service_descriptors(pri, svc)?;
        let claims = Claims {
            sub: principal.to_string(),
            workload: workload.to_string(),
            creds: creds.iter().map(|c| c.0.clone()).collect(),
            exp,
            typ: TYP_BROKER.to_string(),
            pri: pri.to_string(),
            svc: svc.to_vec(),
            svc_exp,
            tid: tid.to_string(),
        };
        self.sign(&claims)
    }

    /// Signs ARBITRARY broker claims with no mint-side checks. Test-only (compiled only with the `test-support` feature, which no shipped binary enables): lets the broker's own verify-side defences
    /// (owner != principal, empty principal, ...) be exercised with a token the real mint would refuse to produce.
    /// Not a privilege escalation: whoever holds the keyring can sign anything anyway.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn sign_claims_unchecked_for_tests(&self, claims: &Claims) -> anyhow::Result<String> {
        self.sign(claims)
    }

    /// Mints an identity token asserting who a turn is for, scoped to the one
    /// capability (`audience`) it's valid against. `principal`,
    /// `channel_instance` and `conversation_ref` must come from pinned turn
    /// context on the caller's side, never from caller-supplied arguments
    /// chosen per-call — this function only signs what it's given. Carries
    /// no principal claims — listing tokens and callers that need none use this;
    /// `mint_identity_with` adds them.
    pub fn mint_identity(
        &self,
        principal: &str,
        channel_instance: &str,
        conversation_ref: &str,
        audience: &str,
        ttl: Duration,
    ) -> anyhow::Result<String> {
        self.mint_identity_with(
            principal,
            channel_instance,
            conversation_ref,
            audience,
            &PrincipalClaims::default(),
            ttl,
        )
    }

    /// `mint_identity` plus the optional principal claims (spec §4.2). Like
    /// `mint_identity` this only signs what it is given: the caller (the
    /// coordinator's `mint_workload_identity`) has already applied the
    /// workload's declaration, the D4 suppression and the group filter.
    pub fn mint_identity_with(
        &self,
        principal: &str,
        channel_instance: &str,
        conversation_ref: &str,
        audience: &str,
        claims: &PrincipalClaims,
        ttl: Duration,
    ) -> anyhow::Result<String> {
        self.mint_identity_wire(
            principal,
            channel_instance,
            conversation_ref,
            audience,
            claims,
            None,
            ttl,
        )
    }

    /// `mint_identity_with` plus a `purpose` (`Some(TASK_EVENT_PURPOSE)` for a task-completion delivery). `None` is exactly
    /// `mint_identity_with`: an ordinary token carries no `purpose` member.
    #[allow(clippy::too_many_arguments)]
    pub fn mint_identity_with_purpose(
        &self,
        principal: &str,
        channel_instance: &str,
        conversation_ref: &str,
        audience: &str,
        claims: &PrincipalClaims,
        purpose: Option<&str>,
        ttl: Duration,
    ) -> anyhow::Result<String> {
        self.mint_identity_wire(
            principal,
            channel_instance,
            conversation_ref,
            audience,
            claims,
            purpose,
            ttl,
        )
    }

    /// The coordinator's health-probe identity (G6c): `sub = channel_instance = conversation_ref = PROBE_SUBJECT`,
    /// `purpose = "probe"`, no principal claims (clarification (d)). Claim-free like `mint_identity`.
    pub fn mint_probe_identity(&self, audience: &str, ttl: Duration) -> anyhow::Result<String> {
        self.mint_identity_wire(
            PROBE_SUBJECT,
            PROBE_SUBJECT,
            PROBE_SUBJECT,
            audience,
            &PrincipalClaims::default(),
            Some(PROBE_PURPOSE),
            ttl,
        )
    }

    /// The identity of a principal-lifecycle delivery (forgejo #99): `sub = channel_instance = conversation_ref =
    /// LIFECYCLE_SUBJECT`, `purpose = "lifecycle"`, no principal claims (the probe token's shape). The principal the event is about
    /// travels in the call arguments, never in the token.
    pub fn mint_lifecycle_identity(&self, audience: &str, ttl: Duration) -> anyhow::Result<String> {
        self.mint_identity_wire(
            LIFECYCLE_SUBJECT,
            LIFECYCLE_SUBJECT,
            LIFECYCLE_SUBJECT,
            audience,
            &PrincipalClaims::default(),
            Some(LIFECYCLE_PURPOSE),
            ttl,
        )
    }

    /// FOR THE CAPABILITY CONFORMANCE KIT ONLY (check C10); not part of the supported API. An identity-SHAPED token (with the right `aud`, a principal and
    /// `channel_instance`/`conversation_ref`) whose `typ` is `typ` instead of `identity`, so only a verifier that checks `typ`
    /// refuses it. Refuses `typ == identity` (that is `mint_identity`). Like every mint it only signs with the ring's key.
    #[doc(hidden)]
    pub fn mint_identity_with_other_typ(
        &self,
        typ: &str,
        principal: &str,
        audience: &str,
        ttl: Duration,
    ) -> anyhow::Result<String> {
        anyhow::ensure!(
            typ != TYP_IDENTITY,
            "mint_identity_with_other_typ is for non-identity types"
        );
        let wire = IdentityTokenClaims {
            typ: typ.to_string(),
            aud: audience.to_string(),
            sub: principal.to_string(),
            channel_instance: "conformance".to_string(),
            conversation_ref: "conformance".to_string(),
            exp: Self::expiry_secs(ttl)?,
            channel_verified: None,
            channel_trust: None,
            username: None,
            email: None,
            groups: None,
            conversation_kind: None,
            purpose: None,
        };
        self.sign(&wire)
    }

    // ponytail: eight positional arguments is the honest shape of the one shared signer (as `build_job_spec`).
    #[allow(clippy::too_many_arguments)]
    fn mint_identity_wire(
        &self,
        principal: &str,
        channel_instance: &str,
        conversation_ref: &str,
        audience: &str,
        claims: &PrincipalClaims,
        purpose: Option<&str>,
        ttl: Duration,
    ) -> anyhow::Result<String> {
        let exp = Self::expiry_secs(ttl)?;
        let wire = IdentityTokenClaims {
            typ: TYP_IDENTITY.to_string(),
            aud: audience.to_string(),
            sub: principal.to_string(),
            channel_instance: channel_instance.to_string(),
            conversation_ref: conversation_ref.to_string(),
            exp,
            channel_verified: claims.channel_verified,
            channel_trust: claims.channel_trust.clone(),
            username: claims.username.clone(),
            email: claims.email.clone(),
            groups: claims.groups.clone(),
            conversation_kind: claims.conversation_kind.clone(),
            purpose: purpose.map(str::to_string),
        };
        self.sign(&wire)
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
        let exp = Self::expiry_secs(ttl)?;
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
        };
        self.sign(&claims)
    }

    /// Public keys only — the `kid -> base64url public key` half of this
    /// ring, with no `active_kid` and no `SigningKey`. Safe to hand to a T2
    /// capability (via `GET /keys`): it can verify identity tokens, and
    /// cannot mint anything.
    pub fn verifying_only(&self) -> VerifyingKeyRing {
        VerifyingKeyRing {
            verifying_keys: self
                .verifying_keys
                .iter()
                .map(|(kid, bytes)| (kid.clone(), URL_SAFE_NO_PAD.encode(bytes)))
                .collect(),
        }
    }

    /// `SystemTime::now() + ttl`, truncated to whole Unix seconds — the `exp`
    /// claim shape `mint`, `mint_identity` and `mint_tunnel` all need.
    ///
    /// Fails closed instead of panicking on an oversized `ttl` (BLOCKING,
    /// spec review round 2): `SystemTime`'s `Add<Duration>` impl (what the
    /// old `SystemTime::now() + ttl` used) panics on overflow, and `ttl` is
    /// caller-supplied all the way from the admin tunnel-token mint route
    /// (T18) -- a request naming `ttl_secs: u64::MAX` must not be able to
    /// crash the handler task. `checked_add` turns that overflow into an
    /// `Err` instead. The route itself additionally caps `ttl_secs` well
    /// below anything that could overflow, but this is the library-level
    /// backstop for every caller of `mint`/`mint_identity`/`mint_tunnel`,
    /// not just this one route.
    ///
    /// The trailing `as i64` cast had the same class of bug one level down:
    /// `.as_secs()` is `u64`, and a value at or beyond `i64::MAX` seconds
    /// would silently wrap to a negative `exp` instead of erroring.
    /// `i64::try_from` turns that into a checked, explicit failure too.
    fn expiry_secs(ttl: Duration) -> anyhow::Result<i64> {
        let expiry = SystemTime::now()
            .checked_add(ttl)
            .ok_or_else(|| anyhow::anyhow!("ttl {ttl:?} added to the current time overflows"))?;
        let secs = expiry
            .duration_since(UNIX_EPOCH)
            .map_err(|e| anyhow::anyhow!("system clock is before the Unix epoch: {e}"))?
            .as_secs();
        i64::try_from(secs)
            .map_err(|_| anyhow::anyhow!("expiry of {secs} seconds since the epoch overflows i64"))
    }

    /// Shared signing step for `mint` and `mint_identity`: everything about
    /// building and signing the JWT is identical between a broker token and
    /// an identity token except which claims struct goes in, so that
    /// mechanics live in exactly one place rather than two copies that could
    /// drift.
    fn sign<T: Serialize>(&self, claims: &T) -> anyhow::Result<String> {
        let mut header = Header::new(Algorithm::EdDSA);
        header.kid = Some(self.active_kid.clone());

        // `EncodingKey::from_ed_der` wants a PKCS8 DER private key — exactly
        // what `SigningKey::to_pkcs8_der` produces — built fresh here since
        // `EncodingKey` isn't something a `KeyRing` can store serializably.
        let der = self
            .active_signing_key
            .to_pkcs8_der()
            .map_err(|e| anyhow::anyhow!("PKCS8-encoding the active signing key: {e}"))?;
        let encoding_key = EncodingKey::from_ed_der(der.as_bytes());
        Ok(jsonwebtoken::encode(&header, claims, &encoding_key)?)
    }

    /// Shared by every `KeyRing` verifier: resolves the token's `kid` header
    /// to a verifying key. An unknown `kid`, a missing `kid` or an unusable
    /// key is `Err` before any signature is checked.
    ///
    /// `DecodingKey::from_ed_components` wants the raw 32-byte public key,
    /// base64url-encoded with no padding (the JWK `"x"` convention for OKP
    /// keys, RFC 8037), built fresh because `DecodingKey` isn't stored.
    fn decoding_key(&self, token: &str) -> anyhow::Result<DecodingKey> {
        let header = jsonwebtoken::decode_header(token)?;
        let kid = header
            .kid
            .ok_or_else(|| anyhow::anyhow!("token has no kid header"))?;
        let verifying_key_bytes = self
            .verifying_keys
            .get(&kid)
            .ok_or_else(|| anyhow::anyhow!("unknown signing key id: {kid}"))?;
        let x = URL_SAFE_NO_PAD.encode(verifying_key_bytes);
        DecodingKey::from_ed_components(&x)
            .map_err(|e| anyhow::anyhow!("verifying key for kid {kid} is invalid: {e}"))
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
        if data.claims.typ != TYP_BROKER {
            anyhow::bail!("token typ '{}' is not a broker token", data.claims.typ);
        }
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
        Ok(data.claims)
    }

    /// Mints a gateway delegation token. Coordinator-side only: the
    /// verify-only ring a capability receives has no counterpart.
    pub fn mint_delegation(&self, c: &DelegationClaims, ttl: Duration) -> anyhow::Result<String> {
        check_delegation_shape(c)?;
        let exp = Self::expiry_secs(ttl)?;
        self.sign(&DelegationTokenClaims {
            typ: TYP_DELEGATION.to_string(),
            aud: GATEWAY_AUDIENCE.to_string(),
            sub: c.sub.clone(),
            via: c.via.clone(),
            mode: c.mode,
            turn_id: c.turn_id.clone(),
            channel_instance: c.channel_instance.clone(),
            conversation_ref: c.conversation_ref.clone(),
            task_id: c.task_id.clone(),
            agent_run: c.agent_run.clone(),
            depth: c.depth,
            epoch: c.epoch,
            exp,
        })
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
        if w.typ != TYP_DELEGATION {
            anyhow::bail!("token typ '{}' is not a delegation token", w.typ);
        }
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
        };
        check_delegation_shape(&claims)?;
        Ok((claims, w.exp))
    }

    /// Adds a new active signing key under `new_kid`. The previous key stays
    /// in the verification set (verify-only, never signs again) so tokens
    /// minted moments before a rotation aren't stranded mid-flight — and,
    /// via `to_json`, survives a restart too.
    pub fn rotate(&mut self, new_kid: &str) {
        let (signing_key, verifying_key_bytes) = fresh_keypair();
        self.verifying_keys
            .insert(new_kid.to_string(), verifying_key_bytes);
        self.active_signing_key = signing_key;
        self.active_kid = new_kid.to_string();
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
        let iat = Self::expiry_secs(Duration::ZERO)?;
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

impl VerifyingKeyRing {
    /// Fully fail-closed verification of a secret-admin token: unknown `kid`, bad signature,
    /// expiry (zero leeway), `aud != broker-internal`, `typ != secret-admin`, a lifetime outside
    /// `1..=30` seconds, an `iat` more than 10 s in the future, or a missing/oversized `jti` are
    /// all `Err`. Single-use of the `jti` and the `op` comparison are the listener's job
    /// (`internal.rs`), because they need state and the request body.
    pub fn verify_secret_admin(&self, token: &str) -> anyhow::Result<SecretAdminClaims> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| anyhow::anyhow!("system clock is before the Unix epoch: {e}"))?
            .as_secs();
        let now = i64::try_from(now).map_err(|_| anyhow::anyhow!("system time overflows i64"))?;
        self.verify_secret_admin_at(token, now)
    }

    /// `verify_secret_admin` against an explicit `now` (Unix seconds), so the listener's single-use set and the
    /// verifier agree on one clock. Expiry is `exp < now` with zero leeway: a token is still valid AT `exp`.
    pub fn verify_secret_admin_at(
        &self,
        token: &str,
        now: i64,
    ) -> anyhow::Result<SecretAdminClaims> {
        let header = jsonwebtoken::decode_header(token)?;
        let kid = header
            .kid
            .ok_or_else(|| anyhow::anyhow!("token has no kid header"))?;
        let x = self
            .verifying_keys
            .get(&kid)
            .ok_or_else(|| anyhow::anyhow!("unknown signing key id: {kid}"))?;
        let decoding_key = DecodingKey::from_ed_components(x)
            .map_err(|e| anyhow::anyhow!("verifying key for kid {kid} is invalid: {e}"))?;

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

/// Golden token constants shared with `tests/token_golden.rs` (extension-SDK spec section 7, wire safety 1).
#[cfg(test)]
#[path = "../tests/golden/mod.rs"]
mod golden_consts;

#[cfg(test)]
mod tests {
    /// Pinned JWKS vector: RFC 8032 test-vector public keys (the first is also RFC 8037's example key).
    #[test]
    fn jwks_pinned_vector_two_keys_in_kid_order() {
        let ring: VerifyingKeyRing = serde_json::from_value(serde_json::json!({
            "verifying_keys": {
                "k2": "PUAXw-hDiVqStwqnTRt-vJyYLM8uxJaMwM1V8Sr0Zgw",
                "k1": "11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo"
            }
        }))
        .unwrap();
        assert_eq!(
            ring.to_jwks(),
            serde_json::json!({"keys": [
                {"kty":"OKP","crv":"Ed25519","kid":"k1","x":"11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo","use":"sig","alg":"EdDSA"},
                {"kty":"OKP","crv":"Ed25519","kid":"k2","x":"PUAXw-hDiVqStwqnTRt-vJyYLM8uxJaMwM1V8Sr0Zgw","use":"sig","alg":"EdDSA"}
            ]})
        );
    }

    use super::*;
    use crate::catalog::CredentialId;
    use std::time::Duration;

    /// Golden token capture (extension-SDK spec section 7, wire safety 1): fixed seed, header and `exp`, signed directly, so the
    /// bytes pin the wire format across the SDK move.
    use super::golden_consts as golden;

    fn golden_full_claims() -> IdentityTokenClaims {
        IdentityTokenClaims {
            typ: TYP_IDENTITY.to_string(),
            aud: golden::GOLDEN_AUDIENCE.to_string(),
            sub: "11111111-2222-3333-4444-555555555555".to_string(),
            channel_instance: "signal-main".to_string(),
            conversation_ref: "conv-1".to_string(),
            exp: golden::GOLDEN_EXP,
            channel_verified: Some(true),
            channel_trust: Some("verified".to_string()),
            username: Some("alice".to_string()),
            email: Some(Some("alice@example.test".to_string())),
            groups: Some(vec![GroupClaim::new("ops", "local")]),
            conversation_kind: Some("group".to_string()),
            purpose: Some("task_event".to_string()),
        }
    }

    fn golden_probe_claims() -> IdentityTokenClaims {
        IdentityTokenClaims {
            typ: TYP_IDENTITY.to_string(),
            aud: golden::GOLDEN_AUDIENCE.to_string(),
            sub: PROBE_SUBJECT.to_string(),
            channel_instance: PROBE_SUBJECT.to_string(),
            conversation_ref: PROBE_SUBJECT.to_string(),
            exp: golden::GOLDEN_EXP,
            channel_verified: None,
            channel_trust: None,
            username: None,
            email: None,
            groups: None,
            conversation_kind: None,
            purpose: Some(PROBE_PURPOSE.to_string()),
        }
    }

    #[test]
    fn golden_tokens_are_byte_stable() {
        let ring = KeyRing::from_json(golden::GOLDEN_KEYRING_JSON).unwrap();
        let full = ring.sign(&golden_full_claims()).unwrap();
        let probe = ring.sign(&golden_probe_claims()).unwrap();
        let broker = ring
            .mint_until("w", "p", &[CredentialId("c1".to_string())], golden::GOLDEN_EXP)
            .unwrap();
        if std::env::var_os("GOLDEN_PRINT").is_some() {
            println!("GOLDEN_FULL={full}\nGOLDEN_PROBE={probe}\nGOLDEN_BROKER={broker}");
        }
        assert_eq!(full, golden::GOLDEN_FULL);
        assert_eq!(probe, golden::GOLDEN_PROBE);
        assert_eq!(broker, golden::GOLDEN_BROKER);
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
    fn loading_a_world_readable_keyring_file_is_refused() {
        use std::os::unix::fs::PermissionsExt;

        let ring = KeyRing::generate("k1");
        let path =
            std::env::temp_dir().join(format!("kubeclaw-keyring-test-{}.json", std::process::id()));
        std::fs::write(&path, ring.to_json().unwrap()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let err = KeyRing::load(&path).expect_err("a world-readable keyring file must be refused");
        assert!(err.to_string().contains("world-readable"));

        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn loading_a_group_readable_keyring_file_is_accepted() {
        // Pins the property that stops someone reverting to the old
        // `mode & 0o077 != 0` check and silently forcing the broker back
        // onto root: a Kubernetes Secret volume is always root-owned, so
        // group-read (via `fsGroup`) is the *only* way a non-root container
        // can read this file at all. Rejecting it here would make non-root
        // operation impossible again.
        use std::os::unix::fs::PermissionsExt;

        let ring = KeyRing::generate("k1");
        let path = std::env::temp_dir().join(format!(
            "kubeclaw-keyring-test-group-readable-{}.json",
            std::process::id()
        ));
        std::fs::write(&path, ring.to_json().unwrap()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o440)).unwrap();

        KeyRing::load(&path).expect("a group-readable (0440) keyring file must be accepted");

        std::fs::remove_file(&path).unwrap();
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

    #[test]
    fn an_identity_token_minted_for_one_capability_is_rejected_by_another() {
        let ring = KeyRing::generate("k1");
        let for_rag = ring
            .mint_identity("alice", "chan-1", "conv-1", "rag", Duration::from_secs(60))
            .unwrap();
        let vonly = ring.verifying_only();
        // Positive control.
        assert!(vonly.verify_identity(&for_rag, "rag").is_ok());
        // Replay against a different capability.
        assert!(
            vonly.verify_identity(&for_rag, "transcribe").is_err(),
            "capability 'transcribe' must reject a token minted for 'rag'"
        );
    }

    #[test]
    fn the_verify_only_ring_carries_no_signing_key() {
        let ring = KeyRing::generate("k1");
        let vonly = ring.verifying_only();
        let json = serde_json::to_string(&vonly).unwrap();
        // The serialised form is what actually reaches a capability.
        assert!(
            !json.contains("signing"),
            "verify-only material must not serialise any signing key: {json}"
        );
        // Positive control: it can still verify, so the assertion above is not
        // passing merely because the ring is empty.
        let tok = ring
            .mint_identity("alice", "chan-1", "conv-1", "rag", Duration::from_secs(60))
            .unwrap();
        assert!(vonly.verify_identity(&tok, "rag").is_ok());
    }

    #[test]
    fn an_expired_identity_token_is_rejected() {
        let ring = KeyRing::generate("k1");
        let tok = ring
            .mint_identity("alice", "chan-1", "conv-1", "rag", Duration::from_secs(0))
            .unwrap();
        std::thread::sleep(Duration::from_millis(1100));
        let vonly = ring.verifying_only();
        assert!(
            vonly.verify_identity(&tok, "rag").is_err(),
            "expiry must be enforced"
        );
        // Positive control: a fresh token for the same audience verifies.
        let fresh = ring
            .mint_identity("alice", "chan-1", "conv-1", "rag", Duration::from_secs(60))
            .unwrap();
        assert!(vonly.verify_identity(&fresh, "rag").is_ok());
    }

    #[test]
    fn identity_claims_round_trip_the_pinned_context() {
        let ring = KeyRing::generate("k1");
        let tok = ring
            .mint_identity("alice", "chan-1", "conv-7", "rag", Duration::from_secs(60))
            .unwrap();
        let claims = ring.verifying_only().verify_identity(&tok, "rag").unwrap();
        assert_eq!(claims.principal, "alice");
        assert_eq!(claims.channel_instance, "chan-1");
        assert_eq!(claims.conversation_ref, "conv-7");
    }

    #[test]
    fn a_typ_flipped_but_otherwise_well_formed_identity_token_is_rejected() {
        // `a_broker_token_cannot_be_used_as_an_identity_token` above is
        // actually caught by a structural mismatch — a real broker `Claims`
        // has no `aud`/`channel_instance`/`conversation_ref`, so decoding it
        // as `IdentityTokenClaims` fails before the `typ` comparison ever
        // runs. That test alone can't prove the `typ` check does anything;
        // confirmed by commenting the check out during review, which left
        // every existing test green. This test builds a token with the
        // exact `IdentityTokenClaims` shape, correctly signed, with only
        // `typ` wrong — so only the `typ` check can catch it.
        let ring = KeyRing::generate("k1");
        let exp = KeyRing::expiry_secs(Duration::from_secs(60)).unwrap();
        let forged = ring
            .sign(&IdentityTokenClaims {
                typ: TYP_BROKER.to_string(),
                aud: "rag".to_string(),
                sub: "alice".to_string(),
                channel_instance: "chan-1".to_string(),
                conversation_ref: "conv-1".to_string(),
                exp,
                channel_verified: None,
                channel_trust: None,
                username: None,
                email: None,
                groups: None,
                conversation_kind: None,
                purpose: None,
            })
            .unwrap();
        assert!(
            ring.verifying_only()
                .verify_identity(&forged, "rag")
                .is_err(),
            "a correctly-shaped, correctly-signed token with typ=\"broker\" must still be rejected"
        );
        // Positive control: the identical shape with typ="identity" (i.e.
        // what mint_identity actually produces) verifies fine.
        let genuine = ring
            .mint_identity("alice", "chan-1", "conv-1", "rag", Duration::from_secs(60))
            .unwrap();
        assert!(ring
            .verifying_only()
            .verify_identity(&genuine, "rag")
            .is_ok());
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
        let exp = KeyRing::expiry_secs(Duration::from_secs(60)).unwrap();
        let forged = ring
            .sign(&Claims {
                typ: TYP_IDENTITY.to_string(),
                pri: String::new(),
                svc: Vec::new(),
                svc_exp: 0,
                tid: String::new(),
                sub: "user:alice".to_string(),
                workload: "job-1".to_string(),
                creds: vec!["anthropic".to_string()],
                exp,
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
        let exp = KeyRing::expiry_secs(Duration::from_secs(60)).unwrap();
        let forged = ring
            .sign(&Claims {
                sub: "channel:signal-1".to_string(),
                workload: "channel-local-1".to_string(),
                creds: vec!["tunnel-echo".to_string()],
                exp,
                typ: TYP_BROKER.to_string(),
                pri: String::new(),
                svc: Vec::new(),
                svc_exp: 0,
                tid: String::new(),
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
        DelegationClaims {
            agent_run: None,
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
        DelegationClaims {
            agent_run: None,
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
            depth: 1,
            exp,
        })
        .unwrap()
    }

    fn far_future() -> i64 {
        KeyRing::expiry_secs(Duration::from_secs(600)).unwrap()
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

    #[test]
    fn pre_existing_tokens_still_verify() {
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
        let c = ring.verify_delegation(&tok).unwrap();
        assert_eq!(c, turn_claims("capability:rag"));
        assert_eq!(c.agent_run, None);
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
        // turn carrying an epoch
        let mut c = turn_claims("tool:t");
        c.epoch = Some(1);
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
        let now = KeyRing::expiry_secs(Duration::from_secs(0)).unwrap();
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
            sub: "p".into(),
            workload: "w".into(),
            creds: vec!["anthropic".into()],
            exp: far_future(),
            typ: TYP_DELEGATION.to_string(),
            pri: String::new(),
            svc: Vec::new(),
            svc_exp: 0,
            tid: String::new(),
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
                "turn with epoch",
                ShapeWire {
                    epoch: Some(1),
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

    fn payload_json(token: &str) -> serde_json::Value {
        let p = token
            .split('.')
            .nth(1)
            .expect("a compact JWS has three parts");
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(p).expect("base64url payload"))
            .expect("JSON payload")
    }

    #[test]
    fn identity_token_conversation_kind_roundtrips_and_is_absent_when_not_declared() {
        let ring = KeyRing::generate("k1");
        for kind in ["direct", "group"] {
            let with = PrincipalClaims {
                channel_verified: Some(true),
                conversation_kind: Some(kind.into()),
                ..Default::default()
            };
            let tok = ring
                .mint_identity_with("p", "chan", "conv", "echo", &with, Duration::from_secs(60))
                .unwrap();
            assert_eq!(payload_json(&tok)["conversation_kind"], kind);
            let c = ring.verifying_only().verify_identity(&tok, "echo").unwrap();
            assert_eq!(c.conversation_kind.as_deref(), Some(kind));
        }
        // Positive control above; now: not declared = not serialised at all, and reads back None.
        let without = PrincipalClaims { channel_verified: Some(true), ..Default::default() };
        let tok = ring
            .mint_identity_with("p", "chan", "conv", "echo", &without, Duration::from_secs(60))
            .unwrap();
        assert!(payload_json(&tok).get("conversation_kind").is_none());
        assert_eq!(ring.verifying_only().verify_identity(&tok, "echo").unwrap().conversation_kind, None);
    }

    #[test]
    fn names_lists_conversation_kind_after_groups() {
        let c = PrincipalClaims {
            channel_verified: Some(true),
            groups: Some(vec![]),
            conversation_kind: Some("group".into()),
            ..Default::default()
        };
        assert_eq!(c.names(), vec!["channel_verified", "groups", "conversation_kind"]);
        assert_eq!(
            PrincipalClaims { conversation_kind: Some("direct".into()), ..Default::default() }.names(),
            vec!["conversation_kind"]
        );
    }

    #[test]
    fn channel_trust_round_trips_and_is_absent_from_the_payload_when_none() {
        let ring = KeyRing::generate("k1");
        let with = PrincipalClaims {
            channel_verified: Some(false),
            channel_trust: Some("attested".into()),
            ..Default::default()
        };
        let tok = ring
            .mint_identity_with("p", "chan", "conv", "echo", &with, Duration::from_secs(60))
            .unwrap();
        assert_eq!(payload_json(&tok)["channel_trust"], "attested");
        let c = ring.verifying_only().verify_identity(&tok, "echo").unwrap();
        assert_eq!(
            (c.channel_verified, c.channel_trust.as_deref()),
            (Some(false), Some("attested"))
        );
        // Positive control: when None the key is not serialised at all.
        let without = PrincipalClaims {
            channel_verified: Some(true),
            ..Default::default()
        };
        let tok = ring
            .mint_identity_with(
                "p",
                "chan",
                "conv",
                "echo",
                &without,
                Duration::from_secs(60),
            )
            .unwrap();
        assert!(payload_json(&tok).get("channel_trust").is_none());
        assert_eq!(
            ring.verifying_only()
                .verify_identity(&tok, "echo")
                .unwrap()
                .channel_trust,
            None
        );
    }

    #[test]
    fn names_lists_channel_trust_right_after_channel_verified() {
        let c = PrincipalClaims {
            channel_verified: Some(false),
            channel_trust: Some("unverified".into()),
            username: Some("u".into()),
            ..Default::default()
        };
        assert_eq!(
            c.names(),
            vec!["channel_verified", "channel_trust", "username"]
        );
        assert_eq!(
            PrincipalClaims {
                channel_trust: Some("x".into()),
                ..Default::default()
            }
            .names(),
            vec!["channel_trust"]
        );
    }

    fn all_claims() -> PrincipalClaims {
        PrincipalClaims {
            channel_verified: Some(true),
            channel_trust: Some("verified".to_string()),
            username: Some("alice".to_string()),
            email: Some(Some("alice@example.com".to_string())),
            groups: Some(vec![
                GroupClaim::new("authors", "local"),
                GroupClaim::new("authors", "oidc:https://idp.example"),
            ]),
            conversation_kind: None,
        }
    }

    #[test]
    fn every_principal_claim_round_trips_through_mint_and_verify() {
        let ring = KeyRing::generate("k1");
        let tok = ring
            .mint_identity_with(
                "alice-id",
                "chan-1",
                "conv-7",
                "rag",
                &all_claims(),
                Duration::from_secs(60),
            )
            .unwrap();
        let c = ring.verifying_only().verify_identity(&tok, "rag").unwrap();
        assert_eq!(c.principal, "alice-id");
        assert_eq!(c.channel_instance, "chan-1");
        assert_eq!(c.conversation_ref, "conv-7");
        assert_eq!(c.channel_verified, Some(true));
        assert_eq!(c.username.as_deref(), Some("alice"));
        assert_eq!(c.email, Some(Some("alice@example.com".to_string())));
        assert_eq!(
            c.groups,
            Some(vec![
                GroupClaim::new("authors", "local"),
                GroupClaim::new("authors", "oidc:https://idp.example"),
            ])
        );
    }

    #[test]
    fn absent_empty_and_null_survive_as_three_distinct_states() {
        let ring = KeyRing::generate("k1");
        let vonly = ring.verifying_only();
        // declared, nothing to disclose: email null, groups []
        let declared_empty = PrincipalClaims {
            channel_verified: Some(true),
            channel_trust: None,
            username: None,
            email: Some(None),
            groups: Some(vec![]),
            conversation_kind: None,
        };
        let tok = ring
            .mint_identity_with(
                "p",
                "c",
                "r",
                "rag",
                &declared_empty,
                Duration::from_secs(60),
            )
            .unwrap();
        let wire = payload_json(&tok);
        assert!(
            wire.get("email").is_some_and(|v| v.is_null()),
            "email: null on the wire: {wire}"
        );
        assert_eq!(wire["groups"], serde_json::json!([]));
        assert!(
            wire.get("username").is_none(),
            "undeclared username is omitted: {wire}"
        );
        let c = vonly.verify_identity(&tok, "rag").unwrap();
        assert_eq!(c.email, Some(None), "declared, no email on record");
        assert_eq!(c.groups, Some(vec![]), "declared, no memberships");
        assert_eq!(c.username, None, "not disclosed");
        // not declared at all: every member omitted, every field None
        let tok = ring
            .mint_identity_with(
                "p",
                "c",
                "r",
                "rag",
                &PrincipalClaims::default(),
                Duration::from_secs(60),
            )
            .unwrap();
        let wire = payload_json(&tok);
        for k in [
            "channel_verified",
            "channel_trust",
            "username",
            "email",
            "groups",
            "conversation_kind",
        ] {
            assert!(
                wire.get(k).is_none(),
                "{k} must be omitted when absent: {wire}"
            );
        }
        let c = vonly.verify_identity(&tok, "rag").unwrap();
        assert_eq!(
            (c.channel_verified, c.username, c.email, c.groups),
            (None, None, None, None)
        );
    }

    #[test]
    fn mint_identity_is_claim_free_and_matches_mint_identity_with_the_default() {
        let ring = KeyRing::generate("k1");
        let tok = ring
            .mint_identity("p", "c", "r", "rag", Duration::from_secs(60))
            .unwrap();
        let wire = payload_json(&tok);
        for k in [
            "channel_verified",
            "channel_trust",
            "username",
            "email",
            "groups",
            "conversation_kind",
        ] {
            assert!(
                wire.get(k).is_none(),
                "listing-style token must carry no {k}: {wire}"
            );
        }
        // positive control: the same inputs WITH claims do carry them
        let with = ring
            .mint_identity_with("p", "c", "r", "rag", &all_claims(), Duration::from_secs(60))
            .unwrap();
        assert!(payload_json(&with).get("groups").is_some());
    }

    #[derive(Serialize)]
    struct OldShape {
        typ: String,
        aud: String,
        sub: String,
        channel_instance: String,
        conversation_ref: String,
        exp: i64,
    }

    #[test]
    fn an_old_shape_token_still_verifies_with_every_new_claim_absent() {
        let ring = KeyRing::generate("k1");
        let tok = ring
            .sign(&OldShape {
                typ: TYP_IDENTITY.to_string(),
                aud: "rag".to_string(),
                sub: "alice".to_string(),
                channel_instance: "chan-1".to_string(),
                conversation_ref: "conv-1".to_string(),
                exp: KeyRing::expiry_secs(Duration::from_secs(60)).unwrap(),
            })
            .unwrap();
        let c = ring.verifying_only().verify_identity(&tok, "rag").unwrap();
        assert_eq!(c.principal, "alice");
        assert_eq!(
            (c.channel_verified, c.username, c.email, c.groups),
            (None, None, None, None)
        );
    }

    #[derive(Serialize)]
    struct FutureShape {
        typ: String,
        aud: String,
        sub: String,
        channel_instance: String,
        conversation_ref: String,
        exp: i64,
        some_future_claim: Vec<u8>,
    }

    #[test]
    fn unknown_extra_claims_do_not_break_verification() {
        let ring = KeyRing::generate("k1");
        let tok = ring
            .sign(&FutureShape {
                typ: TYP_IDENTITY.to_string(),
                aud: "rag".to_string(),
                sub: "alice".to_string(),
                channel_instance: "c".to_string(),
                conversation_ref: "r".to_string(),
                exp: KeyRing::expiry_secs(Duration::from_secs(60)).unwrap(),
                some_future_claim: vec![1, 2, 3],
            })
            .unwrap();
        assert!(ring.verifying_only().verify_identity(&tok, "rag").is_ok());
    }

    #[derive(Deserialize)]
    #[allow(dead_code)]
    struct OldVerifierView {
        typ: String,
        aud: String,
        sub: String,
        channel_instance: String,
        conversation_ref: String,
        exp: i64,
    }

    #[test]
    fn one_token_with_every_claim_is_readable_by_an_old_verifier_and_fully_by_the_new_one() {
        // The SAME token: what a pre-claims verifier (no `deny_unknown_fields`) sees AND what the
        // new verifier returns, so this fails if `mint_identity_with` drops any claim.
        let ring = KeyRing::generate("k1");
        let tok = ring
            .mint_identity_with("p", "c", "r", "rag", &all_claims(), Duration::from_secs(60))
            .unwrap();
        let old: OldVerifierView = serde_json::from_value(payload_json(&tok)).unwrap();
        assert_eq!((old.sub.as_str(), old.aud.as_str()), ("p", "rag"));
        let new = ring.verifying_only().verify_identity(&tok, "rag").unwrap();
        assert_eq!(new.channel_verified, Some(true));
        assert_eq!(new.username.as_deref(), Some("alice"));
        assert_eq!(new.email, Some(Some("alice@example.com".to_string())));
        assert_eq!(new.groups.as_ref().map(Vec::len), Some(2));
    }

    #[test]
    fn the_claim_names_list_follows_the_documented_order_and_only_what_is_present() {
        assert_eq!(
            all_claims().names(),
            vec![
                "channel_verified",
                "channel_trust",
                "username",
                "email",
                "groups"
            ]
        );
        assert_eq!(PrincipalClaims::default().names(), Vec::<&str>::new());
        let only_flag = PrincipalClaims {
            channel_verified: Some(false),
            ..Default::default()
        };
        assert_eq!(only_flag.names(), vec!["channel_verified"]);
        let declared_empty = PrincipalClaims {
            email: Some(None),
            groups: Some(vec![]),
            ..Default::default()
        };
        assert_eq!(
            declared_empty.names(),
            vec!["email", "groups"],
            "null and [] still count as disclosed names"
        );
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
        DelegationClaims {
            agent_run: None,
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
            )
            .unwrap();
        assert_eq!(
            ring.verify(&token).unwrap(),
            Claims {
                sub: principal.into(),
                workload: "capability:docs".into(),
                creds: vec!["a".into(), "b".into()],
                exp,
                typ: TYP_BROKER.into(),
                pri: String::new(),
                svc: Vec::new(),
                svc_exp: 0,
                tid: String::new(),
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
        let token = ring.mint("w", "p", &[], Duration::from_secs(60)).unwrap();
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
            .mint_until("w", "p", &[CredentialId("a".into())], 1)
            .unwrap();
        assert!(
            ring.verify(&past).is_err(),
            "expired: the broker would answer 401"
        );
        let delegation = ring
            .mint_delegation(
                &DelegationClaims {
                    agent_run: None,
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
        let ok = ring.mint_until("w", "p", &[], 4_000_000_000).unwrap();
        assert!(ring.verify(&ok).is_ok(), "positive control");
    }

    #[test]
    fn a_probe_identity_verifies_for_its_audience_and_carries_the_probe_claims() {
        let ring = KeyRing::generate("k1");
        let tok = ring
            .mint_probe_identity("docs", Duration::from_secs(10))
            .unwrap();
        let c = ring.verifying_only().verify_identity(&tok, "docs").unwrap();
        assert_eq!(c.principal, "kubeclaw-probe");
        assert_eq!(c.purpose.as_deref(), Some("probe"));
        assert_eq!(
            (c.channel_instance.as_str(), c.conversation_ref.as_str()),
            (PROBE_SUBJECT, PROBE_SUBJECT)
        );
        assert_eq!(
            (c.channel_verified, c.username, c.email, c.groups),
            (None, None, None, None),
            "no G1 claims on a probe token (clarification (d))"
        );
        assert!(
            ring.verifying_only()
                .verify_identity(&tok, "other")
                .is_err(),
            "audience-pinned: no cross-capability replay"
        );
    }

    #[test]
    fn ordinary_identity_tokens_carry_no_purpose_member_and_a_probe_token_does() {
        let ring = KeyRing::generate("k1");
        let plain = ring
            .mint_identity("p", "c", "r", "docs", Duration::from_secs(60))
            .unwrap();
        let with = ring
            .mint_identity_with(
                "p",
                "c",
                "r",
                "docs",
                &all_claims(),
                Duration::from_secs(60),
            )
            .unwrap();
        for t in [&plain, &with] {
            assert!(
                payload_json(t).get("purpose").is_none(),
                "wire bytes of existing mints are unchanged"
            );
            assert_eq!(
                ring.verifying_only()
                    .verify_identity(t, "docs")
                    .unwrap()
                    .purpose,
                None
            );
        }
        let probe = ring
            .mint_probe_identity("docs", Duration::from_secs(10))
            .unwrap();
        assert_eq!(payload_json(&probe)["purpose"], "probe");
    }

    #[test]
    fn an_old_verifier_view_reads_a_probe_token_and_its_ttl_is_honoured() {
        let ring = KeyRing::generate("k1");
        let tok = ring
            .mint_probe_identity("docs", Duration::from_secs(10))
            .unwrap();
        let old: OldVerifierView = serde_json::from_value(payload_json(&tok)).unwrap();
        assert_eq!(
            (old.sub.as_str(), old.aud.as_str()),
            (PROBE_SUBJECT, "docs")
        );
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        assert!(
            (old.exp - now - 10).abs() <= 2,
            "exp is now + the ttl: {}",
            old.exp - now
        );
    }

    #[test]
    fn a_task_event_identity_carries_the_principal_the_purpose_and_an_empty_conversation_ref() {
        let ring = KeyRing::generate("k1");
        let claims = PrincipalClaims {
            channel_verified: Some(true),
            channel_trust: Some("verified".into()),
            email: Some(Some("alice@example.com".into())),
            ..Default::default()
        };
        let p = "0b9a1f9e-1c5e-4d52-9a3e-7f1d2c3b4a5d";
        let tok = ring
            .mint_identity_with_purpose(
                p,
                "http-1",
                "",
                "notifier",
                &claims,
                Some(TASK_EVENT_PURPOSE),
                Duration::from_secs(60),
            )
            .unwrap();
        let c = ring
            .verifying_only()
            .verify_identity(&tok, "notifier")
            .expect("an empty conversation_ref verifies");
        assert_eq!(TASK_EVENT_PURPOSE, "task_event");
        assert_eq!(c.purpose.as_deref(), Some("task_event"));
        assert_eq!(
            (
                c.principal.as_str(),
                c.channel_instance.as_str(),
                c.conversation_ref.as_str()
            ),
            (p, "http-1", "")
        );
        assert_eq!(
            (c.channel_verified, c.email.clone()),
            (Some(true), Some(Some("alice@example.com".to_string())))
        );
        assert_eq!(payload_json(&tok)["purpose"], "task_event");
        assert_eq!(payload_json(&tok)["conversation_ref"], "");
        // distinct from the other two purposes, and audience-pinned
        assert_ne!(TASK_EVENT_PURPOSE, LIFECYCLE_PURPOSE);
        assert_ne!(TASK_EVENT_PURPOSE, PROBE_PURPOSE);
        assert!(
            ring.verifying_only().verify_identity(&tok, "other").is_err(),
            "no cross-capability replay"
        );
        let exp = payload_json(&tok)["exp"].as_i64().unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        assert!((exp - now - 60).abs() <= 2, "exp is now + the ttl: {}", exp - now);
    }

    #[test]
    fn a_purposeless_mint_is_byte_for_byte_the_old_mint_and_carries_no_purpose_member() {
        let ring = KeyRing::generate("k1");
        let none = ring
            .mint_identity_with_purpose(
                "p",
                "c",
                "r",
                "docs",
                &PrincipalClaims::default(),
                None,
                Duration::from_secs(60),
            )
            .unwrap();
        assert!(
            payload_json(&none).get("purpose").is_none(),
            "ordinary tokens carry no purpose"
        );
        let c = ring.verifying_only().verify_identity(&none, "docs").unwrap();
        assert_eq!(c.purpose, None);
        // control: the old entry point still yields the same shape
        let old = ring
            .mint_identity_with(
                "p",
                "c",
                "r",
                "docs",
                &PrincipalClaims::default(),
                Duration::from_secs(60),
            )
            .unwrap();
        let (a, b) = (payload_json(&none), payload_json(&old));
        for k in ["typ", "aud", "sub", "channel_instance", "conversation_ref"] {
            assert_eq!(a[k], b[k], "{k}");
        }
    }

    #[test]
    fn a_lifecycle_identity_carries_the_lifecycle_claims_and_no_principal() {
        let ring = KeyRing::generate("k1");
        let tok = ring
            .mint_lifecycle_identity("docs", Duration::from_secs(60))
            .unwrap();
        let c = ring.verifying_only().verify_identity(&tok, "docs").unwrap();
        assert_eq!(LIFECYCLE_SUBJECT, "kubeclaw-lifecycle");
        assert_eq!(LIFECYCLE_PURPOSE, "lifecycle");
        assert_ne!(LIFECYCLE_PURPOSE, PROBE_PURPOSE);
        assert_eq!(c.principal, LIFECYCLE_SUBJECT);
        assert!(
            uuid::Uuid::parse_str(&c.principal).is_err(),
            "the subject must not be a UUID: no PrincipalId can equal it and the gateway's Uuid::parse_str on `sub` fails closed"
        );
        assert_eq!(c.purpose.as_deref(), Some("lifecycle"));
        assert_eq!(
            (c.channel_instance.as_str(), c.conversation_ref.as_str()),
            (LIFECYCLE_SUBJECT, LIFECYCLE_SUBJECT)
        );
        assert_eq!(
            (c.channel_verified, c.username, c.email, c.groups),
            (None, None, None, None),
            "no principal claims on a lifecycle token"
        );
        assert!(c.channel_trust.is_none());
    }

    #[test]
    fn an_other_typ_identity_shaped_token_has_the_right_aud_and_is_refused_only_for_its_typ() {
        let ring = KeyRing::generate("k1");
        let tok = ring
            .mint_identity_with_other_typ(TYP_BROKER, "p", "docs", Duration::from_secs(60))
            .unwrap();
        let p = payload_json(&tok);
        assert_eq!(
            (p["typ"].as_str(), p["aud"].as_str()),
            (Some("broker"), Some("docs"))
        );
        let err = ring
            .verifying_only()
            .verify_identity(&tok, "docs")
            .unwrap_err()
            .to_string();
        assert!(err.contains("typ"), "refused for typ, not aud: {err}");
        assert!(ring
            .mint_identity_with_other_typ(TYP_IDENTITY, "p", "docs", Duration::from_secs(60))
            .is_err());
    }

    #[test]
    fn a_lifecycle_identity_is_audience_pinned_and_lives_exactly_its_ttl() {
        let ring = KeyRing::generate("k1");
        let tok = ring
            .mint_lifecycle_identity("docs", Duration::from_secs(60))
            .unwrap();
        assert!(
            ring.verifying_only()
                .verify_identity(&tok, "other")
                .is_err(),
            "no cross-capability replay"
        );
        let exp = payload_json(&tok)["exp"].as_i64().unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        assert!(
            (exp - now - 60).abs() <= 2,
            "exp is now + 60: {}",
            exp - now
        );
        assert_eq!(payload_json(&tok)["purpose"], "lifecycle");
        assert_eq!(payload_json(&tok)["sub"], "kubeclaw-lifecycle");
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
                exp: KeyRing::expiry_secs(Duration::from_secs(60)).unwrap(),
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
        let token = ring.mint("w", "p", &[], Duration::from_secs(60)).unwrap();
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
            .mint_with_services(
                "job-1",
                "user:alice",
                &[CredentialId("anthropic".into())],
                &user.to_string(),
                &svc,
                Duration::from_secs(60),
            )
            .unwrap();
        let c = ring.verify(&token).unwrap();
        assert_eq!(c.pri, user.to_string());
        assert_eq!(c.svc, svc);
        assert_eq!(c.creds, vec!["anthropic".to_string()]);
        assert_eq!(c.typ, TYP_BROKER);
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
            .mint_with_services(
                "w",
                "p",
                &[],
                &alice.to_string(),
                &[tmpl(alice)],
                Duration::from_secs(60)
            )
            .is_ok());
        assert!(ring
            .mint_with_services(
                "w",
                "p",
                &[],
                &alice.to_string(),
                &[tmpl(bob)],
                Duration::from_secs(60)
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
            .mint_with_services("w", "p", &[], "", &sixteen, Duration::from_secs(60))
            .is_ok());
        let seventeen: Vec<_> = (1..=17).map(svc_desc).collect();
        let err = ring
            .mint_with_services("w", "p", &[], "", &seventeen, Duration::from_secs(60))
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
            ring.mint_user_credentials(w, &p, &ok, "t", ttl + Duration::from_secs(1))
                .is_err(),
            "ttl above 120 s"
        );
        assert!(
            ring.mint_user_credentials(w, &p, &[], "t", ttl).is_err(),
            "empty svc"
        );
        assert!(
            ring.mint_user_credentials(w, "", &ok, "t", ttl).is_err(),
            "empty pri"
        );
        assert!(
            ring.mint_user_credentials(w, "not-a-uuid", &ok, "t", ttl)
                .is_err(),
            "pri not a uuid"
        );
        assert!(
            ring.mint_user_credentials(w, &p, &ok, "", ttl).is_err(),
            "empty turn id"
        );
        assert!(
            ring.mint_user_credentials(w, &p, &[owned_desc(1, other)], "t", ttl)
                .is_err(),
            "a descriptor owned by another user"
        );
        assert!(
            ring.mint_user_credentials(w, &p, &[svc_desc(1)], "t", ttl)
                .is_err(),
            "an ownerless (shared) descriptor does not belong in a per-user token"
        );
        assert!(
            ring.mint_user_credentials(w, &p, &[owned_desc(1, pri), owned_desc(1, pri)], "t", ttl)
                .is_err(),
            "duplicate descriptor ids"
        );
        let many: Vec<_> = (0..17u128).map(|n| owned_desc(n + 1, pri)).collect();
        assert!(
            ring.mint_user_credentials(w, &p, &many, "t", ttl).is_err(),
            "more than 16"
        );
    }

    #[test]
    fn a_token_without_tid_serialises_byte_identically_and_verifies() {
        let ring = KeyRing::generate("k1");
        // The wire form of every pre-existing mint path has no `tid` member.
        let plain = ring
            .mint_with_services("job-1", "u", &[], "", &[], Duration::from_secs(60))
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
            )
            .unwrap();
        let payload = user.split('.').nth(1).unwrap();
        let json: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap();
        assert_eq!(json["tid"], "turn-9");
    }

    #[test]
    fn only_the_descriptors_are_capped_at_fifteen_minutes_not_the_token() {
        let ring = KeyRing::generate("k1");
        let svc = vec![svc_desc(1)];
        let creds = [CredentialId("anthropic".into())];
        let long = ring
            .mint_with_services("job-1", "u", &creds, "", &svc, Duration::from_secs(3600))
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
            .mint_with_services("job-1", "u", &[], "", &svc, Duration::from_secs(60))
            .unwrap();
        let c = ring.verify(&short).unwrap();
        assert!(c.exp <= unix_now() + 61);
        assert_eq!(c.svc_exp, c.exp, "a shorter ttl bounds the descriptors too");
        // Without descriptors there is no svc_exp at all, on the wire or in the claims.
        let plain = ring
            .mint_with_services("job-1", "u", &[], "", &[], Duration::from_secs(3600))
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
            sub: "u".into(),
            workload: "w".into(),
            creds: vec!["anthropic".into()],
            exp,
            typ: TYP_BROKER.into(),
            pri: String::new(),
            svc,
            svc_exp,
            tid: String::new(),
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
            .mint_with_services_until("w", "u", &[], "", &svc, unix_now() + 3600)
            .is_err());
        let ok = ring
            .mint_with_services_until("w", "u", &[], "", &svc, unix_now() + 900)
            .unwrap();
        assert_eq!(ring.verify(&ok).unwrap().svc, svc);
        assert!(
            ring.mint_with_services_until("w", "u", &[], "", &[], unix_now() + 3600)
                .is_ok(),
            "no descriptors, no cap"
        );
        // The checks of mint_with_services apply to the _until form too (owner must be the principal).
        let mut owned = svc_desc(2);
        owned.owner = Some(uuid::Uuid::from_u128(7));
        assert!(ring
            .mint_with_services_until(
                "w",
                "u",
                &[],
                &uuid::Uuid::from_u128(8).to_string(),
                &[owned],
                unix_now() + 60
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
            .mint_with_services(
                "w",
                "p",
                &[],
                &alice.to_string(),
                std::slice::from_ref(&owned_by_bob),
                Duration::from_secs(60),
            )
            .unwrap_err();
        assert!(
            err.to_string().contains("other than the token's principal"),
            "{err}"
        );
        // No principal at all + an owned descriptor is the same refusal.
        assert!(ring
            .mint_with_services("w", "p", &[], "", &[owned_by_bob], Duration::from_secs(60))
            .is_err());
        // A principal that is not a uuid is refused even with no descriptors.
        assert!(ring
            .mint_with_services("w", "p", &[], "user:alice", &[], Duration::from_secs(60))
            .is_err());
        // Duplicate descriptor ids are ambiguous.
        assert!(ring
            .mint_with_services(
                "w",
                "p",
                &[],
                "",
                &[svc_desc(1), svc_desc(1)],
                Duration::from_secs(60)
            )
            .is_err());
    }

    #[test]
    fn verify_refuses_a_correctly_signed_token_with_more_than_sixteen_descriptors() {
        let ring = KeyRing::generate("k1");
        let forged = ring
            .sign(&Claims {
                sub: "p".into(),
                workload: "w".into(),
                creds: vec![],
                exp: KeyRing::expiry_secs(Duration::from_secs(60)).unwrap(),
                typ: TYP_BROKER.into(),
                pri: String::new(),
                svc: (1..=17).map(svc_desc).collect(),
                svc_exp: 0,
                tid: String::new(),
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
                &DelegationClaims {
                    agent_run: None,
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

    const GUIDE: &str = include_str!("../../../docs/capability-author-guide.md");

    /// The text of the guide's `### <heading>` subsection, up to the next heading.
    fn guide_subsection(heading: &str) -> &'static str {
        let marker = format!("### {heading}\n");
        let start = GUIDE
            .find(&marker)
            .unwrap_or_else(|| panic!("guide has no '### {heading}' subsection"))
            + marker.len();
        let rest = &GUIDE[start..];
        let end = rest.find("\n#").unwrap_or(rest.len());
        &rest[..end]
    }

    /// `(claim name, required?)` for every row of the guide's wire-claims table.
    fn documented_claims() -> Vec<(String, bool)> {
        guide_subsection("Identity token claims on the wire")
            .lines()
            .filter_map(|l| {
                let cells: Vec<&str> = l.split('|').map(str::trim).collect();
                let name = cells.get(1)?.strip_prefix('`')?.strip_suffix('`')?;
                Some((name.to_string(), cells.get(3)?.starts_with("yes")))
            })
            .collect()
    }

    /// `label: value` lines from the guide's pinned vector.
    fn vector_field(label: &str) -> String {
        let prefix = format!("{label}: ");
        guide_subsection("Pinned test vector")
            .lines()
            .find_map(|l| l.strip_prefix(&prefix))
            .unwrap_or_else(|| panic!("pinned vector has no '{label}' line"))
            .trim()
            .to_string()
    }

    fn wire_claims_full() -> IdentityTokenClaims {
        IdentityTokenClaims {
            typ: TYP_IDENTITY.into(),
            aud: "echo".into(),
            sub: "0b0e5a52-9c5e-4c0e-8a53-6f3c2f1d7a11".into(),
            channel_instance: "web-1".into(),
            conversation_ref: "conv-42".into(),
            exp: 4102444800,
            channel_verified: Some(true),
            channel_trust: Some("verified".into()),
            username: Some("alice".into()),
            email: Some(Some("alice@example.com".into())),
            groups: Some(vec![GroupClaim::new("staff", "local")]),
            conversation_kind: Some("direct".into()),
            purpose: Some("probe".into()),
        }
    }

    fn keys_of(c: &IdentityTokenClaims) -> std::collections::BTreeSet<String> {
        serde_json::to_value(c)
            .unwrap()
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect()
    }

    #[test]
    fn the_guides_claim_table_lists_exactly_the_serialized_identity_claims() {
        let mut minimal = wire_claims_full();
        minimal.channel_verified = None;
        minimal.channel_trust = None;
        minimal.username = None;
        minimal.email = None;
        minimal.groups = None;
        minimal.conversation_kind = None;
        minimal.purpose = None;
        let required = keys_of(&minimal);
        let all = keys_of(&wire_claims_full());
        // Positive control: the probe can see an optional claim, so an empty difference would be a real finding.
        assert!(all.len() > required.len());

        let doc = documented_claims();
        let doc_all: std::collections::BTreeSet<String> =
            doc.iter().map(|(n, _)| n.clone()).collect();
        let doc_required: std::collections::BTreeSet<String> = doc
            .iter()
            .filter(|(_, r)| *r)
            .map(|(n, _)| n.clone())
            .collect();
        assert_eq!(
            doc_all, all,
            "the guide's claim table drifted from IdentityTokenClaims"
        );
        assert_eq!(
            doc_required, required,
            "the guide's required/optional column drifted"
        );
        // The post-verification Rust field name is not a wire claim.
        assert!(!doc_all.contains("principal"));
        assert!(!doc_all.contains("iat") && !doc_all.contains("nbf"));
    }

    #[test]
    fn the_guides_pinned_vector_verifies_and_is_reproducible() {
        let seed: [u8; 32] = URL_SAFE_NO_PAD
            .decode(vector_field("seed (base64url)"))
            .unwrap()
            .try_into()
            .unwrap();
        let kid = vector_field("kid");
        let public = vector_field("public key (base64url)");
        let token = vector_field("token");
        assert_eq!(
            URL_SAFE_NO_PAD.encode(SigningKey::from_bytes(&seed).verifying_key().to_bytes()),
            public,
            "the documented public key is not the documented seed's"
        );

        let ring: VerifyingKeyRing = serde_json::from_value(
            serde_json::json!({ "verifying_keys": { kid.clone(): public } }),
        )
        .unwrap();
        let verified = ring
            .verify_identity(&token, "echo")
            .expect("the documented token must verify");
        assert_eq!(verified.principal, "0b0e5a52-9c5e-4c0e-8a53-6f3c2f1d7a11");
        assert_eq!(verified.channel_instance, "web-1");
        assert_eq!(verified.conversation_ref, "conv-42");
        assert_eq!(verified.channel_verified, Some(true));
        assert_eq!(verified.channel_trust.as_deref(), Some("verified"));
        assert_eq!(verified.username.as_deref(), Some("alice"));
        assert_eq!(verified.email, Some(Some("alice@example.com".to_string())));
        assert_eq!(
            verified.groups,
            Some(vec![GroupClaim::new("staff", "local")])
        );
        assert_eq!(verified.purpose, None);

        // Negative controls prove the verifier is actually looking: wrong audience, tampered payload.
        assert!(ring.verify_identity(&token, "other").is_err());
        let mut parts: Vec<String> = token.split('.').map(str::to_string).collect();
        parts[1] = URL_SAFE_NO_PAD.encode(br#"{"typ":"identity","aud":"echo","sub":"x","channel_instance":"","conversation_ref":"","exp":4102444800}"#);
        assert!(ring.verify_identity(&parts.join("."), "echo").is_err());

        // The documented claims JSON is the token's payload, and signing it with the documented seed gives the
        // documented token byte for byte (Ed25519 is deterministic).
        let documented: serde_json::Value = serde_json::from_str(&vector_field("claims")).unwrap();
        let payload: serde_json::Value = serde_json::from_slice(
            &URL_SAFE_NO_PAD
                .decode(token.split('.').nth(1).unwrap())
                .unwrap(),
        )
        .unwrap();
        assert_eq!(documented, payload);
        let header: serde_json::Value = serde_json::from_slice(
            &URL_SAFE_NO_PAD
                .decode(token.split('.').next().unwrap())
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            header,
            serde_json::from_str::<serde_json::Value>(&vector_field("header")).unwrap()
        );
        let ring = KeyRing::from_json(
            &serde_json::json!({
                "active_kid": kid,
                "signing_key_seed": URL_SAFE_NO_PAD.encode(seed),
                "verifying_keys": { kid.clone(): vector_field("public key (base64url)") },
            })
            .to_string(),
        )
        .unwrap();
        let wire: IdentityTokenClaims = serde_json::from_value(documented).unwrap();
        assert_eq!(ring.sign(&wire).unwrap(), token);
    }
}
