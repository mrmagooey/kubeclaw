//! `signed_webhook` verification (risk 97 gap-closure,
//! docs/specs/2026-10-01-v2-signed-webhook.md). A shared-secret
//! HMAC-SHA256 signature over the raw inbound request, computed by the
//! BROKER (architecture §5: the broker is the only plaintext-secret
//! holder) -- never the coordinator. This module owns: parsing
//! `channel_manifest.verification_config`; the cheap pre-checks that
//! run before the one broker round trip (V22); the pointer/guard/
//! basestring mechanics; and `SignedWebhookVerifier`, the broker client
//! (mirrors `auth::matrix::MatrixVerifier`'s shape exactly).

use base64::Engine;
use kubeclaw_broker::{CredentialId, KeyRing};
use kubeclaw_proto::channel::Inbound;
use std::time::Duration;

pub const MAX_SIGNED_REQUEST_BODY_BYTES: usize = 1_048_576; // 1 MiB, V19
pub const MAX_SIGNED_REQUEST_HEADERS: usize = 64; // V19
pub const MAX_SIGNED_REQUEST_HEADERS_BYTES: usize = 16_384; // 16 KiB summed key+value, V19

const VERIFY_TIMEOUT: Duration = Duration::from_secs(10); // mirrors MATRIX_VERIFY_TIMEOUT
const TOKEN_TTL: Duration = Duration::from_secs(300); // mirrors matrix's TOKEN_TTL

/// Parsed, defaulted form of `channel_manifest.verification_config`
/// (§4.1 of the spec). Every field the schema makes optional gets its
/// schema-declared default here too -- the schema's `"default"`
/// annotations are documentation only in JSON Schema; this struct is
/// what actually applies them.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct VerificationConfig {
    pub signature_header: String,
    #[serde(default)]
    pub signature_prefix: String,
    pub timestamp_header: String,
    pub basestring_template: String,
    #[serde(default = "default_max_skew_secs")]
    pub max_skew_secs: u32,
    pub identity: IdentityConfig,
    pub text_pointer: String,
    pub conversation_pointer: String,
    #[serde(default)]
    pub thread_pointer: Option<String>,
    #[serde(default)]
    pub guards: Guards,
}

fn default_max_skew_secs() -> u32 {
    300
}

/// Smallest and largest `max_skew_secs` the manifest schema accepts. A
/// stored row outside this range (written before the bound existed, or by
/// hand) is clamped when the config is loaded, so an accepted delivery can
/// never be older than twice the largest skew, which stays below the
/// dedupe retention.
pub const MIN_SKEW_SECS: u32 = 1;
pub const MAX_SKEW_SECS: u32 = 900;

/// Clamps a stored skew into `MIN_SKEW_SECS..=MAX_SKEW_SECS`, warning when
/// it had to change.
fn clamp_skew_secs(stored: u32, instance_id: &str) -> u32 {
    let clamped = stored.clamp(MIN_SKEW_SECS, MAX_SKEW_SECS);
    if clamped != stored {
        tracing::warn!(
            instance_id = %instance_id,
            stored,
            clamped,
            "signed_webhook max_skew_secs is outside the allowed range; using the clamped value"
        );
    }
    clamped
}

