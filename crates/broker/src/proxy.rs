//! The reverse proxy: the only place in the system a plaintext secret is
//! read, and the only place a bearer credential is stamped onto a request
//! (spec §5).
//!
//! Whether a request needs a capability token is decided by
//! `CatalogEntry::auth_required()`, not by `credential_ref` alone (M2d part
//! 3, spec E4): a `Host` entry with `credential_ref: None` is a true
//! passthrough needing no token; a `Host` entry with `credential_ref: Some`
//! needs a token naming it and has its secret stamped; a `Range` entry
//! always needs a token naming it (an untokened range would grant it to
//! every workload that can reach the broker) but is stamped only if it also
//! carries a `credential_ref`. Verification is driven by `auth_required()`;
//! stamping is driven by `credential_ref` alone -- the two are checked as
//! separate steps in `proxy_handler`, not as one combined branch.
//!
//! In every case any client-supplied `Authorization` header is stripped
//! *before* auth is even checked, so a workload can never smuggle its own
//! credential past the broker and have it survive alongside — or instead
//! of — the one the broker stamps.
//!
//! `Catalog::route` returns the upstream path unsanitized (fine for pure
//! string splitting, not fine once that path is dialed over the network).
//! Before any upstream connection is attempted, the upstream path is
//! rejected if it contains a `..` path segment — checked on the fully
//! percent-decoded path so neither a bare `..`, a percent-encoded form
//! (`%2e%2e`, any case), nor a `%2f`-smuggled extra segment slips past.

use std::sync::Arc;

use base64::Engine;

use axum::handler::Handler;
use axum::{
    body::{Body, Bytes},
    extract::{rejection::BytesRejection, DefaultBodyLimit, Path, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use hmac::{Hmac, Mac};
use sha2::Sha256;

use crate::catalog::{CatalogEntry, CredentialPosition, Destination, SecretRef, ServableCatalog};
use crate::egress_report::{reason_word, Actor, Reason, Who};
use crate::position;
use crate::secrets::{SecretError, SecretLocator, StoredSecret, CODE_SECRET_STORE_UNAVAILABLE};
use crate::token::{Claims, KeyRing, VerifyingKeyRing};
use kubeclaw_proto::TOKEN_HEADER;

pub use crate::secrets::{FileSecretStore, SecretStore};

/// Reads the secret a STATIC catalog entry's `credential_ref` names (spec 4.5): the ref becomes a locator, the locator
/// goes to the configured backend. The value is a `Zeroizing<String>` and is never logged.
async fn read_static_secret(
    secrets: &dyn SecretStore,
    secret_ref: &SecretRef,
) -> Result<StoredSecret, SecretError> {
    let locator = SecretLocator::from_catalog_ref(secret_ref)?;
    secrets.get(&locator).await
}

/// The one mapping from a `SecretError` on a static entry to a response. `Unavailable` (the backend is down) answers
/// `503` with the body `secret_store_unavailable`; `NotFound`/`Denied` keep the long-standing generic
/// `502 "secret unavailable"`. The ref, the backend and the error detail go to the broker's log only (`opaque_error`).
pub(crate) fn secret_error_response(entry_id: &str, e: &SecretError) -> Response {
    match e {
        SecretError::Unavailable(detail) => {
            log_line(format!(
                "kubeclaw-broker: secret store unavailable for entry '{entry_id}': {detail}"
            ));
            coded_refusal(
                StatusCode::SERVICE_UNAVAILABLE,
                CODE_SECRET_STORE_UNAVAILABLE,
                "secret store unavailable",
            )
        }
        SecretError::NotFound | SecretError::Denied => opaque_error(
            StatusCode::BAD_GATEWAY,
            format!("secret store lookup failed for entry '{entry_id}': {e}"),
            "secret unavailable",
        ),
    }
}

/// A coded refusal (spec section 6, R-D): `{"error": "<fixed text>", "code": "<code>"}` as `application/json`. `text`
/// is fixed text, never request- or backend-derived; operator detail goes to the log. Reused by the internal write
/// endpoint and the dynamic-service routes.
pub(crate) fn coded_refusal(
    status: StatusCode,
    code: &'static str,
    text: &'static str,
) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::json!({"error": text, "code": code}).to_string(),
    )
        .into_response()
}

/// Writes one operator log line (stderr, and the test sink when installed); the same sink `opaque_error` uses.
fn log_line(line: String) {
    if let Some(sink) = LOG_LINES.get() {
        sink.lock().unwrap().push(line.clone());
    }
    eprintln!("{line}");
}

/// The one place `.redirect(Policy::none())` and `.no_proxy()` (spec E14)
/// are set for every outbound `reqwest::Client` this crate's proxy ever
/// dials upstream with. Both the shipped binary (`kubeclaw-broker.rs`'s
/// `main()`) and the integration test harness (`tests/proxy.rs`'s
/// `spawn_broker`) build their client starting from this, so there is
/// exactly one place either setting could be forgotten -- not two
/// independently hand-built clients that only agree because they were
/// written identically.
///
/// Returns a `ClientBuilder`, not a built `Client`: a caller that needs an
/// additional setting the production binary never should (the test
/// harness's `.danger_accept_invalid_certs(true)`, trusting only its own
/// freshly-minted self-signed cert) can still chain it before `.build()`.
///
/// Also installs `dns_filter::FilteringResolver` as this client's DNS
/// resolver (I10): every caller built from this starting point gets the
/// internal-range deny-list applied to DNS resolution, not just the
/// redirect/proxy settings above.
pub fn hardened_client_builder(
    internal_ranges: &[ipnet::Ipv4Net],
    api_server: Option<std::net::Ipv4Addr>,
) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .dns_resolver(std::sync::Arc::new(
            crate::dns_filter::FilteringResolver::new(internal_ranges.to_vec(), api_server),
        ))
}

/// Everything a running broker needs to serve a request. Constructed once
/// at startup and shared (via `Arc`) across every connection.
pub struct AppState {
    pub catalog: ServableCatalog,
    pub keyring: KeyRing,
    pub secrets: Arc<dyn SecretStore>,
    pub http: reqwest::Client,
    /// T5: the same deny-list inputs `main()` already computes for
    /// `into_servable` -- kept on `AppState` too so `connect.rs`'s
    /// per-resolved-address check runs at every CONNECT, not just at
    /// catalog load time.
    pub internal_ranges: Vec<ipnet::Ipv4Net>,
    pub api_server: Option<std::net::Ipv4Addr>,
    /// T4 fix round 1, item 3: the DNS resolution seam `connect.rs`'s
    /// `resolve_and_check` calls through, rather than
    /// `tokio::net::lookup_host` directly -- production always installs
    /// `connect::TokioResolver` (byte-for-byte the same lookup as before
    /// this seam existed); tests inject `connect::FixedResolver` to
    /// exercise a mixed-DNS-answer (some addresses denied, some not)
    /// without depending on real DNS.
    pub resolver: Arc<dyn crate::connect::Resolver>,
    /// T8: the per-entry concurrency cap `connect.rs`'s CONNECT handler
    /// enforces. Lives on `AppState`, not as a local to that module, so a
    /// real broker process shares exactly one set of counters across every
    /// connection -- a per-request or per-call instance would never
    /// actually cap anything.
    pub tunnel_concurrency: Arc<crate::connect::TunnelConcurrency>,
    /// T8: the idle timeout applied to an established tunnel's byte copy.
    /// Final review, finding #4: also bounds an established WebSocket
    /// pipe's byte copy (`websocket::handle`, D3 W4) -- the same field,
    /// not a second one, since both are the identical
    /// `connect::copy_with_idle_timeout` call with the identical "no max
    /// lifetime, idle timeout only" policy (W4/R92 mirrors T8 exactly).
    pub tunnel_idle_timeout: std::time::Duration,
    /// D3 W10: a SEPARATE counter map from `tunnel_concurrency` -- catalog
    /// entry ids are not proven unique across `Destination` kinds, so a
    /// shared map could under/over-count across a Tunnel and a WS-opted
    /// Host entry that happen to share an id. Same
    /// `connect::MAX_TUNNELS_PER_ENTRY` cap, a second independent instance.
    pub ws_concurrency: Arc<crate::connect::TunnelConcurrency>,
    /// Public CONNECT (docs/specs/2026-10-25-v2-https-proxy.md H9): a THIRD counter map, keyed `<entry-id>\n<sub>` and
    /// capped at `connect::MAX_PUBLIC_CONNECTS_PER_PRINCIPAL`; separate from `tunnel_concurrency` and `ws_concurrency` so
    /// the three key spaces can never alias.
    pub public_connect_concurrency: Arc<crate::connect::TunnelConcurrency>,
    /// D3 W16: the WS branch's own TLS trust store, built once at startup
    /// (`websocket::production_client_config()` in the shipped binary).
    /// Never the same object as anything `hardened_client_builder`
    /// configures -- this crate's `reqwest::Client` (`AppState.http`) has
    /// no rustls `ClientConfig` of its own to share; this is new,
    /// WS-only TLS-client state.
    pub ws_tls_config: Arc<rustls::ClientConfig>,
    /// Secret backends (docs/specs/2026-10-10-v2-secret-backends.md section 4.3/4.4): the dedicated client, deny-list
    /// inputs and boundary policy for `/s/<uuid>` dynamic services. `None` (test harnesses that never exercise the
    /// route) answers 404 for that path; the shipped binary always builds `Some`.
    pub dynamic: Option<Arc<crate::dynamic::DynamicEgress>>,
    /// Public egress (docs/specs/2026-10-24-v2-public-egress.md): the per-entry clients for `Destination::Public`. `None`
    /// (test harnesses that never exercise a public entry) or a missing entry client answers a public request with a 500
    /// opaque error -- never a fallback to `http`. The shipped binary always builds `Some`.
    pub public: Option<Arc<crate::public::PublicEgress>>,
}

/// Largest request body the credential proxy (the router fallback, `/s/<uuid>` dynamic egress included)
/// accepts: the 5 MiB blob cap plus multipart overhead. Applied to the fallback ONLY -- `/verify` keeps its own
/// (axum default 2 MiB JSON, plus `MAX_VERIFY_MESSAGE_BYTES`) cap.
pub const PROXY_MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/keys", get(keys_handler))
        .route("/keys.jwks", get(keys_jwks_handler))
        // Unauthenticated liveness/readiness probe target (deploy/base/broker.yaml).
        .route("/healthz", get(|| async { "ok" }))
        .route("/verify/:entry_id", post(verify_handler))
        .fallback(proxy_handler.layer(DefaultBodyLimit::max(PROXY_MAX_BODY_BYTES)))
        .with_state(state)
}

/// `GET /keys`: publishes the broker's verify-only key set (JWKS-style).
/// Deliberately unauthenticated — verification keys are public by
/// definition, so there is nothing an authentication check here would
/// protect. The NetworkPolicy that lets a T2 capability reach the broker at
/// all already scopes it to nothing else on this broker; this endpoint is
/// the one thing that trust tier is specifically meant to be able to fetch.
async fn keys_handler(State(state): State<Arc<AppState>>) -> Json<VerifyingKeyRing> {
    Json(state.keyring.verifying_only())
}

/// `GET /keys.jwks`: the same verify-only key ring as `/keys`, as a standard RFC 7517 JWK Set (Ed25519 keys, RFC
/// 8037) so JOSE libraries can consume it directly. Unauthenticated for the same reason as `/keys`.
async fn keys_jwks_handler(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    Json(state.keyring.verifying_only().to_jwks())
}

/// Spec §4.4's 1 MiB raw-body bound, plus slack for `basestring_template`'s
/// own literal text (the timestamp, separators) that the coordinator folds
/// in alongside the body before base64-encoding it into `message` -- not a
/// precise bound, just enough to refuse a wildly oversized request before
/// ever decoding it (base64 or HMAC), rather than relying solely on axum's
/// own 2 MiB default request-body limit.
const MAX_VERIFY_MESSAGE_BYTES: usize = 1_048_576 + 4_096;

