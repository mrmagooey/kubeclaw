//! Matrix sender verification (spec §4, M5/M6/M14).
//!
//! A `matrix_event` channel adapter cannot be trusted to say who really sent
//! a message -- it is only relaying what its own bridge saw. So instead of
//! trusting the adapter's `Inbound.native_identity`/`text` at face value,
//! the coordinator re-fetches the claimed event **itself**, from the
//! homeserver, through the broker, with its own minted token (the same
//! `KeyRing::mint` pattern `llm/anthropic.rs`'s `AnthropicProvider` uses for
//! its own outbound calls) -- and only trusts what the homeserver's own copy
//! of the event says. `check_event` is the pure predicate that decides
//! whether that copy actually matches what was claimed; `MatrixVerifier` is
//! the network wrapper around it.
//!
//! A failed verification here must never downgrade to anonymous (M14) --
//! every caller of `MatrixVerifier::verify` treats `Err` as an outright
//! rejection, exactly like a failed OIDC verification does
//! (`channel/mod.rs`'s `verify_and_resolve_oidc_principal`).

use kubeclaw_broker::{CredentialId, KeyRing};
use std::time::Duration;

/// Freshness ceiling on a verified Matrix event (spec M5): an event whose
/// `origin_server_ts` is older than this, relative to when the coordinator
/// checks it, is rejected as `Stale` -- bounding how long a genuinely-sent
/// message can be replayed as a "fresh" inbound delivery.
pub const MATRIX_EVENT_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(3600);

/// The catalog id `MatrixVerifier` spends when minting its own broker
/// token -- must match a `CatalogEntry.id` the operator has configured to
/// front the homeserver's Client-Server API (mirrors
/// `llm/anthropic.rs::ANTHROPIC_CREDENTIAL`).
pub const MATRIX_VERIFY_CREDENTIAL: &str = "matrix-verify";

/// Ceiling on clock skew allowed for a timestamp that appears to be in the
/// future: real NTP drift between the coordinator and a homeserver is at
/// most a few seconds, so 60s is generous headroom while still catching an
/// event whose `origin_server_ts` is nonsensically far ahead.
const MAX_FUTURE_SKEW_MS: i64 = 60_000;

/// Ceiling on the homeserver event fetch through the broker -- a small
/// synchronous GET, not a streaming completion. See
/// `llm/anthropic.rs::REQUEST_TIMEOUT`'s doc comment for why every outbound
/// call in this codebase carries an explicit timeout: `reqwest` applies
/// none by default, so without this a stalled broker/homeserver would hang
/// whatever inbound delivery triggered the check forever.
const MATRIX_VERIFY_TIMEOUT: Duration = Duration::from_secs(10);

/// TTL on the coordinator's own minted token for this call -- short-lived
/// like every other workload token this codebase mints
/// (`llm/anthropic.rs::TOKEN_TTL`): re-minted fresh on every verification
/// rather than cached, since minting is a local signature, not a network
/// round trip.
const TOKEN_TTL: Duration = Duration::from_secs(300);

/// Why `check_event` refused a claimed Matrix event. Each variant names
/// exactly one rule from spec M5; `channel/mod.rs` never puts this (or the
/// event body) on the wire -- only a generic "verification failed" message,
/// with this logged server-side.
#[derive(Debug, PartialEq, Eq)]
pub enum MatrixReject {
    WrongSender,
    WrongRoom,
    NotText,
    BodyMismatch,
    Stale,
    Malformed,
}

/// What the channel adapter claimed on the wire (`Inbound.conversation_ref`/
/// `native_identity`/`text`) -- `check_event` never trusts these directly,
/// only compares them against the homeserver's own copy of the event.
pub struct MatrixClaim<'a> {
    pub room_id: &'a str,
    pub sender: &'a str,
    pub body: &'a str,
}