/// Decodes a signature header value (prefix already stripped) to bytes.
/// The broker accepts hex in either case, so every spelling of one
/// signature must reach the same bytes before anything keys on it. Empty,
/// odd-length and non-hex values are `SignatureInvalid`.
pub fn decode_signature_hex(value: &str) -> Result<Vec<u8>, SignedWebhookReject> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(SignedWebhookReject::SignatureInvalid);
    }
    hex::decode(value).map_err(|_| SignedWebhookReject::SignatureInvalid)
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct IdentityConfig {
    pub subject_pointer: String,
    pub namespace_pointer: String,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct Guards {
    #[serde(default)]
    pub require_equals: Vec<RequireEquals>,
    #[serde(default)]
    pub require_present: Vec<String>,
    #[serde(default)]
    pub require_absent: Vec<String>,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct RequireEquals {
    pub pointer: String,
    pub value: String,
}

/// Every way `verify_signed_webhook` can refuse a delivery, each tied
/// to one fixed audit reason string (§4.8 of the spec) -- logged, never
/// put on the wire (the caller always maps every variant to the same
/// generic rejection message channel/mod.rs already uses for every
/// other scheme's verification failure).
#[derive(Debug)]
pub enum SignedWebhookReject {
    BodyTooLarge,
    TooManyHeaders,
    HeadersTooLarge,
    MissingHeader(String),
    NotJson,
    /// The timestamp header's value could not even be parsed as an integer
    /// -- distinct from `Skew` (a value that parsed fine but landed outside
    /// `max_skew_secs`). A malformed value is a different failure mode (a
    /// broken/misconfigured adapter, not a replay or a slow delivery) and
    /// deserves its own audit reason rather than being folded into `skew`.
    BadTimestamp,
    Skew,
    ConfigInvalid(String),
    NamespaceMismatch,
    GuardFailed(String),
    AttachmentsNotSupported,
    MissingPointer(String),
    PointerNotString(String),
    ConversationMismatch,
    BrokerVerifyFailed(String),
    SignatureInvalid,
}

impl SignedWebhookReject {
    pub fn reason(&self) -> &'static str {
        match self {
            Self::BodyTooLarge => "body_too_large",
            Self::TooManyHeaders => "too_many_headers",
            Self::HeadersTooLarge => "headers_too_large",
            Self::MissingHeader(_) => "missing_header",
            Self::NotJson => "not_json",
            Self::BadTimestamp => "bad_timestamp",
            Self::Skew => "skew",
            Self::ConfigInvalid(_) => "config_invalid",
            Self::NamespaceMismatch => "namespace_mismatch",
            Self::GuardFailed(_) => "guard",
            Self::AttachmentsNotSupported => "attachments_not_supported",
            Self::MissingPointer(_) => "missing_pointer",
            Self::PointerNotString(_) => "pointer_not_string",
            Self::ConversationMismatch => "conversation_mismatch",
            Self::BrokerVerifyFailed(_) => "broker_verify_failed",
            Self::SignatureInvalid => "signature_invalid",
        }
    }
}

/// Fix round 1 (quality review, Minor #4): prints ONLY the fixed `reason()`
/// string -- never the wrapped detail (e.g. `ConfigInvalid`'s serde error
/// text, `BrokerVerifyFailed`'s reqwest error text), even though neither
/// currently carries secret material. No call site today logs this via
/// `{}`/`Display` (every `tracing::error!` uses `.reason()` directly), but
/// a future `%reject_reason` log line must not be able to leak more than
/// the fixed reason by construction, not by convention.
impl std::fmt::Display for SignedWebhookReject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.reason())
    }
}

/// RFC 6901 pointer extraction, string-typed only -- a resolved value
/// that exists but isn't a JSON string is treated as absent by every
/// caller except where noted (§5 step 11 distinguishes "missing" from
/// "wrong type" for the identity/text pointers specifically; every
/// other caller folds both into one failure).
pub fn extract_pointer_string<'a>(body: &'a serde_json::Value, pointer: &str) -> Option<&'a str> {
    body.pointer(pointer)?.as_str()
}

/// Fix round 1 (quality review, Minor #3; spec §4.8/§5 step 11): the
/// identity (`subject_pointer`/`namespace_pointer`) and `text_pointer`
/// extractions must distinguish "absent" (`MissingPointer`) from
/// "present but not a string" (`PointerNotString`) -- unlike
/// `extract_pointer_string`, which every OTHER caller (guards,
/// `derive_conversation_ref`) deliberately keeps folding into one `None`,
/// since presence/absence is all those callers care about.
fn extract_required_pointer_string<'a>(
    body: &'a serde_json::Value,
    pointer: &str,
) -> Result<&'a str, SignedWebhookReject> {
    match body.pointer(pointer) {
        None => Err(SignedWebhookReject::MissingPointer(pointer.to_string())),
        Some(v) => v
            .as_str()
            .ok_or_else(|| SignedWebhookReject::PointerNotString(pointer.to_string())),
    }
}

/// `true` iff `pointer` resolves to ANY JSON value (string or not) --
/// used by `guards.require_present`/`require_absent` and by the
/// thread_pointer-resolves check in §4.7's conversation_ref formula,
/// both of which care about presence, not string-ness.
pub fn pointer_resolves(body: &serde_json::Value, pointer: &str) -> bool {
    body.pointer(pointer).is_some()
}