#[derive(serde::Deserialize)]
struct VerifyRequest {
    message: String,   // base64, standard alphabet
    signature: String, // lowercase hex
}

#[derive(serde::Serialize)]
struct VerifyResponse {
    valid: bool,
}

/// `POST /verify/{entry_id}` (risk 97 gap-closure, V2/V14): the ONE new
/// thing this broker does other than relay-with-stamping. Computes
/// HMAC-SHA256 over `message` with the entry's own secret and compares
/// `signature` against it in constant time (via `hmac::Mac::verify_slice`,
/// backed by the `subtle` crate) -- returns a bare bool, NEVER the computed
/// digest and NEVER the secret.
///
/// Reachable only by the coordinator: reuses `verify_capability_token`
/// (same fail-closed discipline every other auth-required route gets --
/// unknown/expired/wrong-entry token all `Err` before this handler's own
/// body runs), THEN adds a second, code-level gate `verify_capability_token`
/// alone does not give: `claims.workload` must be exactly `"coordinator"`.
/// Matrix's equivalent precedent (`matrix-verify`) relies purely on
/// operational discipline (never grant that credential to a workload's
/// manifest); this route is strictly stronger, mirroring
/// `jobs::credential_ids`'s own independent-of-registration gate.
async fn verify_handler(
    State(state): State<Arc<AppState>>,
    Path(entry_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<VerifyRequest>,
) -> Response {
    // R-SW6: authenticate FIRST, using only the `entry_id` path string --
    // `verify_capability_token` never needs a resolved `CatalogEntry` to do
    // its job. Mirrors `proxy_handler`'s own convention (auth runs before
    // any `Destination`-kind-specific response is possible, see that
    // function's "Resolved before destination resolution below" comment):
    // without this ordering, an unauthenticated caller could distinguish
    // "id exists but isn't Verify-kind" (403, pre-auth) from "id is
    // Verify-kind" (401, since auth would run next) with zero credentials
    // -- reconnaissance about catalog topology available to anyone who can
    // reach the broker at all, not just a token holder. Only once BOTH the
    // token and the workload gate pass do we look up the entry at all.
    let claims = match verify_capability_token(&headers, &state.keyring, &entry_id) {
        Ok(c) => c,
        Err(refusal) => {
            audit_line(Actor::who(&refusal.actor), &entry_id, "verify", "denied", Some(refusal.reason));
            return refusal.response;
        }
    };
    if claims.workload != "coordinator" {
        audit_line(Who::of(&claims), &entry_id, "verify", "denied", Some(Reason::NotAdmitted));
        return opaque_error(
            StatusCode::FORBIDDEN,
            format!(
                "workload '{}' is not the coordinator; /verify is coordinator-only",
                claims.workload
            ),
            "not authorized",
        );
    }

    let Some(entry) = state.catalog.entries().iter().find(|e| e.id == entry_id) else {
        audit_line(Who::of(&claims), &entry_id, "verify", "denied", Some(Reason::NotAdmitted));
        return opaque_error(
            StatusCode::NOT_FOUND,
            format!("no catalog entry for id '{entry_id}'"),
            "not found",
        );
    };
    let Destination::Verify { .. } = &entry.destination else {
        audit_line(Who::of(&claims), &entry_id, "verify", "denied", Some(Reason::NotAdmitted));
        return opaque_error(
            StatusCode::FORBIDDEN,
            format!("entry '{entry_id}' is not a Verify-kind catalog entry"),
            "not a verify entry",
        );
    };

    if body.message.len() > MAX_VERIFY_MESSAGE_BYTES {
        audit_line(Who::of(&claims), &entry_id, "verify", "denied", Some(Reason::NotAdmitted));
        return opaque_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "entry '{entry_id}': verify message of {} bytes exceeds the maximum",
                body.message.len()
            ),
            "request too large",
        );
    }

    let secret_ref = entry
        .credential_ref
        .as_ref()
        .expect("schema requires credential_ref on every Verify entry");
    let secret = match read_static_secret(&*state.secrets, secret_ref).await {
        Ok(s) => s,
        Err(e) => {
            audit_line(Who::of(&claims), &entry_id, "verify", "denied", Some(Reason::NoCredential));
            return secret_error_response(&entry_id, &e);
        }
    };
    let message = match base64::engine::general_purpose::STANDARD.decode(&body.message) {
        Ok(m) => m,
        Err(_) => {
            audit_line(Who::of(&claims), &entry_id, "verify", "denied", Some(Reason::NotAdmitted));
            return opaque_error(
                StatusCode::BAD_REQUEST,
                "message is not valid base64",
                "message is not valid base64",
            );
        }
    };
    let signature = match hex_decode(&body.signature) {
        Ok(s) => s,
        Err(_) => {
            audit_line(Who::of(&claims), &entry_id, "verify", "denied", Some(Reason::NotAdmitted));
            return opaque_error(
                StatusCode::BAD_REQUEST,
                "signature is not valid hex",
                "signature is not valid hex",
            );
        }
    };

    // Constant-time: `Hmac::verify_slice` (the `hmac`/`subtle` crates)
    // compares the computed tag against `signature` without a data-
    // dependent early return, so a mismatch's *position* never leaks via
    // timing -- never compare the two byte strings with `==`/a manual loop
    // here. The outcome is folded into a bare bool before this function
    // returns anything; the computed digest itself is never retained,
    // logged, or placed in the response.
    let valid = Hmac::<Sha256>::new_from_slice(secret.value.as_bytes())
        .expect("HMAC accepts a key of any length")
        .chain_update(&message)
        .verify_slice(&signature)
        .is_ok();

    audit_line(Who::of(&claims), &entry_id, "verify", "allowed", None);
    Json(VerifyResponse { valid }).into_response()
}

/// No new dependency for hex decoding: `base64` is already a dependency for
/// the request's `message` field, and this is a 6-line decoder -- adding a
/// `hex` crate for one call site would fail the ladder's "can it be a few
/// lines" rung even though `hex` happens to already be resolved
/// transitively in `Cargo.lock` (promoting it would still add a new direct
/// dependency edge for something this short).
fn hex_decode(s: &str) -> Result<Vec<u8>, ()> {
    if !s.len().is_multiple_of(2) || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(());
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|_| ()))
        .collect()
}

/// True if any segment of `path`, after fully percent-decoding the path
/// (not segment-by-segment — decoding first is what catches a `%2f`-encoded
/// slash smuggling an extra segment past a naive per-segment check), is
/// exactly `..`. A segment merely *containing* `..` (`/v1/a..b`) is fine;
/// only an exact `..` segment means "go up a directory".
///
/// Decodes exactly once, deliberately — not in a loop until the output
/// stops changing. A compliant upstream also decodes percent-encoding
/// exactly once, so single-decoding here is what makes this check agree
/// with what the upstream will actually see; decode-until-stable would
/// reject doubly-encoded paths that are perfectly safe once the upstream
/// applies its own single decode.
pub(crate) fn has_dotdot_segment(path: &str) -> bool {
    let decoded = percent_encoding::percent_decode_str(path).decode_utf8_lossy();
    decoded.split('/').any(|segment| segment == "..")
}

/// Every line `opaque_error` has ever written, mirrored here for tests that
/// need to prove a secret never reached one. Not `#[cfg(test)]`: the
/// integration tests under `tests/` link this crate's compiled (non-test)
/// library, so a `cfg(test)` item would never exist for them to see.
/// Deliberately not OS-level stderr capture (e.g. `dup2`-ing fd 2) —
/// verified empirically that `cargo test`'s default output capture
/// intercepts `eprintln!` before it reaches the fd, so that approach always
/// observes an empty capture regardless of what actually ran.
#[doc(hidden)]
pub static LOG_LINES: std::sync::OnceLock<std::sync::Mutex<Vec<String>>> =
    std::sync::OnceLock::new();

/// The rule for every error path in this handler, present and future:
/// operator-useful detail — a wrapped error, a secret ref, a catalog id,
/// a host — goes to the server log; the client gets only a fixed, generic
/// `public_message` with nothing interpolated into it. The broker's whole
/// purpose is to reveal nothing it holds to a party with no credentials of
/// its own, and a distinctive error message ("no such secret", a JWT
/// library's internal error text, an upstream DNS failure) is reconnaissance
/// material about catalog topology even when it contains no secret value.
/// Route every new fallible branch through this rather than formatting `e`
/// straight into a response body.
///
/// `pub(crate)`: D3 Task 4's `websocket::handle` reuses this same opaque-
/// error discipline for its own error paths, rather than duplicating it.
pub(crate) fn opaque_error(
    status: StatusCode,
    log_detail: impl std::fmt::Display,
    public_message: &'static str,
) -> Response {
    let line = format!("kubeclaw-broker: {log_detail}");
    if let Some(sink) = LOG_LINES.get() {
        sink.lock().unwrap().push(line.clone());
    }
    eprintln!("{line}");
    (status, public_message).into_response()
}

/// Escapes the characters that would let attacker-influenced text
/// (`principal`, sourced from a JWT `sub` claim that `token.rs` places no
/// charset constraint on; or `dest`, sourced from an unauthenticated
/// caller's raw request path in a denial audit line) break the "one audit
/// line per request" invariant `audit_line` exists to guarantee (spec E11):
/// - a literal `\n`/`\r` in either field would let a single log call emit
///   what looks like a second, fully attacker-controlled record;
/// - a literal `=` or space would let a hostile value inject what looks
///   like extra `key=value` tokens on the *same* line (e.g. a principal of
///   `"alice entry=fake decision=allowed"`). `entry`/`dest`/`decision` are
///   trusted values the broker formats last, so today an injected pair
///   only ever trails the real ones rather than shadowing them -- but that
///   ordering is an undocumented contract a future field addition could
///   break. Escaping `=` and space makes the field unambiguous regardless
///   of where it falls in the line;
/// - a literal NUL (`\0`) reaching a line-oriented log consumer (many
///   truncate a record's visible text at the first NUL, C-string-style)
///   would let a hostile value hide everything the broker formats after
///   it -- `entry`/`dest`/`decision` included -- from whoever's reading.
///
/// Escapes the escape character itself first, so a value that legitimately
/// contains one of these two-character sequences (e.g. the literal text
/// `\n`) is never conflated with an escaped control character.
///
/// `pub(crate)`, not private: `connect.rs`'s `audit_tunnel` (T7) reuses this
/// exact escaping discipline for its own audit lines rather than
/// duplicating it -- a tunnel's `principal`/`dest` fields carry the same
/// line-injection risk (an attacker-influenced JWT `sub`, an unauthenticated
/// caller's raw CONNECT authority) that motivated this function here.
pub(crate) fn escape_for_audit_line(s: &str) -> String {
    // Escape the escape character first (see the doc comment above) so an
    // escape sequence produced below can never be forged by input that
    // already contains one. `=` and space keep their existing explicit
    // escapes. `\n`/`\r`/`\0` keep their existing named escapes so
    // long-standing assertions and log output stay readable and stable.
    // Every *other* control character -- a tab, or any other C0/C1 byte --
    // falls through to a generic `is_control()` catch-all instead of being
    // let through unescaped, so a consumer splitting an audit line on
    // arbitrary whitespace never sees an extra token.
    let s = s.replace('\\', "\\\\");
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '=' => out.push_str("\\="),
            ' ' => out.push_str("\\ "),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\0' => out.push_str("\\0"),
            c if c.is_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// One line per request that reached this point with a resolved catalog
/// entry (spec E11): principal, entry id, destination, and the decision —
/// never a body, never a token. Every request that resolves to a `Range`
/// entry gets one line regardless of outcome (`"allowed"` or `"denied"`);
/// a `Host` entry logs `"allowed"` always, and now (I10) also logs
/// `"denied"` for an internal-range deny-list hit -- via
/// `destination_denied_response`, shared by both the ways such a hit can be
/// caught (`FilteringResolver`, for a genuine hostname; the pre-dial
/// literal-IP check, for a configured address hyper-util's connector would
/// otherwise never hand to that resolver at all).
///
/// `"anonymous"` covers every case with no principal to report: a `Host`
/// entry with no `credential_ref` (no token needed at all), and a `Range`
/// denial before a token was ever verified (no token presented, or the one
/// presented didn't verify) -- there is no `Claims` to take a `sub` from in
/// either case.
///
/// `principal` and `dest` are escaped via `escape_for_audit_line` before
/// formatting; `entry_id` is operator-authored (a catalog id), never
/// request-controlled, so it isn't.
fn audit_line(who: Who<'_>, entry_id: &str, dest: &str, decision: &str, reason: Option<Reason>) {
    let principal = escape_for_audit_line(who.principal);
    let workload = escape_for_audit_line(who.workload);
    let dest_escaped = escape_for_audit_line(dest);
    let entry_escaped = escape_for_audit_line(entry_id);
    let reason_word = reason_word(reason);
    log_line(format!(
        "kubeclaw-broker: audit principal={principal} workload={workload} entry={entry_escaped} dest={dest_escaped} decision={decision} reason={reason_word}"
    ));
    if let Some(reason) = reason {
        crate::egress_report::report(entry_id, dest, reason, who);
    }
}

/// The decision of a `kind=public` audit line: `Allowed` always carries the upstream status; `Denied` is a policy or
/// deny-list refusal; `Error` is "admitted, but the upstream failed" (dial, TLS, timeout) and carries no status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PublicDecision {
    Allowed,
    Denied,
    Error,
}

