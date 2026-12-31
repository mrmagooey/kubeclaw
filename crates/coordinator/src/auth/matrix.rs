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
    // Checked, not a bare `-`: a misbehaving (or malicious) homeserver can
    // send an `origin_server_ts` extreme enough (e.g. `i64::MIN`) that
    // `now_ms - origin_server_ts` overflows `i64` -- a panic in a debug
    // build, a silent wrap in release. Neither is acceptable for a value
    // that gates whether a message is trusted; an unrepresentable age is
    // exactly as untrustworthy as a missing field, so it's `Malformed`, not
    // a crash and not a wrapped-around `Stale`/not-`Stale` coin flip.
    let age_ms = now_ms
        .checked_sub(origin_server_ts)
        .ok_or(MatrixReject::Malformed)?;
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
///
/// `.` is deliberately NOT treated as unreserved here, unlike RFC 3986's own
/// unreserved set -- so a normal `!room:example.org`-shaped id still only
/// gets `!`/`:` escaped, but a literal `.`/`..` value is encoded too (see
/// `a_dot_dot_segment_is_fully_percent_encoded` below). This is cosmetic,
/// not a defense: encoding `.` as `%2E` does NOT defeat dot-segment
/// normalization. WHATWG's URL parsing standard (which `url`/`reqwest`
/// implement) treats a `%2E`/`%2e` path segment as equivalent to a literal
/// `.` for normalization purposes, so an encoded `..` segment can still
/// collapse a path the same way an unencoded one would. Room/event ids are
/// adapter-controlled and land in the path before verification has run, so
/// a room_id or event_id of exactly `.`/`..` must never reach here in the
/// first place -- that is what `MatrixVerifier::verify`'s own
/// `is_unsafe_path_segment` check below actually does: it rejects such an
/// id outright, before any request is built, and is the sole defense
/// against this class of path-confusion attack.
fn percent_encode_path_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// True for an empty string or a literal dot-segment (`.`, `..`) -- this is
/// the actual defense against a room_id/event_id that could make a URL
/// parser normalize the request path out from under `MatrixVerifier::verify`
/// (see `percent_encode_path_segment`'s doc comment: percent-encoding a `.`
/// does not itself defeat dot-segment normalization, since WHATWG treats an
/// encoded `%2E`/`%2e` segment the same as a literal one).
fn is_unsafe_path_segment(s: &str) -> bool {
    s.is_empty() || s == "." || s == ".."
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
                .tls_built_in_native_certs(false)
                .timeout(MATRIX_VERIFY_TIMEOUT)
                // Never follow a redirect: the request carries the
                // coordinator's own minted capability token
                // (`kubeclaw_proto::TOKEN_HEADER`), and `reqwest` forwards
                // request headers to a redirect target by default -- a
                // broker or homeserver response (compromised, misconfigured,
                // or simply an operator's routing mistake) that returns a
                // 3xx must never cause that token to leak to wherever
                // `Location` points. With no automatic follow, a 3xx comes
                // back as this method's own response to handle, and `verify`
                // below treats anything outside 2xx (3xx included) as a
                // failure.
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect(
                    "reqwest client with only a timeout and redirect policy cannot fail to build",
                ),
            keyring,
        }
    }

    /// GETs `{base}/_matrix/client/v3/rooms/{room}/event/{event_id}` (both
    /// path segments percent-encoded) and checks the response against
    /// `claim`. Any HTTP failure (including a non-2xx status -- a 404 for an
    /// event that doesn't exist, or a 3xx this client never follows, see
    /// `new`'s doc comment), any response that doesn't parse as JSON, or a
    /// failed `check_event` check is `Err` -- there is no fallback identity
    /// on any of these paths, by design (this module's doc comment).
    ///
    /// `claim.room_id` and `event_id` are rejected outright, before any
    /// request is built, if either is empty or a literal dot-segment (`.`,
    /// `..`) -- see `percent_encode_path_segment`'s doc comment for why a
    /// URL parser downstream cannot be trusted to leave such a segment
    /// alone even once encoded, and why this check exists as a second,
    /// independent line of defense rather than relying on the encoder
    /// alone.
    pub async fn verify(
        &self,
        claim: &MatrixClaim<'_>,
        event_id: &str,
    ) -> Result<(), MatrixVerifyError> {
        if is_unsafe_path_segment(claim.room_id) {
            return Err(MatrixVerifyError::Invalid(
                "room_id is empty or a dot-segment; refusing to build a request path from it"
                    .to_string(),
            ));
        }
        if is_unsafe_path_segment(event_id) {
            return Err(MatrixVerifyError::Invalid(
                "event_id is empty or a dot-segment; refusing to build a request path from it"
                    .to_string(),
            ));
        }

        let url = format!(
            "{}/_matrix/client/v3/rooms/{}/event/{}",
            self.broker_base_url,
            percent_encode_path_segment(claim.room_id),
            percent_encode_path_segment(event_id),
        );

        let mut request = self.http.get(&url);
        if let Some(keyring) = &self.keyring {
            let token = keyring
                .mint(
                    "coordinator",
                    "coordinator",
                    &[CredentialId(MATRIX_VERIFY_CREDENTIAL.to_string())],
                    TOKEN_TTL,
                    // unscoped: Matrix event verification
                    &kubeclaw_broker::ScopeClaim::Unscoped,
                )
                .map_err(|e| {
                    MatrixVerifyError::Unavailable(format!("minting the broker token: {e}"))
                })?;
            request = request.header(kubeclaw_proto::TOKEN_HEADER, token);
        }

        let response = request.send().await.map_err(|e| {
            MatrixVerifyError::Unavailable(format!("fetching matrix event through the broker: {e}"))
        })?;
        // Not `error_for_status()`: that only flags 4xx/5xx, and with
        // redirects disabled (`new`'s doc comment) a 3xx now comes back as
        // this response directly rather than being followed -- it must be
        // treated as a failure too, not silently accepted as if `.json()`
        // below would ever produce a matrix event from it.
        if !response.status().is_success() {
            let msg = format!(
                "broker/homeserver responded with a non-success status: {}",
                response.status()
            );
            // The homeserver saying "no such event" is about the claim; any other status is the
            // path to the homeserver misbehaving.
            return Err(if response.status() == reqwest::StatusCode::NOT_FOUND {
                MatrixVerifyError::Invalid(msg)
            } else {
                MatrixVerifyError::Unavailable(msg)
            });
        }
        let event: serde_json::Value = response.json().await.map_err(|e| {
            MatrixVerifyError::Unavailable(format!("parsing matrix event response: {e}"))
        })?;

        check_event(&event, claim, now_ms()).map_err(|reject| {
            MatrixVerifyError::Invalid(format!("matrix event check failed: {reject:?}"))
        })
    }
}