pub fn check_guards(body: &serde_json::Value, guards: &Guards) -> Result<(), SignedWebhookReject> {
    for eq in &guards.require_equals {
        match extract_pointer_string(body, &eq.pointer) {
            Some(v) if v == eq.value => {}
            _ => return Err(SignedWebhookReject::GuardFailed(eq.pointer.clone())),
        }
    }
    for p in &guards.require_present {
        if !pointer_resolves(body, p) {
            return Err(SignedWebhookReject::GuardFailed(p.clone()));
        }
    }
    for p in &guards.require_absent {
        if pointer_resolves(body, p) {
            return Err(SignedWebhookReject::GuardFailed(p.clone()));
        }
    }
    Ok(())
}

/// §4.7's formula: `channel` alone, or `"{channel}:{thread}"` whenever
/// `thread_pointer` is configured AND resolves in this body (a thread's
/// own parent post, and every non-threaded message, has no
/// thread_pointer value -- both fall back to `channel` alone, by
/// design, not as a missing-field accident).
pub fn derive_conversation_ref(
    body: &serde_json::Value,
    config: &VerificationConfig,
) -> Result<String, SignedWebhookReject> {
    let channel = extract_pointer_string(body, &config.conversation_pointer)
        .ok_or_else(|| SignedWebhookReject::MissingPointer(config.conversation_pointer.clone()))?;
    let derived = match &config.thread_pointer {
        Some(tp) => match extract_pointer_string(body, tp) {
            Some(thread) => format!("{channel}:{thread}"),
            None => channel.to_string(),
        },
        None => channel.to_string(),
    };
    Ok(derived)
}

/// `{timestamp}`/`{body}` substitution only -- `basestring_template`
/// was already validated at registration time (admin::registry_routes)
/// to contain no other placeholder, so an unrecognised one reaching
/// here is a config that bypassed that check (direct DB write, or a
/// pre-this-feature row somehow carrying one); fails closed rather than
/// silently leaving a literal `{whatever}` in the signed basestring.
pub fn build_basestring(
    template: &str,
    timestamp: &str,
    body: &[u8],
) -> Result<Vec<u8>, SignedWebhookReject> {
    if template.contains('{') {
        let mut rest = template;
        while let Some(open) = rest.find('{') {
            let Some(close) = rest[open..].find('}') else {
                return Err(SignedWebhookReject::ConfigInvalid(format!(
                    "basestring_template {template:?} has an unterminated '{{'"
                )));
            };
            let placeholder = &rest[open + 1..open + close];
            if placeholder != "timestamp" && placeholder != "body" {
                return Err(SignedWebhookReject::ConfigInvalid(format!(
                    "basestring_template {template:?} names unknown placeholder {{{placeholder}}}"
                )));
            }
            rest = &rest[open + close + 1..];
        }
    }
    // Byte-level substitution: `{body}` may legitimately expand to
    // non-UTF8-safe-boundary bytes if the raw body itself isn't valid
    // UTF-8 at that boundary -- building this as `Vec<u8>` (never a
    // `String`) is what keeps that safe.
    let mut out = Vec::with_capacity(template.len() + body.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.extend_from_slice(&rest.as_bytes()[..open]);
        let close = rest[open..].find('}').expect("validated above");
        match &rest[open + 1..open + close] {
            "timestamp" => out.extend_from_slice(timestamp.as_bytes()),
            "body" => out.extend_from_slice(body),
            _ => unreachable!("validated above"),
        }
        rest = &rest[open + close + 1..];
    }
    out.extend_from_slice(rest.as_bytes());
    Ok(out)
}

/// The broker client (risk 97 gap-closure) -- mirrors
/// `auth::matrix::MatrixVerifier` exactly: a bare base URL, a hardened
/// `reqwest::Client` (fixed timeout, no redirects -- same reasoning as
/// Matrix's: a redirect response must never carry the coordinator's own
/// minted token to an attacker-controlled `Location`), and an optional
/// `KeyRing` (None only in a test that stands in a bare mock server with
/// no token check on the other end).
///
/// `broker_base_url` is the broker's BARE base (e.g.
/// `http://broker...:8443`), unlike Matrix's `broker_matrix_verify_url`
/// (which already includes the fixed `matrix-verify` catalog-id
/// prefix) -- `entry_id` here varies per channel INSTANCE, so it cannot
/// be baked into one fixed base URL the way Matrix's single, hardcoded
/// catalog id can.
pub struct SignedWebhookVerifier {
    broker_base_url: String,
    http: reqwest::Client,
    keyring: Option<KeyRing>,
}