/// Pure predicate over the homeserver's own copy of a Matrix event (spec
/// M5): every rule below must hold, or the event is rejected. A missing or
/// ill-typed field is `Malformed` -- checked as part of extracting each
/// field, so a field that is present but the wrong JSON type (e.g. a number
/// where a string is required) is indistinguishable from one that's simply
/// absent, and both fail the same way.
pub fn check_event(
    event: &serde_json::Value,
    claim: &MatrixClaim,
    now_ms: i64,
) -> Result<(), MatrixReject> {
    let sender = event
        .get("sender")
        .and_then(|v| v.as_str())
        .ok_or(MatrixReject::Malformed)?;
    if sender != claim.sender {
        return Err(MatrixReject::WrongSender);
    }

    let room_id = event
        .get("room_id")
        .and_then(|v| v.as_str())
        .ok_or(MatrixReject::Malformed)?;
    if room_id != claim.room_id {
        return Err(MatrixReject::WrongRoom);
    }

    let event_type = event
        .get("type")
        .and_then(|v| v.as_str())
        .ok_or(MatrixReject::Malformed)?;
    let msgtype = event
        .get("content")
        .and_then(|c| c.get("msgtype"))
        .and_then(|v| v.as_str())
        .ok_or(MatrixReject::Malformed)?;
    if event_type != "m.room.message" || msgtype != "m.text" {
        return Err(MatrixReject::NotText);
    }

    // Byte-for-byte, not a trimmed or normalized comparison -- see this
    // module's `body_mismatch_by_a_trailing_space_is_rejected` test.
    let body = event
        .get("content")
        .and_then(|c| c.get("body"))
        .and_then(|v| v.as_str())
        .ok_or(MatrixReject::Malformed)?;
    if body != claim.body {
        return Err(MatrixReject::BodyMismatch);
    }

    let origin_server_ts = event
        .get("origin_server_ts")
        .and_then(|v| v.as_i64())
        .ok_or(MatrixReject::Malformed)?;
    let age_ms = now_ms - origin_server_ts;
    if age_ms > MATRIX_EVENT_MAX_AGE.as_millis() as i64 || age_ms < -MAX_FUTURE_SKEW_MS {
        return Err(MatrixReject::Stale);
    }

    Ok(())
}

/// Percent-encodes one URL path segment per RFC 3986 (unreserved chars pass
/// through unchanged, everything else becomes `%XX`). Matrix room and event
/// ids routinely contain `!`, `$`, `:` (e.g. `!room:example.org`,
/// `$event:example.org`), none of which are safe unescaped in a path
/// segment -- this is the whole of what's needed for that, so a dependency
/// for it would be one line of code masquerading as a library.
fn percent_encode_path_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Fetches a claimed Matrix event from the homeserver, through the broker,
/// with the coordinator's own minted token -- then runs `check_event`
/// against what the homeserver actually returned. This is the only party in
/// this codebase that verifies a Matrix sender; a channel adapter's own
/// claim is never trusted directly (this module's doc comment).
pub struct MatrixVerifier {
    /// The broker path of the operator's `matrix-verify` catalog entry
    /// (mirrors `AnthropicProvider::broker_base_url` / `OidcVerifier::
    /// broker_jwks_url`'s "pre-scoped, append nothing but our own known
    /// suffix" convention) -- `verify` appends only the Matrix
    /// Client-Server API path.
    broker_base_url: String,
    http: reqwest::Client,
    /// `None` in tests that stand in a bare wiremock server for "broker →
    /// homeserver" with no token verification on the other end
    /// (`MatrixVerifier::new(wiremock_uri, None)`) -- `verify` then sends no
    /// token header at all, rather than failing closed the way
    /// `AnthropicProvider::complete` does without a keyring. Verifying a
    /// Matrix event never risks leaking a real credential the way an LLM
    /// call would, so there is nothing here that needs `AnthropicProvider`'s
    /// stricter "must have been given a keyring" rule.
    keyring: Option<KeyRing>,
}

impl MatrixVerifier {
    pub fn new(broker_base_url: String, keyring: Option<KeyRing>) -> Self {
        Self {
            broker_base_url,
            http: reqwest::Client::builder()
                .timeout(MATRIX_VERIFY_TIMEOUT)
                .build()
                .expect("reqwest client with only a timeout set cannot fail to build"),
            keyring,
        }
    }

    /// GETs `{base}/_matrix/client/v3/rooms/{room}/event/{event_id}` (both
    /// path segments percent-encoded) and checks the response against
    /// `claim`. Any HTTP failure (including a non-2xx status, e.g. the
    /// homeserver returning 404 for an event that doesn't exist), any
    /// response that doesn't parse as JSON, or a failed `check_event`
    /// check is `Err` -- there is no fallback identity on any of these
    /// paths, by design (this module's doc comment).
    pub async fn verify(&self, claim: &MatrixClaim<'_>, event_id: &str) -> anyhow::Result<()> {
        let url = format!(
            "{}/_matrix/client/v3/rooms/{}/event/{}",
            self.broker_base_url,
            percent_encode_path_segment(claim.room_id),
            percent_encode_path_segment(event_id),
        );

        let mut request = self.http.get(&url);
        if let Some(keyring) = &self.keyring {
            let token = keyring.mint(
                "coordinator",
                "coordinator",
                &[CredentialId(MATRIX_VERIFY_CREDENTIAL.to_string())],
                TOKEN_TTL,
            )?;
            request = request.header(kubeclaw_proto::TOKEN_HEADER, token);
        }

        let response = request
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("fetching matrix event through the broker: {e}"))?
            .error_for_status()
            .map_err(|e| {
                anyhow::anyhow!("broker/homeserver rejected the matrix event fetch: {e}")
            })?;
        let event: serde_json::Value = response
            .json()
            .await
            .map_err(|e| anyhow::anyhow!("parsing matrix event response: {e}"))?;