/// Why `MatrixVerifier::verify` refused (issue #25): the claim is bad, or the check could
/// not be completed. Text is operator-log detail only.
#[derive(Debug)]
pub enum MatrixVerifyError {
    Invalid(String),
    Unavailable(String),
}

impl std::fmt::Display for MatrixVerifyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(m) | Self::Unavailable(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for MatrixVerifyError {}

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

    /// Fix round 1 (quality review, minor #2): a misbehaving homeserver's
    /// `origin_server_ts` can be extreme enough that `now_ms -
    /// origin_server_ts` overflows `i64` -- `i64::MIN` is the sharpest case
    /// (`now_ms` is a small positive value, so subtracting `i64::MIN`
    /// overflows toward positive infinity). Before the `checked_sub` fix
    /// this panicked in a debug build; it must instead be `Malformed`, the
    /// same outcome any other unrepresentable/untrustworthy field gets.
    #[test]
    fn an_origin_server_ts_that_would_overflow_the_age_calculation_is_malformed() {
        let mut event = valid_event();
        event["origin_server_ts"] = serde_json::json!(i64::MIN);
        assert_eq!(
            check_event(&event, &claim(), fixed_now_ms()),
            Err(MatrixReject::Malformed)
        );
    }
}

#[cfg(test)]
mod percent_encode_path_segment_tests {
    use super::*;

    /// Fix round 1 (quality review, Important #1b): `.` must be encoded
    /// like any other non-unreserved byte, not passed through. This is
    /// cosmetic consistency, not a defense (see `percent_encode_path_segment`'s
    /// doc comment) -- the actual rejection of a dot-segment id is
    /// `is_unsafe_path_segment`, exercised independently in
    /// `verify_path_safety_tests` below. `..` -> `%2E%2E` is the sharpest
    /// case.
    #[test]
    fn a_dot_dot_segment_is_fully_percent_encoded() {
        assert_eq!(percent_encode_path_segment(".."), "%2E%2E");
    }