impl SignedWebhookVerifier {
    pub fn new(broker_base_url: String, keyring: Option<KeyRing>) -> Self {
        Self {
            broker_base_url,
            http: reqwest::Client::builder()
                .tls_built_in_native_certs(false)
                .timeout(VERIFY_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect(
                    "reqwest client with only a timeout and redirect policy cannot fail to build",
                ),
            keyring,
        }
    }

    /// `entry_id` is admin-authored (`channel_instance.verification_credential`)
    /// but, unlike a catalog id, is NOT schema-restricted to a safe
    /// charset -- percent-encoded defensively, mirroring
    /// `auth::matrix`'s identical defensive encoding of a homeserver-
    /// controlled room_id for the identical reason (a URL-path-breaking
    /// value must never let this request land somewhere else).
    pub async fn verify(
        &self,
        entry_id: &str,
        message: &[u8],
        signature_hex: &str,
    ) -> anyhow::Result<bool> {
        let url = format!(
            "{}/verify/{}",
            self.broker_base_url,
            percent_encoding::utf8_percent_encode(entry_id, percent_encoding::NON_ALPHANUMERIC),
        );
        let mut request = self.http.post(&url).json(&serde_json::json!({
            "message": base64::engine::general_purpose::STANDARD.encode(message),
            "signature": signature_hex,
        }));
        if let Some(keyring) = &self.keyring {
            let token = keyring.mint(
                "coordinator",
                "coordinator",
                &[CredentialId(entry_id.to_string())],
                TOKEN_TTL,
                // unscoped: signed-webhook /verify call
                &kubeclaw_broker::ScopeClaim::Unscoped,
            )?;
            request = request.header(kubeclaw_proto::TOKEN_HEADER, token);
        }
        let response = request
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("calling broker /verify: {e}"))?;
        if !response.status().is_success() {
            anyhow::bail!(
                "broker /verify responded with a non-success status: {}",
                response.status()
            );
        }
        let parsed: serde_json::Value = response
            .json()
            .await
            .map_err(|e| anyhow::anyhow!("parsing broker /verify response: {e}"))?;
        parsed["valid"]
            .as_bool()
            .ok_or_else(|| anyhow::anyhow!("broker /verify response missing boolean 'valid'"))
    }
}

/// What `verify_signed_webhook` resolves to on success: enough for
/// `channel/mod.rs` to override `text` and compute the dedupe key, and
/// nothing more -- `conversation_ref` is deliberately NOT returned here,
/// because step 9 below already proved it equals `inbound.conversation_ref`
/// byte-for-byte; there is nothing left for the caller to substitute.
#[derive(Debug, Clone)]
pub struct VerifiedSignedWebhook {
    pub principal: kubeclaw_store::PrincipalId,
    pub text: String,
    pub verification_credential: String,
    /// Lower-case hex of the decoded signature bytes: one canonical
    /// spelling however the sender cased the header.
    pub signature: String,
}

/// Case-insensitive header lookup. `Inbound.signed_request.headers`' own
/// doc comment (crates/proto, Task 5's own field) is explicit that "names
/// already lower-cased by the adapter" is the ADAPTER's claim, not a
/// guarantee this verifier may rely on -- an independent adapter is not
/// this codebase's code (reference-adapters-are-vehicles), so a
/// configured `signature_header`/`timestamp_header` (itself admin-
/// authored, and HTTP header names are case-insensitive by spec) is
/// looked up defensively here rather than via a direct `HashMap::get`
/// keyed on an assumed-lowercase match.
/// Fix round 1 (quality review, Important #2): the proto's `HashMap<String,
/// String>` lets `sr.headers` carry two entries whose keys differ only in
/// case (e.g. both `X-Signature` and `x-signature`) -- `HashMap`'s
/// randomized per-process iteration order would otherwise make "which one
/// wins" nondeterministic, silently trusting one of two adapter-supplied
/// values with no record a collision even happened. For a security-
/// critical header (the signature, the timestamp) that is a fail-open
/// smell: on >1 case-insensitive match this returns `None` so the caller's
/// existing `MissingHeader` path fires -- refuse deterministically rather
/// than arbitrarily pick one of two conflicting inputs.
fn get_header_ci<'a>(
    headers: &'a std::collections::HashMap<String, String>,
    name: &str,
) -> Option<&'a str> {
    let mut matches = headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case(name));
    match (matches.next(), matches.next()) {
        (Some((_, v)), None) => Some(v.as_str()),
        _ => None,
    }
}