impl PublicDecision {
    fn as_str(self) -> &'static str {
        match self {
            PublicDecision::Allowed => "allowed",
            PublicDecision::Denied => "denied",
            PublicDecision::Error => "error",
        }
    }
}

/// The text of a public-egress audit line (F7, 4.7): principal, entry id, host, port, decision, upstream status. A separate
/// function from `audit_line` so Range, Host and dynamic lines keep their exact format. There is deliberately NO parameter
/// for a path, query, header or body. `principal` and `host` are request-influenced and go through
/// `escape_for_audit_line`; `host` is truncated to 253 bytes (a DNS name's maximum) on a char boundary first; `entry_id` is
/// operator-authored. `host` is `-` when no valid name existed (a token failure, a malformed destination).
pub(crate) fn public_audit_text(
    who: Who<'_>,
    entry_id: &str,
    host: &str,
    port: Option<u16>,
    decision: PublicDecision,
    status: Option<u16>,
    reason: Option<Reason>,
) -> String {
    let mut end = host.len().min(253);
    while !host.is_char_boundary(end) {
        end -= 1;
    }
    let principal = escape_for_audit_line(who.principal);
    let workload = escape_for_audit_line(who.workload);
    let host = escape_for_audit_line(&host[..end]);
    let port = port.map_or_else(|| "-".to_string(), |p| p.to_string());
    let status = status.map_or_else(|| "-".to_string(), |s| s.to_string());
    format!(
        "kubeclaw-broker: audit principal={principal} workload={workload} entry={entry_id} kind=public host={host} port={port} decision={} status={status} reason={}",
        decision.as_str(),
        reason_word(reason)
    )
}

/// Logs [`public_audit_text`] through the existing sink (stderr and `LOG_LINES`). Exactly one call per public request.
pub(crate) fn public_audit_line(
    who: Who<'_>,
    entry_id: &str,
    host: &str,
    port: Option<u16>,
    decision: PublicDecision,
    status: Option<u16>,
    reason: Option<Reason>,
) {
    log_line(public_audit_text(who, entry_id, host, port, decision, status, reason));
    if let (Some(reason), Some(port)) = (reason, port) {
        crate::egress_report::report(entry_id, &crate::egress_report::host_port(host, port), reason, who);
    }
}

/// A `Proxy-Authorization` header is meant for a proxy hop, never for the third party behind a public entry: stripped on
/// top of `strip_inbound_auth_headers` (which already removes Host, the token and Authorization). Every other
/// tool-supplied header -- Cookie, X-Forwarded-*, Forwarded, Referer, custom ones -- passes through unchanged.
pub(crate) fn drop_proxy_authorization(headers: &mut HeaderMap) {
    headers.remove(header::PROXY_AUTHORIZATION);
}

/// Best-effort, unvalidated extraction of the leading `<ip>:<port>` segment
/// a `Range` request named, for a denial audit line only -- mirrors the
/// trimming `resolve_range_destination` does before it parses, without any
/// of the validation. Used when a request is denied before (or by)
/// destination resolution, so the audit trail can still answer "what did
/// this caller attempt to reach" even though the broker never treated that
/// attempt as a real, validated destination.
fn raw_range_target(upstream_path: &str) -> &str {
    let trimmed = upstream_path.strip_prefix('/').unwrap_or(upstream_path);
    trimmed.split_once('/').map_or(trimmed, |(seg, _)| seg)
}

/// What `verify_capability_token` hands back on refusal: the exact
/// `Response` to return (unchanged from what `proxy_handler` and
/// `websocket::handle` each built inline before this helper existed), plus
/// the principal to audit the denial with, if any `Claims` were ever
/// decoded. `None` for "no token presented" and "token didn't verify" --
/// there is no `Claims` to take a `sub` from in either case (same
/// "anonymous" fallback both call sites already used); `Some(claims.sub)`
/// for "verified but doesn't name this entry's credential".
///
/// Deliberately does NOT audit itself: which audit function the denial
/// goes through (`audit_line` vs. `connect`'s `audit_tunnel`) and what
/// destination string it names (`proxy_handler`'s raw requested range
/// target or static Host host:port vs. `websocket::handle`'s already-
/// resolved dial host) differ between call sites in ways this helper has
/// no business deciding -- see each call site's own comment. Both
/// `proxy_handler` and `websocket::handle` audit every denial this helper
/// produces for Host and Range entries; a Tunnel entry reaching
/// `proxy_handler` with a credential_ref is not audited here (a known,
/// narrow gap -- see the comment at that call site).
pub(crate) struct TokenRefusal {
    pub(crate) response: Response,
    /// The verified token's identity: `Some` only for "verified but doesn't name this entry's credential".
    pub(crate) actor: Option<Actor>,
    /// Why: `no_credential` (no token), `invalid_token`, or `not_admitted` (verified, not authorised for the entry).
    pub(crate) reason: Reason,
}

impl TokenRefusal {
    #[cfg(test)]
    fn principal(&self) -> Option<&str> {
        self.actor.as_ref().map(|a| a.principal.as_str())
    }
}

/// The capability-token verification shared, byte-for-byte, by
/// `proxy_handler` (ordinary HTTP requests, this file) and
/// `websocket::handle` (WS upgrades, websocket.rs): read `TOKEN_HEADER`,
/// verify it with `keyring.verify` -- a capability/broker token, NEVER a
/// tunnel token -- and confirm the verified claims name `entry_id`.
///
/// `connect::handle`'s CONNECT path verifies with `keyring.verify_tunnel`
/// instead (a structurally different, non-interchangeable `typ`) and does
/// NOT call this helper, so a tunnel token can never be accepted here and
/// a capability token can never open a tunnel through it.
// Same tradeoff as `stamp_credential` above: this runs once per
// auth-required request, and `TokenRefusal`'s `Response` is already ~128
// bytes on the happy path's stack regardless -- boxing it would move that
// cost to the heap for every call, not just the already-rare refusal path.
#[allow(clippy::result_large_err)]
pub(crate) fn verify_capability_token(
    headers: &HeaderMap,
    keyring: &KeyRing,
    entry_id: &str,
) -> Result<Claims, TokenRefusal> {
    let Some(token) = headers.get(TOKEN_HEADER).and_then(|v| v.to_str().ok()) else {
        return Err(TokenRefusal {
            response: (StatusCode::UNAUTHORIZED, "missing capability token").into_response(),
            actor: None,
            reason: Reason::NoCredential,
        });
    };
    let claims = match keyring.verify(token) {
        Ok(c) => c,
        Err(e) => {
            crate::metrics::token_rejected(&e);
            return Err(TokenRefusal {
                response: opaque_error(
                    StatusCode::UNAUTHORIZED,
                    format!("token verification failed: {e}"),
                    "invalid token",
                ),
                actor: None,
                reason: Reason::InvalidToken,
            });
        }
    };
    // Fail closed: a *valid* token is necessary but not sufficient -- it
    // must specifically name this catalog entry's credential id.
    if !claims.creds.iter().any(|c| c == entry_id) {
        crate::metrics::token_rejected_with("not_authorized");
        return Err(TokenRefusal {
            response: opaque_error(
                StatusCode::FORBIDDEN,
                format!(
                    "token for workload '{}' does not authorize credential '{}'",
                    claims.workload, entry_id
                ),
                "credential not authorized",
            ),
            actor: Some(Actor::of(&claims)),
            reason: Reason::NotAdmitted,
        });
    }
    Ok(claims)
}