        check_event(&event, claim, now_ms())
            .map_err(|reject| anyhow::anyhow!("matrix event check failed: {reject:?}"))
    }
}

#[cfg(test)]
mod check_event_tests {
    use super::*;

    fn claim() -> MatrixClaim<'static> {
        MatrixClaim {
            room_id: "!room:example.org",
            sender: "@alice:example.org",
            body: "hello world",
        }
    }

    /// A fixed instant, not `SystemTime::now()` -- these tests compare
    /// timestamps against it deliberately, and a wall-clock value would
    /// make the boundary tests flaky.
    fn fixed_now_ms() -> i64 {
        1_700_000_000_000
    }

    fn valid_event() -> serde_json::Value {
        serde_json::json!({
            "sender": "@alice:example.org",
            "room_id": "!room:example.org",
            "type": "m.room.message",
            "content": { "msgtype": "m.text", "body": "hello world" },
            "origin_server_ts": fixed_now_ms(),
        })
    }

    #[test]
    fn a_fully_valid_event_is_accepted() {
        assert_eq!(
            check_event(&valid_event(), &claim(), fixed_now_ms()),
            Ok(())
        );
    }

    /// Positive control for every rejection test below: each one mutates
    /// exactly one field of this same fixture, so a passing rejection test
    /// is known to fail *because of that one field*, not because the
    /// fixture itself was never valid to begin with.
    #[test]
    fn wrong_sender_is_rejected() {
        let mut event = valid_event();
        event["sender"] = serde_json::json!("@mallory:example.org");
        assert_eq!(
            check_event(&event, &claim(), fixed_now_ms()),
            Err(MatrixReject::WrongSender)
        );
    }

    #[test]
    fn wrong_room_is_rejected() {
        let mut event = valid_event();
        event["room_id"] = serde_json::json!("!other-room:example.org");
        assert_eq!(
            check_event(&event, &claim(), fixed_now_ms()),
            Err(MatrixReject::WrongRoom)
        );
    }

    #[test]
    fn wrong_event_type_is_rejected() {
        let mut event = valid_event();
        event["type"] = serde_json::json!("m.room.member");
        assert_eq!(
            check_event(&event, &claim(), fixed_now_ms()),
            Err(MatrixReject::NotText)
        );
    }

    #[test]
    fn wrong_msgtype_is_rejected() {
        let mut event = valid_event();
        event["content"]["msgtype"] = serde_json::json!("m.image");
        assert_eq!(
            check_event(&event, &claim(), fixed_now_ms()),
            Err(MatrixReject::NotText)
        );
    }

    #[test]
    fn body_mismatch_by_a_trailing_space_is_rejected() {
        let mut event = valid_event();
        event["content"]["body"] = serde_json::json!("hello world ");
        assert_eq!(
            check_event(&event, &claim(), fixed_now_ms()),
            Err(MatrixReject::BodyMismatch)
        );
    }

    #[test]
    fn missing_body_is_malformed() {
        let mut event = valid_event();
        event["content"].as_object_mut().unwrap().remove("body");
        assert_eq!(
            check_event(&event, &claim(), fixed_now_ms()),
            Err(MatrixReject::Malformed)
        );
    }

    #[test]
    fn an_event_just_over_the_freshness_window_is_stale() {
        let mut event = valid_event();
        event["origin_server_ts"] = serde_json::json!(fixed_now_ms() - 3_600_001);
        assert_eq!(
            check_event(&event, &claim(), fixed_now_ms()),
            Err(MatrixReject::Stale)
        );
    }

    /// Boundary: exactly 3_600_000ms old is still within the window.
    #[test]
    fn an_event_exactly_at_the_freshness_boundary_is_accepted() {
        let mut event = valid_event();
        event["origin_server_ts"] = serde_json::json!(fixed_now_ms() - 3_600_000);
        assert_eq!(check_event(&event, &claim(), fixed_now_ms()), Ok(()));
    }

    #[test]
    fn a_future_timestamp_within_clock_skew_is_accepted() {
        let mut event = valid_event();
        event["origin_server_ts"] = serde_json::json!(fixed_now_ms() + 60_000);
        assert_eq!(check_event(&event, &claim(), fixed_now_ms()), Ok(()));
    }

    #[test]
    fn a_future_timestamp_beyond_clock_skew_is_stale() {
        let mut event = valid_event();
        event["origin_server_ts"] = serde_json::json!(fixed_now_ms() + 60_001);
        assert_eq!(
            check_event(&event, &claim(), fixed_now_ms()),
            Err(MatrixReject::Stale)
        );
    }
}