/// Parses the raw timestamp header value as a decimal integer, mapping a
/// parse failure to `BadTimestamp` -- kept as its own small function (not
/// inlined at the call site) so the "malformed" and "parsed but
/// out-of-window" (`Skew`, checked separately by the caller) failure modes
/// are each exercised by their own direct unit test below.
fn parse_timestamp(raw: &str) -> Result<i64, SignedWebhookReject> {
    raw.parse().map_err(|_| SignedWebhookReject::BadTimestamp)
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

async fn load_signed_webhook_config(
    pool: &sqlx::PgPool,
    instance_id: &str,
) -> Result<(VerificationConfig, String, String), SignedWebhookReject> {
    let row: (Option<serde_json::Value>, Option<String>, Option<String>) =
        kubeclaw_store::registry::signed_webhook_config(pool, instance_id)
            .await
            .map_err(|e| SignedWebhookReject::ConfigInvalid(e.to_string()))?
            .ok_or_else(|| {
                SignedWebhookReject::ConfigInvalid("no channel_manifest row".to_string())
            })?;

    let (config_json, credential, namespace) = row;
    // R-SW7: a channel type can be flipped to `signed_webhook` while an
    // existing instance was created under a different (e.g. `none`) type
    // whose manifest never carried `verification_config` at all -- the
    // admin instance-write path only checks this at write time, not
    // retroactively. A missing or unparseable config must fail closed,
    // never panic and never be treated as "nothing to check".
    let config_json = config_json.ok_or_else(|| {
        SignedWebhookReject::ConfigInvalid(
            "this instance's channel type has no verification_config".to_string(),
        )
    })?;
    let mut config: VerificationConfig = serde_json::from_value(config_json)
        .map_err(|e| SignedWebhookReject::ConfigInvalid(format!("verification_config: {e}")))?;
    config.max_skew_secs = clamp_skew_secs(config.max_skew_secs, instance_id);
    let credential = credential.ok_or_else(|| {
        SignedWebhookReject::ConfigInvalid("instance has no verification_credential".to_string())
    })?;
    let namespace = namespace.ok_or_else(|| {
        SignedWebhookReject::ConfigInvalid("instance has no verification_namespace".to_string())
    })?;
    Ok((config, credential, namespace))
}

/// The full pipeline (spec §5), run in this fixed order (V22: cheapest,
/// authenticity-independent checks first; the one broker round trip
/// last, immediately before it's needed).
pub async fn verify_signed_webhook(
    deps: &crate::turn::TurnDeps,
    instance_id: &str,
    inbound: &Inbound,
) -> Result<VerifiedSignedWebhook, SignedWebhookReject> {
    if !inbound.attachments.is_empty() {
        return Err(SignedWebhookReject::AttachmentsNotSupported);
    }
    let Some(sr) = &inbound.signed_request else {
        return Err(SignedWebhookReject::ConfigInvalid(
            "no signed_request presented".to_string(),
        ));
    };
    if sr.body.len() > MAX_SIGNED_REQUEST_BODY_BYTES {
        return Err(SignedWebhookReject::BodyTooLarge);
    }
    if sr.headers.len() > MAX_SIGNED_REQUEST_HEADERS {
        return Err(SignedWebhookReject::TooManyHeaders);
    }
    let headers_bytes: usize = sr.headers.iter().map(|(k, v)| k.len() + v.len()).sum();
    if headers_bytes > MAX_SIGNED_REQUEST_HEADERS_BYTES {
        return Err(SignedWebhookReject::HeadersTooLarge);
    }

    let (config, credential, namespace) =
        load_signed_webhook_config(&deps.pool, instance_id).await?;

    let timestamp = get_header_ci(&sr.headers, &config.timestamp_header)
        .ok_or_else(|| SignedWebhookReject::MissingHeader(config.timestamp_header.clone()))?;
    let signature_raw = get_header_ci(&sr.headers, &config.signature_header)
        .ok_or_else(|| SignedWebhookReject::MissingHeader(config.signature_header.clone()))?;
    let signature_bytes = decode_signature_hex(
        signature_raw
            .strip_prefix(config.signature_prefix.as_str())
            .ok_or(SignedWebhookReject::SignatureInvalid)?,
    )?;
    let signature_hex = hex::encode(&signature_bytes);

    let ts: i64 = parse_timestamp(timestamp)?;
    if now_secs().abs_diff(ts) > config.max_skew_secs as u64 {
        return Err(SignedWebhookReject::Skew);
    }

    let body_json: serde_json::Value =
        serde_json::from_slice(&sr.body).map_err(|_| SignedWebhookReject::NotJson)?;

    let namespace_value =
        extract_required_pointer_string(&body_json, &config.identity.namespace_pointer)?;
    if namespace_value != namespace {
        return Err(SignedWebhookReject::NamespaceMismatch);
    }

    check_guards(&body_json, &config.guards)?;

    let derived_conversation_ref = derive_conversation_ref(&body_json, &config)?;
    if derived_conversation_ref != inbound.conversation_ref {
        return Err(SignedWebhookReject::ConversationMismatch);
    }

    let basestring = build_basestring(&config.basestring_template, timestamp, &sr.body)?;
    let verifier = deps.signed_webhook.as_deref().ok_or_else(|| {
        SignedWebhookReject::ConfigInvalid(
            "no broker verify URL configured for this coordinator".to_string(),
        )
    })?;
    let valid = verifier
        .verify(&credential, &basestring, &signature_hex)
        .await
        .map_err(|e| SignedWebhookReject::BrokerVerifyFailed(e.to_string()))?;
    if !valid {
        return Err(SignedWebhookReject::SignatureInvalid);
    }

    let subject = extract_required_pointer_string(&body_json, &config.identity.subject_pointer)?;
    let text = extract_required_pointer_string(&body_json, &config.text_pointer)?;

    let provider = format!("channel:{instance_id}");
    let wire_subject = format!("{namespace}:{subject}");
    let principal = kubeclaw_store::resolve_principal(&deps.pool, &provider, &wire_subject)
        .await
        .map_err(|e| SignedWebhookReject::ConfigInvalid(e.to_string()))?
        .unwrap_or(kubeclaw_store::PrincipalId(
            kubeclaw_store::ANONYMOUS_PRINCIPAL,
        ));

    Ok(VerifiedSignedWebhook {
        principal,
        text: text.to_string(),
        verification_credential: credential,
        signature: signature_hex,
    })
}

#[cfg(test)]
mod pure_logic_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn build_basestring_substitutes_both_placeholders() {
        let got = build_basestring("v0:{timestamp}:{body}", "1700000000", b"{\"a\":1}").unwrap();
        assert_eq!(got, b"v0:1700000000:{\"a\":1}".to_vec());
    }

    #[test]
    fn build_basestring_rejects_an_unknown_placeholder() {
        assert!(build_basestring("{secret}:{body}", "1700000000", b"x").is_err());
    }

    #[test]
    fn build_basestring_with_no_placeholders_still_builds() {
        // Positive control: this isn't universally an error.
        assert_eq!(
            build_basestring("constant", "ts", b"body").unwrap(),
            b"constant".to_vec()
        );
    }

    #[test]
    fn extract_pointer_string_returns_none_for_a_missing_pointer() {
        assert_eq!(extract_pointer_string(&json!({"a": "b"}), "/missing"), None);
    }

    #[test]
    fn extract_pointer_string_returns_none_for_a_non_string_value() {
        assert_eq!(extract_pointer_string(&json!({"a": 5}), "/a"), None);
    }

    #[test]
    fn extract_pointer_string_returns_the_value_when_present_and_a_string() {
        // Positive control for both tests above.
        assert_eq!(extract_pointer_string(&json!({"a": "b"}), "/a"), Some("b"));
    }

    #[test]
    fn require_absent_guard_rejects_when_the_pointer_resolves() {
        let guards = Guards {
            require_absent: vec!["/event/bot_id".to_string()],
            ..Default::default()
        };
        let body = json!({"event": {"bot_id": "B1"}});
        assert!(check_guards(&body, &guards).is_err());
    }

    #[test]
    fn require_absent_guard_passes_when_the_pointer_is_missing() {
        // Positive control.
        let guards = Guards {
            require_absent: vec!["/event/bot_id".to_string()],
            ..Default::default()
        };
        let body = json!({"event": {}});
        assert!(check_guards(&body, &guards).is_ok());
    }

    #[test]
    fn require_present_guard_rejects_when_the_pointer_is_missing() {
        let guards = Guards {
            require_present: vec!["/event/user".to_string()],
            ..Default::default()
        };
        assert!(check_guards(&json!({"event": {}}), &guards).is_err());
    }

    #[test]
    fn require_equals_guard_rejects_a_mismatched_value() {
        let guards = Guards {
            require_equals: vec![RequireEquals {
                pointer: "/type".to_string(),
                value: "event_callback".to_string(),
            }],
            ..Default::default()
        };
        assert!(check_guards(&json!({"type": "url_verification"}), &guards).is_err());
    }

    fn cfg_with_thread() -> VerificationConfig {
        VerificationConfig {
            signature_header: "x".into(),
            signature_prefix: "".into(),
            timestamp_header: "t".into(),
            basestring_template: "{body}".into(),
            max_skew_secs: 300,
            identity: IdentityConfig {
                subject_pointer: "/u".into(),
                namespace_pointer: "/n".into(),
            },
            text_pointer: "/text".into(),
            conversation_pointer: "/event/channel".into(),
            thread_pointer: Some("/event/thread_ts".into()),
            guards: Guards::default(),
        }
    }

    #[test]
    fn derive_conversation_ref_appends_thread_when_it_resolves() {
        let body = json!({"event": {"channel": "C1", "thread_ts": "T1"}});
        assert_eq!(
            derive_conversation_ref(&body, &cfg_with_thread()).unwrap(),
            "C1:T1"
        );
    }

    #[test]
    fn derive_conversation_ref_is_channel_only_when_thread_pointer_does_not_resolve() {
        // Positive control: a non-threaded message (or a thread's own
        // parent post) must not fail, and must not append a bogus suffix.
        let body = json!({"event": {"channel": "C1"}});
        assert_eq!(
            derive_conversation_ref(&body, &cfg_with_thread()).unwrap(),
            "C1"
        );
    }

    #[test]
    fn derive_conversation_ref_fails_when_conversation_pointer_is_missing() {
        let body = json!({"event": {}});
        assert!(derive_conversation_ref(&body, &cfg_with_thread()).is_err());
    }

    // ---- fix round 1 (quality review Important #2): get_header_ci ----

    #[test]
    fn get_header_ci_resolves_a_single_case_insensitive_match() {
        let mut headers = std::collections::HashMap::new();
        headers.insert("X-Signature".to_string(), "v0=abc".to_string());
        assert_eq!(get_header_ci(&headers, "x-signature"), Some("v0=abc"));
    }

    #[test]
    fn get_header_ci_fails_closed_on_two_case_insensitive_matches() {
        // Two entries differing only in case -- the proto's
        // `HashMap<String, String>` permits this as two distinct keys.
        // Must return `None` (so the caller's `MissingHeader` path fires)
        // rather than arbitrarily pick one of the two conflicting values.
        let mut headers = std::collections::HashMap::new();
        headers.insert("X-Signature".to_string(), "v0=one".to_string());
        headers.insert("x-signature".to_string(), "v0=two".to_string());
        assert_eq!(get_header_ci(&headers, "x-signature"), None);
    }

    #[test]
    fn get_header_ci_returns_none_when_no_header_matches() {
        // Positive control: a genuinely absent header is still `None`,
        // not confused with the ambiguous-match case above.
        let headers = std::collections::HashMap::new();
        assert_eq!(get_header_ci(&headers, "x-signature"), None);
    }

    // ---- fix round 1 (quality review Minor #3): PointerNotString ----

    #[test]
    fn extract_required_pointer_string_distinguishes_missing_from_present_but_not_a_string() {
        let body = json!({"user": 42});
        assert!(matches!(
            extract_required_pointer_string(&body, "/user"),
            Err(SignedWebhookReject::PointerNotString(_))
        ));
        assert!(matches!(
            extract_required_pointer_string(&body, "/missing"),
            Err(SignedWebhookReject::MissingPointer(_))
        ));
    }

    #[test]
    fn extract_required_pointer_string_returns_the_value_when_present_and_a_string() {
        // Positive control for both error arms above.
        let body = json!({"user": "U1"});
        assert_eq!(
            extract_required_pointer_string(&body, "/user").unwrap(),
            "U1"
        );
    }

    // ---- final review fix (minor finding): BadTimestamp vs Skew ----

    #[test]
    fn parse_timestamp_rejects_a_non_numeric_value_as_bad_timestamp_not_skew() {
        // Mutation that must make this fail: map the parse error to `Skew`
        // instead of `BadTimestamp`.
        assert!(matches!(
            parse_timestamp("not-a-number"),
            Err(SignedWebhookReject::BadTimestamp)
        ));
        assert!(matches!(
            parse_timestamp(""),
            Err(SignedWebhookReject::BadTimestamp)
        ));
    }

    #[test]
    fn parse_timestamp_accepts_a_valid_decimal_integer() {
        // Positive control for the test above.
        assert_eq!(parse_timestamp("1700000000").unwrap(), 1_700_000_000);
    }
}