/// Stamps `entry`'s credential onto `body`/`out_headers` per `entry.position`
/// (spec §5). Returns the client-facing `Response` to use, unchanged from
/// before this function was extracted, if any step fails -- a secret-store
/// lookup error, a `Basic`-position body missing its declared username
/// field, or an unencodable header value.
///
/// A single `Result` return, rather than each branch `return`ing straight
/// out of `proxy_handler`, is the whole point of this function existing:
/// `proxy_handler` has exactly one place that inspects the `Err` case (to
/// decide whether a Range-entry denial needs an audit line, spec E11), so a
/// future failure branch added inside here -- another credential position,
/// another secret-store error case -- automatically gets audited too. It
/// cannot be forgotten at a `return` site because there is no `return` site
/// left to forget it at.
// `Response` is ~128 bytes; boxing it would just move that cost onto the
// heap for a function that runs once per credentialled request and returns
// `Err` only on an already-rare failure path (secret store down, malformed
// request body, unencodable header) -- not worth the extra indirection.
//
// `pub(crate)`: D3 Task 4's `websocket::handle` reuses this for its own (always-empty-body) credential stamping; a
// websocket entry is limited at catalog load to header, named header and query, so the body positions never run there.
// `query` is the caller's raw query on entry and the query to send upstream on exit.
#[allow(clippy::result_large_err)]
pub(crate) async fn stamp_credential(
    entry: &CatalogEntry,
    secret_ref: &SecretRef,
    secrets: &dyn SecretStore,
    query: &mut Option<String>,
    body: &mut Bytes,
    out_headers: &mut HeaderMap,
) -> Result<(), Response> {
    // Check what we'd do with the secret *before* reading it — no branch
    // below should touch the secret store (and the plaintext it returns)
    // for a request that was never going to use the result.
    match &entry.position {
        CredentialPosition::Body { field } => {
            let secret = read_static_secret(secrets, secret_ref)
                .await
                .map_err(|e| secret_error_response(&entry.id, &e))?;
            // Parse as a form body, DISCARD any caller-supplied value for
            // the field we're about to stamp — otherwise a compromised
            // adapter picks its own client_secret and the stamping is
            // decorative — then insert the real secret and re-encode.
            // `form_urlencoded::parse` is infallible (lossy
            // percent-decoding, no error case), so there is no failure
            // branch here to route through `opaque_error`.
            let mut pairs: Vec<(String, String)> = form_urlencoded::parse(body)
                .into_owned()
                .filter(|(k, _)| k != field)
                .collect();
            pairs.push((field.clone(), secret.value.to_string()));
            let encoded = form_urlencoded::Serializer::new(String::new())
                .extend_pairs(&pairs)
                .finish();
            *body = Bytes::from(encoded);
            // The rewritten body is a different length than the one the
            // caller's stale Content-Length names; leaving it in place
            // truncates what the upstream reads (hyper stops at the
            // declared length). reqwest recomputes it from `body`.
            out_headers.remove(header::CONTENT_LENGTH);
        }
        CredentialPosition::Basic { username_field } => {
            // The username half is not secret (a client id, not a client
            // secret) and is supplied by the caller in the form body; only
            // the secret half comes from the store. Checked before the
            // secret-store read, same discipline as above.
            let Some((_, username)) = form_urlencoded::parse(body)
                .into_owned()
                .find(|(k, _)| k == username_field)
            else {
                return Err(opaque_error(
                    StatusCode::BAD_REQUEST,
                    format!(
                        "request body missing field '{username_field}' required by entry '{}'",
                        entry.id
                    ),
                    "request malformed",
                ));
            };
            let secret = read_static_secret(secrets, secret_ref)
                .await
                .map_err(|e| secret_error_response(&entry.id, &e))?;
            let encoded = base64::engine::general_purpose::STANDARD
                .encode(format!("{username}:{}", secret.value.as_str()));
            let value = HeaderValue::from_str(&format!("Basic {encoded}")).map_err(|_| {
                opaque_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!(
                        "basic credential for entry '{}' is not a valid header value",
                        entry.id
                    ),
                    "secret unavailable",
                )
            })?;
            out_headers.insert(header::AUTHORIZATION, value);
        }
        CredentialPosition::Header => {
            // The failure detail names the catalog's secret ref (operator
            // detail only, never the client's business); no secret *value*
            // is in play here regardless: this branch only runs when the
            // read itself failed.
            let secret = read_static_secret(secrets, secret_ref)
                .await
                .map_err(|e| secret_error_response(&entry.id, &e))?;
            let value = HeaderValue::from_str(&format!("Bearer {}", secret.value.as_str()))
                .map_err(|_| {
                    opaque_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!(
                            "secret for entry '{}' is not a valid header value",
                            entry.id
                        ),
                        "secret unavailable",
                    )
                })?;
            out_headers.insert(header::AUTHORIZATION, value);
        }
        CredentialPosition::NamedHeader { name } => {
            let secret = read_static_secret(secrets, secret_ref)
                .await
                .map_err(|e| secret_error_response(&entry.id, &e))?;
            position::put_header(out_headers, name, secret.value.as_str()).map_err(|why| {
                opaque_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("entry '{}': {why}", entry.id),
                    "secret unavailable",
                )
            })?;
        }
        CredentialPosition::Query { param } => {
            let secret = read_static_secret(secrets, secret_ref)
                .await
                .map_err(|e| secret_error_response(&entry.id, &e))?;
            *query = Some(position::stamp_query(
                query.as_deref(),
                param,
                secret.value.as_str(),
            ));
        }
        CredentialPosition::JsonBody { field } => {
            // Refuse a malformed request before the secret store is read (same discipline as `basic`).
            position::check_json_request(out_headers, body)
                .map_err(|why| json_refusal(&entry.id, why))?;
            let secret = read_static_secret(secrets, secret_ref)
                .await
                .map_err(|e| secret_error_response(&entry.id, &e))?;
            position::stamp_json_body(field, secret.value.as_str(), body, out_headers)
                .map_err(|why| json_refusal(&entry.id, why))?;
        }
    }
    Ok(())
}

fn json_refusal(entry_id: &str, why: position::JsonStampError) -> Response {
    opaque_error(
        StatusCode::BAD_REQUEST,
        format!("entry '{entry_id}': {}", why.0),
        "request malformed",
    )
}

/// I10: the one response a `Host` destination's internal-range denial ever
/// produces, however it was caught -- `FilteringResolver` denying every
/// address a genuine hostname resolved to, or the pre-dial literal-IP check
/// below denying a catalog entry whose configured host is already an IP
/// literal (hyper-util's `HttpConnector` skips the DNS resolver hook
/// entirely for a literal-IP host, so that shape of entry would otherwise
/// reach the deny-list check by neither path). Both callers share this
/// rather than each formatting their own audit line and response, so the
/// two can never drift apart.
fn destination_denied_response(
    who: Who<'_>,
    entry_id: &str,
    dial_host: &str,
    dial_port: u16,
    reason: Reason,
) -> Response {
    audit_line(
        who,
        entry_id,
        &crate::egress_report::host_port(dial_host, dial_port),
        "denied",
        Some(reason),
    );
    opaque_error(
        StatusCode::FORBIDDEN,
        format!(
            "entry '{entry_id}': destination '{dial_host}' is not allowed by the internal-range deny-list"
        ),
        "destination not allowed",
    )
}

/// RFC 9110 §7.6.1's hop-by-hop request headers, plus every
/// Sec-WebSocket-* header -- computed fresh per request (not a static
/// list) because `Connection` can additionally NAME further headers to
/// treat as hop-by-hop for this one message. W15: `proxy_handler` never
/// special-cased any of this before -- `Connection`/`Upgrade`/
/// `Sec-WebSocket-*` passed straight through to `out_headers` (only ever
/// stripped Host/TOKEN_HEADER/Authorization), which is what let a lenient
/// upstream's `101` reply leak an uncontrolled byte pipe on ANY Host entry,
/// opted into `websocket` or not. Used identically for the outbound
/// request (stripped from `out_headers`) and the upstream's response
/// (skipped in the response builder loop) -- one shared computation so the
/// two legs can never silently diverge.
///
/// `pub(crate)`: D3 fix round 1's `websocket::handle` reuses this exact
/// computation for its own non-101 relay's response-header filtering (W6:
/// "the same response header filtering as `proxy_handler`") rather than
/// duplicating it.
pub(crate) fn strip_hop_by_hop_and_ws_header_names(
    headers: &HeaderMap,
) -> std::collections::HashSet<HeaderName> {
    let mut names: std::collections::HashSet<HeaderName> = [
        header::CONNECTION,
        header::UPGRADE,
        HeaderName::from_static("keep-alive"),
        HeaderName::from_static("proxy-connection"),
        header::TE,
        header::TRAILER,
        header::TRANSFER_ENCODING,
    ]
    .into_iter()
    .collect();
    for (name, _) in headers.iter() {
        if name.as_str().starts_with("sec-websocket-") {
            names.insert(name.clone());
        }
    }
    if let Some(conn) = headers
        .get(header::CONNECTION)
        .and_then(|v| v.to_str().ok())
    {
        for token in conn.split(',') {
            if let Ok(named) = HeaderName::try_from(token.trim()) {
                names.insert(named);
            }
        }
    }
    names
}

/// The request-leg header prep shared, byte-for-byte, by `proxy_handler`
/// (this file) and `websocket::handle` (websocket.rs): a clone of the
/// inbound headers with `Host`, `TOKEN_HEADER` (never meant for an
/// upstream wire), and any client-supplied `Authorization` removed
/// unconditionally -- see this module's doc comment for why the workload's
/// own `Authorization` must never reach the upstream, let alone coexist
/// with the broker's stamped one.
///
/// Each caller applies its own further changes afterward. `proxy_handler`
/// additionally strips the hop-by-hop/`Sec-WebSocket-*` set via
/// `strip_hop_by_hop_and_ws_header_names` (W15); `websocket::handle` does
/// not call that at this point -- it is building a fresh handshake to the
/// upstream rather than relaying one transparently, so `Connection`/
/// `Upgrade`/`Sec-WebSocket-*` need to survive here.
pub(crate) fn strip_inbound_auth_headers(headers: &HeaderMap) -> HeaderMap {
    let mut out_headers = headers.clone();
    out_headers.remove(header::HOST);
    out_headers.remove(TOKEN_HEADER);
    out_headers.remove(header::AUTHORIZATION);
    out_headers
}

/// Builds the client-facing response for a non-101 upstream reply: copies every end-to-end header (dropping
/// hop-by-hop / `Sec-WebSocket-*` names and the framing headers) and STREAMS the body. Shared by the static-catalog
/// path (`proxy_handler`) and the dynamic-service path (`dynamic::handle`) so the two can never diverge on what an
/// upstream reply may carry back.
pub(crate) fn relay_upstream_response(resp: reqwest::Response) -> Response {
    let status = resp.status();
    let resp_headers = resp.headers().clone();
    let strip = strip_hop_by_hop_and_ws_header_names(&resp_headers);
    let mut builder = Response::builder().status(status);
    for (name, value) in resp_headers.iter() {
        if strip.contains(name) {
            continue;
        }
        // Skip framing headers: the streamed body below gets its own framing from axum/hyper.
        if name == header::CONTENT_LENGTH || name == header::TRANSFER_ENCODING {
            continue;
        }
        builder = builder.header(name.clone(), value.clone());
    }
    // Stream, don't buffer: this is what makes an SSE/streaming LLM response usable through the broker.
    let mut out = builder
        .body(Body::from_stream(
            futures_util::TryStreamExt::map_err(resp.bytes_stream(), |e| e.without_url()),
        ))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    // The one place "an upstream replied" is decided, for `kubeclaw_broker_requests_total`'s `ok` outcome.
    out.extensions_mut().insert(crate::metrics::UpstreamReplied);
    out
}

/// The metrics label for the entry a path resolves to: a catalog entry id (static `Catalog::route`), `dynamic` for a
/// `/s/<uuid>` request, else `none`. Never request-supplied text.
pub(crate) fn entry_label(state: &AppState, path: &str) -> String {
    if crate::dynamic::is_dynamic_path(path) {
        return crate::metrics::ENTRY_DYNAMIC.to_string();
    }
    state
        .catalog
        .route(path)
        .map_or_else(|| crate::metrics::ENTRY_NONE.to_string(), |(entry, _)| entry.id.clone())
}

/// The request-counting front door of the fallback proxy route; the decision logic is `proxy_inner`.
async fn proxy_handler(
    State(state): State<Arc<AppState>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let entry = entry_label(&state, uri.path());
    let resp = proxy_inner(State(state), method, uri, headers, body).await;
    crate::metrics::record_response(&entry, &resp);
    resp
}