    /// Positive control: a normal Matrix id still encodes exactly the
    /// characters RFC 3986 requires (`!` and `:`), and nothing else --
    /// proving the `..` case above fails because of the dots specifically,
    /// not because the encoder now mangles every input.
    #[test]
    fn a_normal_matrix_id_is_encoded_only_where_required() {
        assert_eq!(
            percent_encode_path_segment("!room:example.org"),
            "%21room%3Aexample%2Eorg"
        );
    }
}

#[cfg(test)]
mod verify_path_safety_tests {
    use super::*;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn claim() -> MatrixClaim<'static> {
        MatrixClaim {
            room_id: "!room:example.org",
            sender: "@alice:example.org",
            body: "hi there",
        }
    }

    fn valid_event_response() -> serde_json::Value {
        serde_json::json!({
            "sender": "@alice:example.org",
            "room_id": "!room:example.org",
            "type": "m.room.message",
            "content": { "msgtype": "m.text", "body": "hi there" },
            "origin_server_ts": now_ms(),
        })
    }

    /// Fix round 1 (quality review, Important #1a): `verify` refuses a
    /// dot-segment `room_id` outright, before any request is built --
    /// proven here by checking the mock homeserver received ZERO requests,
    /// not merely that `verify` returned `Err` (which a network failure
    /// would also produce, for the wrong reason).
    #[tokio::test]
    async fn a_dot_dot_room_id_is_rejected_with_no_request_reaching_the_server() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(valid_event_response()))
            .mount(&server)
            .await;
        let verifier = MatrixVerifier::new(server.uri(), None);
        let unsafe_claim = MatrixClaim {
            room_id: "..",
            ..claim()
        };

        let result = verifier.verify(&unsafe_claim, "$event123").await;
        assert!(result.is_err(), "a dot-segment room_id must be rejected");
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            0,
            "no request should ever reach the homeserver for an unsafe room_id"
        );
    }

    /// Same property, for `event_id`.
    #[tokio::test]
    async fn a_dot_dot_event_id_is_rejected_with_no_request_reaching_the_server() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(valid_event_response()))
            .mount(&server)
            .await;
        let verifier = MatrixVerifier::new(server.uri(), None);

        let result = verifier.verify(&claim(), "..").await;
        assert!(result.is_err(), "a dot-segment event_id must be rejected");
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            0,
            "no request should ever reach the homeserver for an unsafe event_id"
        );
    }

    /// Positive control for both tests above: a normal room_id and
    /// event_id DO reach the homeserver, exactly once -- proving the
    /// rejections above are specifically about the dot-segment, not that
    /// `verify` never calls out at all.
    #[tokio::test]
    async fn a_normal_room_and_event_id_makes_exactly_one_request() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(valid_event_response()))
            .mount(&server)
            .await;
        let verifier = MatrixVerifier::new(server.uri(), None);

        let result = verifier.verify(&claim(), "$event123").await;
        assert!(result.is_ok(), "expected Ok, got {result:?}");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    /// Fix round 1 (quality review, minor #3): a 3xx response must be
    /// treated as a verification failure and never followed -- proven by
    /// mounting the `Location` target as its own mock server and asserting
    /// it never receives a request, not merely that `verify` returned
    /// `Err` (a network failure to the redirect target would also produce
    /// that, for the wrong reason).
    #[tokio::test]
    async fn a_redirect_is_rejected_and_never_followed_to_its_target() {
        let target = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(valid_event_response()))
            .mount(&target)
            .await;

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(302).insert_header("Location", target.uri().as_str()),
            )
            .mount(&server)
            .await;
        let verifier = MatrixVerifier::new(server.uri(), None);

        let result = verifier.verify(&claim(), "$event123").await;
        assert!(
            result.is_err(),
            "a 3xx response must be treated as a verification failure"
        );
        assert_eq!(
            target.received_requests().await.unwrap().len(),
            0,
            "the redirect target must never be reached"
        );
    }
}