#[cfg(test)]
mod reject_reason_tests {
    use super::*;

    #[test]
    fn every_reject_variant_has_a_distinct_stable_reason_string() {
        let reasons = [
            SignedWebhookReject::BodyTooLarge.reason(),
            SignedWebhookReject::TooManyHeaders.reason(),
            SignedWebhookReject::HeadersTooLarge.reason(),
            SignedWebhookReject::MissingHeader("x".into()).reason(),
            SignedWebhookReject::NotJson.reason(),
            SignedWebhookReject::BadTimestamp.reason(),
            SignedWebhookReject::Skew.reason(),
            SignedWebhookReject::ConfigInvalid("x".into()).reason(),
            SignedWebhookReject::NamespaceMismatch.reason(),
            SignedWebhookReject::GuardFailed("x".into()).reason(),
            SignedWebhookReject::AttachmentsNotSupported.reason(),
            SignedWebhookReject::MissingPointer("x".into()).reason(),
            SignedWebhookReject::PointerNotString("x".into()).reason(),
            SignedWebhookReject::ConversationMismatch.reason(),
            SignedWebhookReject::BrokerVerifyFailed("x".into()).reason(),
            SignedWebhookReject::SignatureInvalid.reason(),
        ];
        let unique: std::collections::HashSet<_> = reasons.iter().collect();
        assert_eq!(
            unique.len(),
            reasons.len(),
            "every reject variant must have a distinct reason string"
        );
    }
}