async fn proxy_inner(
    State(state): State<Arc<AppState>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    // A body over `PROXY_MAX_BODY_BYTES` (or one that fails mid-read) is refused with the broker's opaque error
    // shape, not axum's default rejection text.
    let mut body = match body {
        Ok(b) => b,
        Err(rejection) => {
            let status = rejection.status();
            let public = if status == StatusCode::PAYLOAD_TOO_LARGE {
                "request too large"
            } else {
                "bad request body"
            };
            return opaque_error(
                status,
                format!("proxy request body refused: {rejection}"),
                public,
            );
        }
    };
    // `/s/<uuid>[/...]` is the dynamic-service route, authorised only by a coordinator-signed descriptor in the token.
    // Handled here (the router fallback) rather than as an axum route so the raw, undecoded path reaches
    // `dynamic::handle`. The static catalog id `s` is reserved (startup refuses it), so nothing is shadowed.
    if crate::dynamic::is_dynamic_path(uri.path()) {
        return crate::dynamic::handle(state, method, uri, headers, body).await;
    }
    let Some((entry, upstream_path)) = state.catalog.route(uri.path()) else {
        return (StatusCode::NOT_FOUND, "no catalog entry for this path").into_response();
    };

    // Reject path traversal before any upstream connection is attempted —
    // see the module-level doc comment. This must happen before auth so a
    // hostile path never even reaches token verification.
    if has_dotdot_segment(&upstream_path) {
        return (StatusCode::BAD_REQUEST, "path traversal is not allowed").into_response();
    }

    // Strip unconditionally, first. A credentialled route below replaces
    // Authorization with the real secret; a passthrough route leaves it
    // removed. Either way the workload's own Authorization header never
    // reaches the upstream, and it never coexists with the broker's
    // stamped one.
    let mut out_headers = strip_inbound_auth_headers(&headers);

    // W15: close the leaked-101 path independently of whether this
    // request also satisfies the new WS branch's own gate (lib.rs) --
    // see strip_hop_by_hop_and_ws_header_names's doc comment.
    for name in strip_hop_by_hop_and_ws_header_names(&out_headers) {
        out_headers.remove(&name);
    }

    // Verification is gated by auth_required(), not by credential_ref --
    // see the module doc. Resolved before destination resolution below, so
    // an unauthenticated caller never learns anything about an approved
    // range (which addresses/ports it covers) from the shape of the error.
    //
    // `is_range_entry` also scopes the denial audit lines below it (spec
    // E11, coordinator ruling on Tasks 2+3 fix round 1) that run *after*
    // destination resolution (resolve_range_destination's own failure,
    // stamp_credential's failure): a containment feature's denials there
    // are the security-relevant events an operator needs ("did anything
    // try to reach the database"), so every Range-entry request gets an
    // audit line regardless of outcome, while the Host path there is
    // covered by its own denial audit lines elsewhere (the literal-IP
    // deny-list check, the leaked-101 check).
    //
    // The token-verification denial immediately below is NOT scoped by
    // `is_range_entry` (R-G1-1 follow-up, fixing a gap the refactor in
    // d21aff74 surfaced): a Host entry's missing/invalid/expired/wrong-
    // entry token is just as much a security-relevant denial as a Range
    // entry's, and every *other* Host-path denial already gets an audit
    // line (the literal-IP check, the leaked-101 check) -- a silent
    // exception specifically for a bad token was an asymmetry, not a
    // deliberate design choice.
    let is_range_entry = matches!(entry.destination, Destination::Range { .. });
    let mut actor: Option<Actor> = None;
    if entry.auth_required() {
        match verify_capability_token(&headers, &state.keyring, &entry.id) {
            Ok(claims) => actor = Some(Actor::of(&claims)),
            Err(refusal) => {
                // `dial_host`/`dial_port` aren't resolved yet (destination
                // resolution runs after auth, below) -- a Host entry's
                // audit `dest` is read straight off its static
                // `entry.destination`, in the same "host:port" vocabulary
                // every other Host audit line in this function already
                // uses (`destination_denied_response`, the leaked-101
                // line, the "allowed" line). A `Tunnel`-shaped entry can
                // only reach this far if it also sets `credential_ref`
                // (unusual -- Tunnel's own refusal, with no audit line
                // either, happens in the destination-resolution match
                // below); left un-audited here, matching its pre-existing
                // behavior, since fixing that is a separate, broader gap
                // this ruling didn't ask for.
                let dest = match &entry.destination {
                    Destination::Range { .. } => Some(raw_range_target(&upstream_path).to_string()),
                    Destination::Host { host, port } => Some(format!("{host}:{port}")),
                    Destination::Tunnel { .. } => None,
                    // Never reaches a dial step; see the match below.
                    Destination::Verify { .. } => None,
                    // Never parsed before auth (an unauthenticated caller must not probe the host list): host=- port=-.
                    // This arm emits its own line and returns no `dest`, so `audit_line` is never used for a public entry.
                    Destination::Public { .. } => {
                        public_audit_line(
                            Actor::who(&refusal.actor),
                            &entry.id,
                            "-",
                            None,
                            PublicDecision::Denied,
                            None,
                            Some(refusal.reason),
                        );
                        None
                    }
                    // `route` never returns a Tcp entry; nothing to audit here.
                    Destination::Tcp { .. } => None,
                };
                if let Some(dest) = dest {
                    audit_line(Actor::who(&refusal.actor), &entry.id, &dest, "denied", Some(refusal.reason));
                }
                return refusal.response;
            }
        }
    }

    // Resolve the actual dial destination: static for Host, parsed and
    // validated from the request path for Range (spec E3/E5/E7). Run after
    // auth, never before -- see the module doc and the comment above.
    let (dial_host, dial_port, upstream_path) = match &entry.destination {
        Destination::Host { host, port } => (host.clone(), *port, upstream_path),
        Destination::Range { .. } => match entry.resolve_range_destination(&upstream_path) {
            Ok((addr, port, rest)) => (addr.to_string(), port, rest),
            Err(e) => {
                audit_line(
                    Actor::who(&actor),
                    &entry.id,
                    raw_range_target(&upstream_path),
                    "denied",
                    Some(Reason::NotAdmitted),
                );
                return opaque_error(
                    StatusCode::FORBIDDEN,
                    format!("entry '{}': destination rejected: {e:?}", entry.id),
                    "destination not allowed",
                );
            }
        },
        // A `Tunnel` entry is never reachable over ordinary HTTP -- its
        // whole point is a byte-opaque CONNECT pipe with its own,
        // parallel handler (Task 3, T3), which intercepts it before
        // `proxy_handler` ever routes. Until that handler exists, refuse
        // rather than dial a bogus destination.
        Destination::Tunnel { .. } => {
            return opaque_error(
                StatusCode::FORBIDDEN,
                format!(
                    "entry '{}': is a Tunnel destination, not reachable via ordinary HTTP",
                    entry.id
                ),
                "destination not allowed",
            );
        }
        // A `Verify` entry has no upstream at all -- its whole point is
        // local HMAC computation inside `verify_handler`, which intercepts
        // it (by route, not by catalog id) before `proxy_handler` is ever
        // reached for the ordinary `/<id>/<path>` path. Refuse rather than
        // fall through to a dial attempt against nothing.
        Destination::Verify { .. } => {
            return opaque_error(
                StatusCode::FORBIDDEN,
                format!(
                    "entry '{}': is a Verify destination, not reachable via ordinary HTTP",
                    entry.id
                ),
                "destination not allowed",
            );
        }
        // A public entry is served entirely by `public::handle` and NEVER falls through to the Host dial below: that path
        // uses `state.http`, which has no private-space deny-list. Every public denial/error is audited inside `handle`
        // (`is_range_entry` is false for Public, and a public entry has no credential_ref so `stamp_credential` never runs).
        Destination::Public { .. } => {
            return crate::public::handle(
                &state,
                entry,
                actor,
                method,
                uri.query(),
                &upstream_path,
                out_headers,
                body,
            )
            .await;
        }
        // `Catalog::route` never returns a `Tcp` entry (CONNECT only), so this is unreachable in production; answer like an
        // unknown id rather than dial or panic.
        Destination::Tcp { .. } => {
            return (StatusCode::NOT_FOUND, "no catalog entry for this path").into_response();
        }
    };

    // I10: hyper-util's `HttpConnector` skips the DNS resolver hook
    // entirely whenever a request's host is already an IP literal (checked
    // against the actual hyper-util 0.1.20 source: "If the host is already
    // an IP addr ... skip resolving the dns"), so `FilteringResolver` never
    // sees a `Host` entry configured with a literal address -- the
    // deny-list must be checked here too, before any credential is stamped
    // or a dial attempted. Scoped to `Host` only: a `Range` entry's
    // resolved address is already guaranteed non-denied by
    // `validate_ranges` at catalog-load time (its whole declared CIDR can
    // never overlap the deny-list), and a `Tunnel` entry already returned
    // above.
    if matches!(entry.destination, Destination::Host { .. }) {
        if let Some(true) = crate::dns_filter::literal_host_denied(
            &dial_host,
            &state.internal_ranges,
            state.api_server,
        ) {
            return destination_denied_response(Actor::who(&actor), &entry.id, &dial_host, dial_port, crate::egress_report::literal_denial_reason(&dial_host));
        }
    }

    let mut query: Option<String> = uri.query().map(str::to_owned);
    if let Some(secret_ref) = &entry.credential_ref {
        // All of this block's failure branches funnel through this single
        // `Err(Response)` exit below, rather than each `return`ing directly
        // -- see `stamp_credential`'s doc comment for why (spec E11: a
        // Range entry that reaches here has already passed token
        // verification and the CIDR/port check, so a failure here is still
        // a security-relevant event that needs an audit line).
        if let Err(resp) = stamp_credential(
            entry,
            secret_ref,
            &*state.secrets,
            &mut query,
            &mut body,
            &mut out_headers,
        )
        .await
        {
            if is_range_entry {
                audit_line(
                    Actor::who(&actor),
                    &entry.id,
                    &format!("{dial_host}:{dial_port}"),
                    "denied",
                    Some(Reason::NoCredential),
                );
            }
            return resp;
        }
    }
    // else: no credential_ref. Nothing was read from the secret store, and
    // nothing beyond the strip above happens to Authorization. A `Host`
    // entry here is a true passthrough (no token was required either); a
    // `Range` entry here still required a token above, just no secret.

    // I10: the "allowed" audit line used to fire here, unconditionally,
    // before the dial was even attempted -- that was fine as long as
    // nothing past this point could still deny the request. Once
    // `FilteringResolver` could deny a genuine-hostname `Host` entry from
    // *inside* `.send().await` (below), logging "allowed" here as well
    // produced two, contradictory audit lines for one request (one
    // "allowed", one "denied"). So this now only logs on an actual
    // response (`Ok(resp)` below) -- an ordinary upstream failure gets one
    // "error" line (egress events, cycle E1; it used to get none), and a
    // resolver/literal-IP denial gets exactly one line, "denied", never
    // preceded by a spurious "allowed".

    // Reattach the query string (if any): the caller's verbatim unless a `query` position stamped it. Routing and the
    // traversal check above both operate on `uri.path()`/`upstream_path`
    // only, never on the query — a `..` inside a query string can't smuggle
    // past the segment check because it never becomes part of `upstream_path`,
    // and reqwest/url only apply dot-segment normalization to the path
    // component, never to the query that follows `?`.
    let mut upstream_url = format!(
        "{}://{}:{}{}",
        entry.scheme, dial_host, dial_port, upstream_path
    );
    if let Some(query) = query.as_deref() {
        upstream_url.push('?');
        upstream_url.push_str(query);
    }
    let upstream_req = state
        .http
        .request(method, upstream_url)
        .headers(out_headers)
        .body(body);

    match upstream_req.send().await {
        Ok(resp) => {
            let status = resp.status();
            if status == StatusCode::SWITCHING_PROTOCOLS {
                // W15: proxy_handler has no upgrade machinery (it already
                // consumed the workload's request body as Bytes, so
                // hyper::upgrade::on has nothing left to take) -- relaying
                // a 101 here would produce exactly the broken,
                // not-actually-hijacked connection the design research
                // describes. A genuine WS handshake is handled entirely by
                // the separate `websocket` branch in `BrokerService::call`;
                // anything that reaches this function is either not a WS
                // request at all, or failed that branch's own gate --
                // either way, a 101 here is always a denial-shaped event,
                // never a response to relay.
                //
                // Fix round 2 (quality review finding 1): this check -- and
                // its "denied" audit line -- must run *before* the
                // unconditional "allowed" line below, not after. Logging
                // "allowed" first and then "denied" here reproduced the
                // exact contradictory-audit-lines bug the I10 comment a few
                // lines up (on the literal-IP/resolver-denial checks) was
                // written to eliminate: one request must produce exactly
                // one decision line, never both.
                audit_line(
                    Actor::who(&actor),
                    &entry.id,
                    &format!("{dial_host}:{dial_port}"),
                    "denied",
                    Some(Reason::UpstreamError),
                );
                return opaque_error(
                    StatusCode::BAD_GATEWAY,
                    format!(
                        "entry '{}': upstream replied 101 Switching Protocols on the non-upgrade path",
                        entry.id
                    ),
                    "upstream request failed",
                );
            }
            audit_line(
                Actor::who(&actor),
                &entry.id,
                &format!("{dial_host}:{dial_port}"),
                "allowed",
                None,
            );
            relay_upstream_response(resp)
        }
        Err(e) => {
            if crate::dns_filter::is_resolver_denied(&e) {
                // I10: every resolved address for this dial was rejected
                // by the internal-range deny-list (or every answer was
                // non-IPv4) -- a security-relevant denial, not an
                // ordinary upstream failure, so it gets the same
                // audit-line treatment every other denial in this
                // function does (spec E11's own reasoning).
                destination_denied_response(Actor::who(&actor), &entry.id, &dial_host, dial_port, crate::egress_report::send_error_reason(&e))
            } else {
                audit_line(
                    Actor::who(&actor),
                    &entry.id,
                    &format!("{dial_host}:{dial_port}"),
                    "error",
                    Some(crate::egress_report::send_error_reason(&e)),
                );
                opaque_error(
                    StatusCode::BAD_GATEWAY,
                    // reqwest's Display embeds the full URL, query (and so a query-position secret) included.
                    format!(
                        "upstream request to entry '{}' failed: {}",
                        entry.id,
                        e.without_url()
                    ),
                    "upstream request failed",
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::CredentialId;

    #[test]
    fn escape_for_audit_line_escapes_every_line_breaking_character() {
        assert_eq!(escape_for_audit_line("plain"), "plain");
        assert_eq!(escape_for_audit_line("a\\b"), "a\\\\b");
        assert_eq!(escape_for_audit_line("a\nb"), "a\\nb");
        assert_eq!(escape_for_audit_line("a\rb"), "a\\rb");
        assert_eq!(escape_for_audit_line("a=b"), "a\\=b");
        assert_eq!(escape_for_audit_line("a b"), "a\\ b");
        // A NUL reaching a line-oriented log consumer would otherwise
        // truncate everything after it (many such consumers stop at the
        // first NUL, C-string-style) -- hiding the trusted entry/dest/
        // decision fields `audit_line` appends after `principal`.
        assert_eq!(escape_for_audit_line("a\0b"), "a\\0b");
        // Escaping the escape character itself first means a value that
        // legitimately contains the literal two-character text "\n" isn't
        // conflated with an escaped real newline.
        assert_eq!(escape_for_audit_line("a\\nb"), "a\\\\nb");
    }

    #[test]
    fn escape_for_audit_line_escapes_every_control_character_generically() {
        // A tab isn't one of the explicitly-named escapes (\n, \r, \0) but
        // is still a control character a whitespace-splitting consumer
        // would misread as a field separator -- the generic
        // `char::is_control()` fallback must still catch it.
        assert_eq!(escape_for_audit_line("a\tb"), "a\\x09b");
        // Another arbitrary C0 control byte (0x01, SOH), to confirm the
        // fallback isn't just special-cased for tab.
        assert_eq!(escape_for_audit_line("a\x01b"), "a\\x01b");
    }

    #[test]
    fn bare_dotdot_segment_is_detected() {
        assert!(has_dotdot_segment("/../secret"));
        assert!(has_dotdot_segment("/v1/../secret"));
    }

    #[test]
    fn percent_encoded_dotdot_is_detected_case_insensitively() {
        assert!(has_dotdot_segment("/%2e%2e/secret"));
        assert!(has_dotdot_segment("/%2E%2E/secret"));
        assert!(has_dotdot_segment("/%2e%2E/secret"));
    }

    #[test]
    fn a_slash_smuggled_inside_a_percent_encoded_segment_is_detected() {
        // "a%2f..%2fsecret" is one raw segment (no literal '/') but decodes
        // to "a/../secret" — three segments, the middle one exactly "..".
        // Decoding must happen before splitting, not after, to catch this.
        assert!(has_dotdot_segment("/a%2f..%2fsecret"));
    }

    #[test]
    fn dotdot_as_a_substring_of_a_segment_is_allowed() {
        assert!(!has_dotdot_segment("/v1/a..b"));
        assert!(!has_dotdot_segment("/v1/messages"));
        assert!(!has_dotdot_segment("/..."));
    }

    #[test]
    fn hop_by_hop_and_ws_header_names_covers_the_fixed_list_and_connection_named_extras() {
        let mut headers = HeaderMap::new();
        // Fix round 2 (quality review finding 2): "X-Custom" is
        // deliberately mixed-case here, not "x-custom" -- `HeaderName`'s
        // own `TryFrom<&str>` normalizes casing when parsing a
        // `Connection`-named token (verified independently by the
        // reviewer), so this exercises that case-insensitivity directly
        // rather than resting on it going untested.
        headers.insert(
            header::CONNECTION,
            HeaderValue::from_static("X-Custom, upgrade"),
        );
        headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
        headers.insert(
            HeaderName::from_static("sec-websocket-key"),
            HeaderValue::from_static("abc"),
        );
        headers.insert(
            HeaderName::from_static("x-custom"),
            HeaderValue::from_static("v"),
        );
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );

        let strip = strip_hop_by_hop_and_ws_header_names(&headers);
        assert!(strip.contains(&header::CONNECTION));
        assert!(strip.contains(&header::UPGRADE));
        assert!(strip.contains(&HeaderName::from_static("sec-websocket-key")));
        assert!(
            strip.contains(&HeaderName::from_static("x-custom")),
            "a header named inside Connection's value must also be stripped"
        );
        assert!(
            !strip.contains(&header::CONTENT_TYPE),
            "an ordinary header not named by Connection and not hop-by-hop must survive"
        );
    }

    fn token_header_map(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static(TOKEN_HEADER),
            HeaderValue::from_str(token).unwrap(),
        );
        headers
    }

    #[test]
    fn verify_capability_token_accepts_a_valid_token_naming_the_entry() {
        let ring = KeyRing::generate("k1");
        let token = ring
            .mint(
                "tool-abc",
                "user:alice",
                &[CredentialId("anthropic".into())],
                std::time::Duration::from_secs(60),
            )
            .unwrap();
        let claims = verify_capability_token(&token_header_map(&token), &ring, "anthropic")
            .unwrap_or_else(|_| panic!("a valid token naming this entry must verify"));
        assert_eq!(claims.sub, "user:alice");
    }

    #[test]
    fn verify_capability_token_refuses_a_missing_token() {
        let ring = KeyRing::generate("k1");
        let refusal = verify_capability_token(&HeaderMap::new(), &ring, "anthropic")
            .expect_err("no token header must be refused");
        assert_eq!(refusal.response.status(), StatusCode::UNAUTHORIZED);
        // No `Claims` was ever decoded -- nothing to audit with as a
        // principal.
        assert_eq!(refusal.principal(), None);
    }

    #[test]
    fn verify_capability_token_refuses_an_invalid_token() {
        let ring = KeyRing::generate("k1");
        let refusal = verify_capability_token(&token_header_map("not-a-jwt"), &ring, "anthropic")
            .expect_err("a malformed token must be refused");
        assert_eq!(refusal.response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(refusal.principal(), None);
    }

    #[test]
    fn verify_capability_token_refuses_an_expired_token() {
        let ring = KeyRing::generate("k1");
        let token = ring
            .mint(
                "tool-abc",
                "user:alice",
                &[CredentialId("anthropic".into())],
                std::time::Duration::from_secs(0),
            )
            .unwrap();
        // Give the clock a moment to pass `exp` (truncated to whole
        // seconds by `mint`, so `0` can still verify in the same second it
        // was minted without this).
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let refusal = verify_capability_token(&token_header_map(&token), &ring, "anthropic")
            .expect_err("an expired token must be refused");
        assert_eq!(refusal.response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(refusal.principal(), None);
    }

    #[test]
    fn verify_capability_token_refuses_a_token_naming_a_different_entry() {
        let ring = KeyRing::generate("k1");
        let token = ring
            .mint(
                "tool-abc",
                "user:alice",
                &[CredentialId("other-entry".into())],
                std::time::Duration::from_secs(60),
            )
            .unwrap();
        let refusal = verify_capability_token(&token_header_map(&token), &ring, "anthropic")
            .expect_err("a token not naming this entry must be refused");
        assert_eq!(refusal.response.status(), StatusCode::FORBIDDEN);
        // A `Claims` *was* decoded here (the signature/typ/expiry all
        // checked out) -- unlike the missing/invalid cases above, the
        // caller has a real principal to audit the denial with.
        assert_eq!(refusal.principal(), Some("user:alice"));
    }

    #[test]
    fn verify_capability_token_refuses_a_tunnel_token_even_when_it_names_the_entry() {
        // Positive control for the tunnel/capability boundary: a token
        // minted via `mint_tunnel` (typ "tunnel") must not verify here --
        // `verify_capability_token` calls `keyring.verify`, which requires
        // typ "broker", never `verify_tunnel`.
        let ring = KeyRing::generate("k1");
        let token = ring
            .mint_tunnel(
                "tool-abc",
                "user:alice",
                &[CredentialId("anthropic".into())],
                std::time::Duration::from_secs(60),
            )
            .unwrap();
        let refusal = verify_capability_token(&token_header_map(&token), &ring, "anthropic")
            .expect_err("a tunnel token must never verify as a capability token");
        assert_eq!(refusal.response.status(), StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn strip_inbound_auth_headers_removes_host_token_and_authorization_only() {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("upstream.example"));
        headers.insert(
            HeaderName::from_static(TOKEN_HEADER),
            HeaderValue::from_static("secret-token"),
        );
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer client-supplied"),
        );
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );

        let out = strip_inbound_auth_headers(&headers);
        assert!(!out.contains_key(header::HOST));
        assert!(!out.contains_key(HeaderName::from_static(TOKEN_HEADER)));
        assert!(!out.contains_key(header::AUTHORIZATION));
        // Positive control: an ordinary header untouched by this helper
        // survives.
        assert!(out.contains_key(header::CONTENT_TYPE));
    }

    #[test]
    fn public_audit_text_format_is_exact_and_has_no_slot_for_a_path_or_query() {
        let allowed = public_audit_text(Who { principal: "user:alice", workload: "job-1", turn: "" }, "web-public", "api.example.org", Some(443), PublicDecision::Allowed, Some(200), None);
        assert_eq!(
            allowed,
            "kubeclaw-broker: audit principal=user:alice workload=job-1 entry=web-public kind=public host=api.example.org port=443 decision=allowed status=200 reason=-"
        );
        let denied = public_audit_text(Who::ANON, "web-public", "-", None, PublicDecision::Denied, None, Some(Reason::NotAdmitted));
        assert_eq!(
            denied,
            "kubeclaw-broker: audit principal=anonymous workload=- entry=web-public kind=public host=- port=- decision=denied status=- reason=not_admitted"
        );
        let error = public_audit_text(Who::named("p"), "e", "h.example.org", Some(8443), PublicDecision::Error, None, Some(Reason::DialFailed));
        assert!(error.ends_with("host=h.example.org port=8443 decision=error status=- reason=dial_failed"), "{error}");
    }

    #[test]
    fn public_audit_text_escapes_a_hostile_principal_and_host_and_truncates_the_host() {
        let line = public_audit_text(Who::named("alice entry=fake decision=allowed"), "e", "a=b c\nd", Some(1), PublicDecision::Denied, None, None);
        assert_eq!(line.lines().count(), 1, "one line per request: {line:?}");
        assert!(line.contains("principal=alice\\ entry\\=fake\\ decision\\=allowed workload=- entry=e "), "{line}");
        assert!(line.contains("host=a\\=b\\ c\\nd "), "{line}");
        let long = "a".repeat(300);
        let line = public_audit_text(Who::named("p"), "e", &long, Some(1), PublicDecision::Allowed, Some(200), None);
        assert!(line.contains(&format!("host={} ", "a".repeat(253))) && !line.contains(&"a".repeat(254)), "{line}");
        // Truncation never splits a multi-byte character (253 is odd, "é" is two bytes).
        let multi = public_audit_text(Who::named("p"), "e", &"é".repeat(200), None, PublicDecision::Error, None, None);
        assert!(multi.contains(&format!("host={} ", "é".repeat(126))), "{multi}");
    }

    #[test]
    fn audit_line_format_is_pinned() {
        // Range, Host and verify lines share this format (cycle E1: `workload=` after the principal, `reason=` last);
        // public lines are a separate function (F7).
        LOG_LINES.get_or_init(|| std::sync::Mutex::new(Vec::new()));
        audit_line(Who::named("fmt-principal"), "fmt-entry", "10.0.0.1:80", "allowed", None);
        audit_line(Who { principal: "fmt-p2", workload: "job-7", turn: "t1" }, "fmt-entry2", "10.0.0.1:80", "denied", Some(Reason::DenyList));
        let logged = LOG_LINES.get().unwrap().lock().unwrap().join("\n");
        assert!(
            logged.contains("kubeclaw-broker: audit principal=fmt-principal workload=- entry=fmt-entry dest=10.0.0.1:80 decision=allowed reason=-"),
            "{logged}"
        );
        assert!(
            logged.contains("kubeclaw-broker: audit principal=fmt-p2 workload=job-7 entry=fmt-entry2 dest=10.0.0.1:80 decision=denied reason=deny_list"),
            "{logged}"
        );
    }

    #[test]
    fn the_audit_line_carries_reason_and_workload() {
        LOG_LINES.get_or_init(|| std::sync::Mutex::new(Vec::new()));
        let who = Who { principal: "reason-p", workload: "wl evil\nentry=fake", turn: "" };
        audit_line(who, "reason-entry", "h.test:443", "denied", Some(Reason::NotAdmitted));
        let logged = LOG_LINES.get().unwrap().lock().unwrap().clone();
        let line = logged.iter().find(|l| l.contains("principal=reason-p ")).expect("line logged");
        assert!(line.contains(" workload=wl\\ evil\\nentry\\=fake "), "workload is escaped: {line}");
        assert!(line.ends_with("decision=denied reason=not_admitted"), "{line}");
        assert_eq!(line.lines().count(), 1);
        audit_line(Who::named("entry-esc"), "e x=1\nfake", "h.test:443", "denied", Some(Reason::DenyList));
        let logged = LOG_LINES.get().unwrap().lock().unwrap().clone();
        let line = logged.iter().find(|l| l.contains("principal=entry-esc ")).unwrap();
        assert!(line.contains(" entry=e\\ x\\=1\\nfake dest="), "{line}");
    }

    #[test]
    fn public_requests_strip_proxy_authorization_and_keep_cookie() {
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("host", "broker"),
            ("x-kubeclaw-token", "tok"),
            ("authorization", "Bearer client"),
            ("proxy-authorization", "Basic abc"),
            ("cookie", "a=b"),
            ("x-forwarded-for", "1.2.3.4"),
            ("forwarded", "for=1.2.3.4"),
            ("referer", "http://internal/"),
            ("x-custom", "c"),
        ] {
            headers.insert(HeaderName::from_static(name), HeaderValue::from_static(value));
        }
        let mut out = strip_inbound_auth_headers(&headers);
        drop_proxy_authorization(&mut out);
        for gone in ["host", "x-kubeclaw-token", "authorization", "proxy-authorization"] {
            assert!(!out.contains_key(gone), "{gone} must not reach a public host");
        }
        for kept in ["cookie", "x-forwarded-for", "forwarded", "referer", "x-custom"] {
            assert!(out.contains_key(kept), "{kept} passes through unchanged (spec 4.4)");
        }
    }
}

/// `POST /verify/{entry_id}` tests, built in-process against the real
/// `Router` (`build_router`) via `tower::ServiceExt::oneshot` -- no real
/// TCP socket needed (unlike `crates/broker/tests/proxy.rs`'s spawned-
/// server integration suite), since the handler itself has no upstream to
/// dial. Exercises the real `AppState`/`KeyRing`/`FileSecretStore`,
/// nothing mocked.
#[cfg(test)]
mod verify_handler_tests {
    use super::*;
    use crate::catalog::{Catalog, CredentialId};
    use crate::token::KeyRing;
    use axum::body::Body as ReqBody;
    use axum::http::Request;
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    use std::time::Duration;
    use tower::ServiceExt;

    fn verify_catalog_json(
        entry_id: &str,
        secret_name: &str,
        secret_key: &str,
    ) -> serde_json::Value {
        serde_json::json!({
            "entries": [{
                "id": entry_id,
                "algorithm": "hmac_sha256",
                "credential_ref": { "kind": "Secret", "name": secret_name, "key": secret_key }
            }]
        })
    }

    /// Builds a real `Router` over an `AppState` carrying exactly `catalog`,
    /// backed by a `FileSecretStore` rooted at a fresh tempdir -- the shared
    /// `AppState` boilerplate every `verify_handler_tests` fixture needs,
    /// so a test that only cares about the catalog shape (Verify vs. Host,
    /// present vs. absent) doesn't repeat it.
    async fn test_app_with_catalog(catalog: Catalog) -> (Router, KeyRing, tempfile::TempDir) {
        test_app_with_catalog_and_ring_inner(catalog, KeyRing::generate("k1")).await
    }

    async fn test_app_with_catalog_and_ring(
        keyring: KeyRing,
    ) -> (Router, KeyRing, tempfile::TempDir) {
        let catalog = Catalog::from_json(&verify_catalog_json("v", "s", "k")).unwrap();
        test_app_with_catalog_and_ring_inner(catalog, keyring).await
    }

    async fn test_app_with_catalog_and_ring_inner(
        catalog: Catalog,
        keyring: KeyRing,
    ) -> (Router, KeyRing, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let catalog = catalog.into_servable(&[], None).unwrap();
        let state = Arc::new(AppState {
            catalog,
            keyring: keyring.clone(),
            secrets: Arc::new(FileSecretStore {
                base_dir: dir.path().to_path_buf(),
            }),
            http: hardened_client_builder(&[], None).build().unwrap(),
            internal_ranges: vec![],
            api_server: None,
            resolver: Arc::new(crate::connect::TokioResolver),
            tunnel_concurrency: Arc::new(crate::connect::TunnelConcurrency::default()),
            tunnel_idle_timeout: crate::connect::DEFAULT_IDLE_TIMEOUT,
            ws_concurrency: Arc::new(crate::connect::TunnelConcurrency::default()),
            public_connect_concurrency: Arc::new(crate::connect::TunnelConcurrency::default()),
            ws_tls_config: crate::websocket::client_config_with_roots(
                rustls::RootCertStore::empty(),
            ),
            dynamic: None,
            public: None,
        });
        (build_router(state), keyring, dir)
    }

    /// Builds a real `Router` over an `AppState` whose only catalog entry
    /// is a `Verify` entry named "slack-verify", backed by a
    /// `FileSecretStore` that actually holds `secret` on disk -- the same
    /// fixture shape `crates/broker/tests/proxy.rs`'s `spawn_broker`/
    /// `write_upstream_secret` use, just without the TCP listener.
    async fn test_app_with_verify_entry(secret: &str) -> (Router, KeyRing, tempfile::TempDir) {
        let catalog_json =
            verify_catalog_json("slack-verify", "broker-credentials", "slack-signing-secret");
        let catalog = Catalog::from_json(&catalog_json).unwrap();
        let (app, keyring, dir) = test_app_with_catalog(catalog).await;
        std::fs::create_dir_all(dir.path().join("broker-credentials")).unwrap();
        std::fs::write(
            dir.path()
                .join("broker-credentials")
                .join("slack-signing-secret"),
            secret,
        )
        .unwrap();
        (app, keyring, dir)
    }

    fn hmac_sha256_hex(secret: &str, message: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(message);
        mac.finalize()
            .into_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    async fn response_json(resp: Response) -> serde_json::Value {
        let status = resp.status();
        let bytes = http_body_util::BodyExt::collect(resp.into_body())
            .await
            .unwrap()
            .to_bytes();
        serde_json::from_slice(&bytes).unwrap_or_else(|e| {
            panic!("response (status {status}) was not JSON: {e}; body: {bytes:?}")
        })
    }

    async fn post_verify_response(
        app: &Router,
        entry_id: &str,
        token: &str,
        message: &[u8],
        signature_hex: &str,
    ) -> Response {
        let body = serde_json::json!({
            "message": base64::engine::general_purpose::STANDARD.encode(message),
            "signature": signature_hex,
        });
        let req = Request::builder()
            .method("POST")
            .uri(format!("/verify/{entry_id}"))
            .header(HeaderName::from_static(TOKEN_HEADER), token)
            .header(header::CONTENT_TYPE, "application/json")
            .body(ReqBody::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        app.clone().oneshot(req).await.unwrap()
    }

    async fn post_verify(
        app: &Router,
        entry_id: &str,
        token: &str,
        message: &[u8],
        signature_hex: &str,
    ) -> serde_json::Value {
        response_json(post_verify_response(app, entry_id, token, message, signature_hex).await)
            .await
    }

    async fn post_verify_status(
        app: &Router,
        entry_id: &str,
        token: &str,
        message: &[u8],
        signature_hex: &str,
    ) -> StatusCode {
        post_verify_response(app, entry_id, token, message, signature_hex)
            .await
            .status()
    }

    async fn get_via_ordinary_path(app: &Router, path: &str, token: &str) -> StatusCode {
        let req = Request::builder()
            .method("GET")
            .uri(path)
            .header(HeaderName::from_static(TOKEN_HEADER), token)
            .body(ReqBody::empty())
            .unwrap();
        app.clone().oneshot(req).await.unwrap().status()
    }

    #[tokio::test]
    async fn verify_handler_accepts_a_correct_signature() {
        let (app, keyring, _dir) = test_app_with_verify_entry("v0secret").await;
        let token = keyring
            .mint(
                "coordinator",
                "coordinator",
                &[CredentialId("slack-verify".into())],
                Duration::from_secs(60),
            )
            .unwrap();
        let message = b"v0:1700000000:{\"ok\":true}";
        let sig = hmac_sha256_hex("v0secret", message);
        let resp = post_verify(&app, "slack-verify", &token, message, &sig).await;
        assert_eq!(resp["valid"], true);
    }

    #[tokio::test]
    async fn verify_handler_refuses_a_wrong_signature() {
        // Positive control is the test above.
        let (app, keyring, _dir) = test_app_with_verify_entry("v0secret").await;
        let token = keyring
            .mint(
                "coordinator",
                "coordinator",
                &[CredentialId("slack-verify".into())],
                Duration::from_secs(60),
            )
            .unwrap();
        let message = b"v0:1700000000:{\"ok\":true}";
        let wrong_sig = hmac_sha256_hex("different-secret", message);
        let resp = post_verify(&app, "slack-verify", &token, message, &wrong_sig).await;
        assert_eq!(resp["valid"], false);
    }

    #[tokio::test]
    async fn verify_handler_refuses_a_non_coordinator_workload_token() {
        let (app, keyring, _dir) = test_app_with_verify_entry("v0secret").await;
        let token = keyring
            .mint(
                "job-123",
                "user:alice",
                &[CredentialId("slack-verify".into())],
                Duration::from_secs(60),
            )
            .unwrap();
        let status = post_verify_status(&app, "slack-verify", &token, b"x", "00").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn verify_handler_accepts_a_coordinator_workload_token_as_the_positive_control() {
        // Positive control for the test above: identical setup, only the
        // workload claim differs.
        let (app, keyring, _dir) = test_app_with_verify_entry("v0secret").await;
        let token = keyring
            .mint(
                "coordinator",
                "coordinator",
                &[CredentialId("slack-verify".into())],
                Duration::from_secs(60),
            )
            .unwrap();
        let message = b"x";
        let sig = hmac_sha256_hex("v0secret", message);
        let status = post_verify_status(&app, "slack-verify", &token, message, &sig).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn verify_handler_refuses_a_token_not_naming_the_entry() {
        let (app, keyring, _dir) = test_app_with_verify_entry("v0secret").await;
        let token = keyring
            .mint(
                "coordinator",
                "coordinator",
                &[CredentialId("some-other-entry".into())],
                Duration::from_secs(60),
            )
            .unwrap();
        let status = post_verify_status(&app, "slack-verify", &token, b"x", "00").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn verify_handler_refuses_a_missing_token() {
        let (app, _keyring, _dir) = test_app_with_verify_entry("v0secret").await;
        let req = Request::builder()
            .method("POST")
            .uri("/verify/slack-verify")
            .header(header::CONTENT_TYPE, "application/json")
            .body(ReqBody::from(
                serde_json::to_vec(&serde_json::json!({"message": "eA==", "signature": "00"}))
                    .unwrap(),
            ))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    /// A single-entry, non-Verify (Host) catalog, for tests that need to
    /// prove something about the *kind* check rather than mere existence.
    fn host_only_catalog(id: &str) -> Catalog {
        Catalog::from_json(&serde_json::json!({
            "entries": [{
                "id": id,
                "host": "example.com",
                "port": 443,
                "position": "header",
                "base_url_envs": {}
            }]
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn verify_handler_refuses_a_non_verify_catalog_entry() {
        // "anything" has no catalog entry at all here, but a 404 would be
        // indistinguishable from this -- build a catalog with a Host entry
        // sharing the id a token might otherwise be minted for, to prove
        // the *kind* check (not just existence) gates the route. A
        // correctly-scoped coordinator token is used here (post-auth 403),
        // unlike the R-SW6 regression test below (pre-auth, no token).
        let (app, keyring, _dir) =
            test_app_with_catalog(host_only_catalog("not-a-verify-entry")).await;
        let token = keyring
            .mint(
                "coordinator",
                "coordinator",
                &[CredentialId("not-a-verify-entry".into())],
                Duration::from_secs(60),
            )
            .unwrap();
        let status = post_verify_status(&app, "not-a-verify-entry", &token, b"x", "00").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    /// R-SW6 regression: an unauthenticated (no-token) caller must get the
    /// *exact same* refusal for every catalog shape -- a nonexistent id, an
    /// id that exists but is a Host (not Verify) entry, and (per the
    /// existing `verify_handler_refuses_a_missing_token` test) an id that
    /// genuinely is Verify-kind. Before this fix, the first two leaked
    /// catalog topology pre-auth: an existing non-Verify id got 403 (the
    /// kind check ran before token verification), while an unknown id or a
    /// genuine Verify id got 401 -- distinguishable with zero credentials.
    /// Now `verify_capability_token` runs first for all three, using only
    /// the `entry_id` path string, so the catalog lookup never happens
    /// before auth fails.
    #[tokio::test]
    async fn an_unauthenticated_caller_gets_the_same_refusal_whatever_the_entry_id_names() {
        let no_token_status = |app: Router| async move {
            let req = Request::builder()
                .method("POST")
                .uri("/verify/whatever-id")
                .header(header::CONTENT_TYPE, "application/json")
                .body(ReqBody::from(
                    serde_json::to_vec(&serde_json::json!({"message": "eA==", "signature": "00"}))
                        .unwrap(),
                ))
                .unwrap();
            app.oneshot(req).await.unwrap().status()
        };

        // Case 1: the id doesn't exist in the catalog at all.
        let (app_unknown, _keyring, _dir) = test_app_with_verify_entry("v0secret").await;
        let status_unknown_id = no_token_status(app_unknown).await;

        // Case 2: the id exists, but names a Host (non-Verify) entry.
        let (app_non_verify, _keyring, _dir) =
            test_app_with_catalog(host_only_catalog("whatever-id")).await;
        let status_non_verify_id = no_token_status(app_non_verify).await;

        // Case 3 (positive control): the id exists and genuinely is
        // Verify-kind -- the existing `verify_handler_refuses_a_missing_token`
        // test already pins this at UNAUTHORIZED; assert the same status
        // constant here so all three paths are compared side by side.
        assert_eq!(status_unknown_id, StatusCode::UNAUTHORIZED);
        assert_eq!(status_non_verify_id, StatusCode::UNAUTHORIZED);
        assert_eq!(
            status_unknown_id, status_non_verify_id,
            "an unauthenticated caller must not be able to distinguish an unknown id from an \
             existing non-Verify id -- both must fail identically, before any catalog lookup"
        );
    }

    #[tokio::test]
    async fn verify_handler_refuses_malformed_base64_or_hex() {
        let (app, keyring, _dir) = test_app_with_verify_entry("v0secret").await;
        let token = keyring
            .mint(
                "coordinator",
                "coordinator",
                &[CredentialId("slack-verify".into())],
                Duration::from_secs(60),
            )
            .unwrap();

        let bad_base64 = Request::builder()
            .method("POST")
            .uri("/verify/slack-verify")
            .header(HeaderName::from_static(TOKEN_HEADER), &token)
            .header(header::CONTENT_TYPE, "application/json")
            .body(ReqBody::from(
                serde_json::to_vec(
                    &serde_json::json!({"message": "not-valid-base64!!", "signature": "00"}),
                )
                .unwrap(),
            ))
            .unwrap();
        assert_eq!(
            app.clone().oneshot(bad_base64).await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );

        let status = post_verify_status(&app, "slack-verify", &token, b"x", "not-hex").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    async fn post_raw(app: &Router, path: &str, len: usize) -> Response {
        let req = Request::builder()
            .method("POST")
            .uri(path)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .body(ReqBody::from(vec![b'a'; len]))
            .unwrap();
        app.clone().oneshot(req).await.unwrap()
    }

    #[tokio::test]
    async fn proxy_fallback_accepts_3_mib_and_refuses_9_mib_with_the_opaque_shape() {
        let (app, _keyring, _dir) = test_app_with_verify_entry("v0secret").await;
        // 3 MiB is over axum's 2 MiB default but under the proxy cap: it reaches routing (no such entry -> 404).
        let ok = post_raw(&app, "/no-such-entry/x", 3 * 1024 * 1024).await;
        assert_eq!(ok.status(), StatusCode::NOT_FOUND);
        // The cap is exactly PROXY_MAX_BODY_BYTES.
        let at_cap = post_raw(&app, "/no-such-entry/x", PROXY_MAX_BODY_BYTES).await;
        assert_eq!(at_cap.status(), StatusCode::NOT_FOUND);
        let over = post_raw(&app, "/no-such-entry/x", PROXY_MAX_BODY_BYTES + 1).await;
        assert_eq!(over.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let big = post_raw(&app, "/no-such-entry/x", 9 * 1024 * 1024).await;
        assert_eq!(big.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let bytes = http_body_util::BodyExt::collect(big.into_body())
            .await
            .unwrap()
            .to_bytes();
        assert_eq!(&bytes[..], b"request too large");
    }

    #[tokio::test]
    async fn the_proxy_body_limit_does_not_raise_verify_s_own_cap() {
        let (app, keyring, _dir) = test_app_with_verify_entry("v0secret").await;
        let token = keyring
            .mint(
                "coordinator",
                "coordinator",
                &[CredentialId("slack-verify".into())],
                Duration::from_secs(60),
            )
            .unwrap();
        // 3 MiB of JSON: under the proxy cap, over /verify's own (axum default 2 MiB) limit.
        let req = Request::builder()
            .method("POST")
            .uri("/verify/slack-verify")
            .header(HeaderName::from_static(TOKEN_HEADER), &token)
            .header(header::CONTENT_TYPE, "application/json")
            .body(ReqBody::from(
                serde_json::to_vec(&serde_json::json!({
                    "message": "a".repeat(3 * 1024 * 1024),
                    "signature": "00",
                }))
                .unwrap(),
            ))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn keys_jwks_serves_the_same_ring_as_keys_including_after_rotation() {
        let mut keyring = KeyRing::generate("k1");
        keyring.rotate("k2");
        let (state_app, _, _dir) = test_app_with_catalog_and_ring(keyring).await;
        let get = |path: &'static str| {
            let app = state_app.clone();
            async move {
                response_json(
                    app.oneshot(Request::builder().uri(path).body(ReqBody::empty()).unwrap())
                        .await
                        .unwrap(),
                )
                .await
            }
        };
        let legacy = get("/keys").await;
        let jwks = get("/keys.jwks").await;
        let keys = jwks["keys"].as_array().unwrap();
        assert_eq!(keys.len(), 2, "both the retired and the active key: {jwks}");
        for jwk in keys {
            let kid = jwk["kid"].as_str().unwrap();
            assert_eq!(jwk["x"], legacy["verifying_keys"][kid]);
            assert_eq!(jwk["kty"], "OKP");
            assert_eq!(jwk["crv"], "Ed25519");
            assert_eq!(jwk["use"], "sig");
            assert_eq!(jwk["alg"], "EdDSA");
        }
        assert_eq!(
            keys.len(),
            legacy["verifying_keys"].as_object().unwrap().len()
        );
    }

    #[tokio::test]
    async fn verify_handler_refuses_an_oversized_message() {
        let (app, keyring, _dir) = test_app_with_verify_entry("v0secret").await;
        let token = keyring
            .mint(
                "coordinator",
                "coordinator",
                &[CredentialId("slack-verify".into())],
                Duration::from_secs(60),
            )
            .unwrap();
        // The `message` field itself (already base64 text) over the cap --
        // no need to decode it at all to refuse.
        let oversized_message_b64 = "a".repeat(MAX_VERIFY_MESSAGE_BYTES + 1);
        let req = Request::builder()
            .method("POST")
            .uri("/verify/slack-verify")
            .header(HeaderName::from_static(TOKEN_HEADER), &token)
            .header(header::CONTENT_TYPE, "application/json")
            .body(ReqBody::from(
                serde_json::to_vec(&serde_json::json!({
                    "message": oversized_message_b64,
                    "signature": "00",
                }))
                .unwrap(),
            ))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn a_verify_entry_cannot_be_reached_via_the_ordinary_proxy_path() {
        // Mirrors the existing Tunnel-refusal test's shape: a Verify
        // entry's id still matches Catalog::route by string, but
        // proxy_handler's own Destination match refuses to dial it.
        let (app, keyring, _dir) = test_app_with_verify_entry("v0secret").await;
        let token = keyring
            .mint(
                "coordinator",
                "coordinator",
                &[CredentialId("slack-verify".into())],
                Duration::from_secs(60),
            )
            .unwrap();
        let status = get_via_ordinary_path(&app, "/slack-verify/anything", &token).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn the_secret_never_appears_in_a_verify_response_or_log_line() {
        // Fail-closed on leakage, not just on the verdict: a correct AND
        // an incorrect call both get probed, since either path has its own
        // route through `opaque_error`/`audit_line`.
        LOG_LINES.get_or_init(|| std::sync::Mutex::new(Vec::new()));
        let (app, keyring, _dir) = test_app_with_verify_entry("v0-top-secret").await;
        let token = keyring
            .mint(
                "coordinator",
                "coordinator",
                &[CredentialId("slack-verify".into())],
                Duration::from_secs(60),
            )
            .unwrap();
        let message = b"v0:1700000000:{}";
        let sig = hmac_sha256_hex("v0-top-secret", message);
        let resp = post_verify(&app, "slack-verify", &token, message, &sig).await;
        assert_eq!(resp["valid"], true);
        // Also probe the wrong-signature path, which runs the same
        // HMAC computation.
        let wrong_sig = hmac_sha256_hex("wrong", message);
        post_verify(&app, "slack-verify", &token, message, &wrong_sig).await;

        let logged = LOG_LINES.get().unwrap().lock().unwrap().join("\n");
        assert!(
            !logged.contains("v0-top-secret"),
            "secret leaked into a log line"
        );
        assert!(
            !logged.contains(&sig),
            "the computed digest leaked into a log line"
        );
    }
}