#[cfg(test)]
mod signature_and_skew_tests {
    use super::*;

    #[test]
    fn signature_table() {
        let lower = "00ff1aBc".to_ascii_lowercase();
        for ok in ["00ff1abc", "00FF1ABC", "00fF1aBc"] {
            assert_eq!(
                decode_signature_hex(ok).unwrap(),
                vec![0x00, 0xff, 0x1a, 0xbc]
            );
            assert_eq!(hex::encode(decode_signature_hex(ok).unwrap()), lower);
        }
        for bad in [
            "",
            "abc",
            "zz",
            "0x00",
            "00 ",
            " 00",
            "00\n",
            "\u{ff10}\u{ff10}",
            "ab-cd",
            "+/==",
        ] {
            assert!(
                matches!(
                    decode_signature_hex(bad),
                    Err(SignedWebhookReject::SignatureInvalid)
                ),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn skew_is_clamped_to_the_schema_bounds() {
        assert_eq!(clamp_skew_secs(0, "i"), 1);
        assert_eq!(clamp_skew_secs(1, "i"), 1);
        assert_eq!(clamp_skew_secs(300, "i"), 300);
        assert_eq!(clamp_skew_secs(900, "i"), 900);
        assert_eq!(clamp_skew_secs(901, "i"), 900);
        assert_eq!(clamp_skew_secs(u32::MAX, "i"), 900);
    }

    #[derive(Clone, Default)]
    struct Capture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Capture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
        type Writer = Capture;
        fn make_writer(&'a self) -> Capture {
            self.clone()
        }
    }

    #[test]
    fn a_clamp_logs_a_warning_and_an_in_range_value_does_not() {
        let cap = Capture::default();
        let sub = tracing_subscriber::fmt()
            .with_writer(cap.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(sub, || {
            clamp_skew_secs(300, "inst-a");
            assert!(cap.0.lock().unwrap().is_empty());
            clamp_skew_secs(5000, "inst-b");
        });
        let out = String::from_utf8(cap.0.lock().unwrap().clone()).unwrap();
        assert!(out.contains("WARN") && out.contains("inst-b"), "{out}");
    }

    #[test]
    fn twice_the_largest_skew_is_below_the_dedupe_retention() {
        let twice = std::time::Duration::from_secs(2 * u64::from(MAX_SKEW_SECS));
        assert!(twice < crate::channel::INBOUND_SEEN_RETENTION);
    }
}
