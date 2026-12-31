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

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use base64::Engine;

use axum::{
    body::{Body, Bytes},
    extract::{Path, State},
    http::{header, HeaderMap, HeaderName, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use hmac::{Hmac, Mac};
use sha2::Sha256;

use crate::body_budget::{reserve_kib, BodyBudget, BodyReservation, TokenKey};
use crate::body_read::{read_body, ReadError};
use crate::decision::{decide, DecisionCtx, Mode, RequestMeta, Route, Scheme, Verdict};
use crate::Limits;
use crate::catalog::{Destination, ServableCatalog};
use crate::egress_report::{reason_word, Actor, Reason, Who};
use crate::decision::stamp::read_static_secret;
use crate::secrets::SecretError;
use crate::token::{Claims, KeyRing, VerifyingKeyRing};
#[cfg(test)]
use kubeclaw_proto::TOKEN_HEADER;

pub use crate::secrets::{FileSecretStore, SecretStore};

/// The one mapping from a `SecretError` on a static entry to a response (`decision::stamp::secret_error_deny`):
/// `Unavailable` answers `503` with the body `secret_store_unavailable`; `NotFound`/`Denied` keep the long-standing
/// generic `502 "secret unavailable"`. The ref, the backend and the error detail go to the broker's log only.
pub(crate) fn secret_error_response(entry_id: &str, e: &SecretError) -> Response {
    crate::decision::stamp::secret_error_deny(entry_id, e).into_response()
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
pub(crate) fn log_line(line: String) {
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
/// Also installs a fresh `decision::PinnedResolver` as this client's only DNS resolver: the decision resolves and
/// checks the addresses itself and pins them for the request, so the client never looks a name up on its own. Returns the
/// builder and that resolver. `AppState.static_pins` must be the handle of
/// the client in `AppState.http`: the decision pins the addresses it checked on that instance.
pub fn hardened_client_builder_pinned(
    _internal_ranges: &[ipnet::Ipv4Net],
    _api_server: Option<std::net::Ipv4Addr>,
) -> (reqwest::ClientBuilder, Arc<crate::decision::PinnedResolver>) {
    let pins = crate::decision::PinnedResolver::new();
    // HTTP/1.1 only: the relay forwards upgrades (a 101 is refused on the ordinary path) and stamps `Host`, both HTTP/1.1 terms.
    // Without this, a build that unifies reqwest's `http2` feature (the coordinator's object store client turns it on) would
    // negotiate HTTP/2 through ALPN with any upstream that offers it.
    let builder = reqwest::Client::builder()
        .http1_only()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .dns_resolver(pins.clone());
    (builder, pins)
}

/// The client of one scoped static request: the hardened builder (the production static client is nothing more), its own
/// pin board and no idle connections.
fn one_shot_static_client() -> reqwest::Result<(reqwest::Client, Arc<crate::decision::PinnedResolver>)> {
    let (builder, pins) = hardened_client_builder_pinned(&[], None);
    Ok((builder.pool_max_idle_per_host(0).build()?, pins))
}

/// Everything a running broker needs to serve a request. Constructed once
/// at startup and shared (via `Arc`) across every connection.
pub struct AppState {
    pub catalog: ServableCatalog,
    pub keyring: KeyRing,
    pub secrets: Arc<dyn SecretStore>,
    pub http: reqwest::Client,
    /// The `PinnedResolver` installed in `http` (`hardened_client_builder_pinned`): the static decision pins the addresses
    /// it checked on this instance for the duration of the request.
    pub static_pins: Arc<crate::decision::PinnedResolver>,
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
    /// The job gate: the registry client and the pod binding mode every Job token passes through.
    pub job_gate: Arc<crate::decision::JobGate>,
}

/// Largest request body the credential proxy (the router fallback, `/s/<uuid>` dynamic egress included)
/// accepts: the 5 MiB blob cap plus multipart overhead. Enforced by the bounded body reader (`Limits::body_max_bytes`,
/// by the declared length before any reservation and again while reading) and applied to the fallback ONLY --
/// `/verify` keeps its own (axum default 2 MiB JSON, plus `MAX_VERIFY_MESSAGE_BYTES`) cap.
pub const PROXY_MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

/// The control routes (`/keys`, `/keys.jwks`, `/healthz`, `/verify/:entry_id`), shared by the Rust plane's router and the
/// Envoy plane's loopback control router.
fn control_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/keys", get(keys_handler))
        .route("/keys.jwks", get(keys_jwks_handler))
        // Unauthenticated liveness/readiness probe target (deploy/base/broker.yaml).
        .route("/healthz", get(|| async { "ok" }))
        .route("/verify/:entry_id", post(verify_handler))
}

/// The control routes only, with no proxy fallback: what the Envoy data plane routes `control` traffic to (loopback
/// 18443). Anything else is a plain 404.
pub fn build_control_router(state: Arc<AppState>) -> Router {
    let limits = Limits::default();
    control_routes()
        .with_state(state)
        .layer(axum::Extension(BodyBudget::new(&limits)))
        .layer(axum::Extension(Arc::new(limits)))
}

pub fn build_router(state: Arc<AppState>) -> Router {
    build_router_with(state, &Limits::default())
}

/// The router with explicit limits: the body budget and the limits themselves travel as extensions the fallback
/// reads. `build_router` is this with the shipped limits.
pub fn build_router_with(state: Arc<AppState>, limits: &Limits) -> Router {
    router_with_budget(state, limits, BodyBudget::new(limits))
}

/// As `build_router_with`, over a budget the caller keeps a handle on, so a test can watch what is reserved.
#[doc(hidden)]
#[cfg(any(test, feature = "test-support"))]
pub fn build_router_with_budget(state: Arc<AppState>, limits: &Limits, budget: BodyBudget) -> Router {
    router_with_budget(state, limits, budget)
}

fn router_with_budget(state: Arc<AppState>, limits: &Limits, budget: BodyBudget) -> Router {
    control_routes()
        .fallback(proxy_handler)
        .with_state(state)
        .layer(axum::Extension(budget))
        .layer(axum::Extension(Arc::new(limits.clone())))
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

/// The most of a `/verify` request body read (what axum's default JSON limit allowed before the body was read by hand).
const VERIFY_MAX_BODY_BYTES: usize = 2 * 1024 * 1024;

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
    axum::Extension(budget): axum::Extension<BodyBudget>,
    axum::Extension(limits): axum::Extension<Arc<Limits>>,
    Path(entry_id): Path<String>,
    headers: HeaderMap,
    body: Body,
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

    // The body is read only now: nothing of it is buffered for a caller that has not authenticated. It is read under
    // the same budget, deadline and rate floor as a proxied body, capped at what `/verify` has always accepted.
    let verify_limits = Limits {
        body_max_bytes: limits.body_max_bytes.min(VERIFY_MAX_BODY_BYTES),
        ..(*limits).clone()
    };
    let key = TokenKey::Identity {
        workload: claims.workload.clone(),
        principal: claims.sub.clone(),
    };
    let (bytes, _reservation) = match read_request_body(&budget, &verify_limits, &headers, key, body).await {
        Ok(read) => read,
        Err(refusal) => {
            audit_line(Who::of(&claims), &entry_id, "verify", "denied", Some(Reason::NotAdmitted));
            return refusal.into_response();
        }
    };
    let body: VerifyRequest = match serde_json::from_slice(&bytes) {
        Ok(b) => b,
        Err(e) => {
            audit_line(Who::of(&claims), &entry_id, "verify", "denied", Some(Reason::NotAdmitted));
            let status = if e.is_data() {
                StatusCode::UNPROCESSABLE_ENTITY
            } else {
                StatusCode::BAD_REQUEST
            };
            return opaque_error(status, format!("verify body refused: {e}"), "malformed request body");
        }
    };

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
/// caught (the resolve-and-filter step, for a genuine hostname; the pre-dial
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
pub(crate) fn audit_line(who: Who<'_>, entry_id: &str, dest: &str, decision: &str, reason: Option<Reason>) {
    let principal = escape_for_audit_line(who.principal);
    let workload = escape_for_audit_line(who.workload);
    let dest_escaped = escape_for_audit_line(dest);
    let entry_escaped = escape_for_audit_line(entry_id);
    let reason_word = reason_word(reason);
    let scope = who.scope_suffix();
    log_line(format!(
        "kubeclaw-broker: audit principal={principal} workload={workload} entry={entry_escaped} dest={dest_escaped} decision={decision} reason={reason_word}{scope}"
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
        "kubeclaw-broker: audit principal={principal} workload={workload} entry={entry_id} kind=public host={host} port={port} decision={} status={status} reason={}{}",
        decision.as_str(),
        reason_word(reason),
        who.scope_suffix()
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
// This runs once per
// auth-required request, and `TokenRefusal`'s `Response` is already ~128
// bytes on the happy path's stack regardless -- boxing it would move that
// cost to the heap for every call, not just the already-rare refusal path.
#[allow(clippy::result_large_err)]
pub(crate) fn verify_capability_token(
    headers: &HeaderMap,
    keyring: &KeyRing,
    entry_id: &str,
) -> Result<Claims, TokenRefusal> {
    crate::decision::token::verify_capability(headers, keyring, entry_id).map_err(|refusal| {
        let crate::decision::token::TokenDeny { deny, actor } = *refusal;
        let reason = deny.reason;
        TokenRefusal {
            response: deny.into_response(),
            actor,
            reason,
        }
    })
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

/// Test helper: a clone of `headers` without `Host`, the token header and `Authorization`.
#[cfg(test)]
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
    // A single valid upstream `Content-Length` (no Transfer-Encoding) is relayed: hyper frames the streamed body by it, so a
    // client learns the size up front and an upstream that ends early surfaces as a short body (the connection is cut), not
    // as a clean chunked end. Without one the body is chunked. reqwest is built without decompression here, so the upstream's
    // length is the length of the bytes relayed.
    // The header itself, not the body's size hint: a reply to HEAD keeps the length the upstream declared.
    // RFC 9110 section 8.6: a server MUST NOT send `Content-Length` in a 1xx or 204 reply, so none is relayed there
    // (hyper would write a user-set one); HEAD replies and 304 may carry it and keep it.
    let length = if status.is_informational() || status == StatusCode::NO_CONTENT {
        None
    } else {
        declared_length(&resp_headers).ok().flatten()
    };
    let mut builder = Response::builder().status(status);
    for (name, value) in resp_headers.iter() {
        if strip.contains(name) {
            continue;
        }
        // Framing headers are set below from `length`, never copied.
        if name == header::CONTENT_LENGTH || name == header::TRANSFER_ENCODING {
            continue;
        }
        builder = builder.header(name.clone(), value.clone());
    }
    if let Some(n) = length {
        builder = builder.header(header::CONTENT_LENGTH, n);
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
    crate::decision::path_entry_label(state, path)
}

/// The request-counting front door of the fallback proxy route; the decision logic is `proxy_inner`. One parameter per
/// extractor, as axum builds a handler.
#[allow(clippy::too_many_arguments)]
async fn proxy_handler(
    State(state): State<Arc<AppState>>,
    axum::Extension(budget): axum::Extension<BodyBudget>,
    axum::Extension(limits): axum::Extension<Arc<Limits>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<axum::Extension<crate::PeerAddr>>,
    body: Body,
) -> Response {
    let entry = entry_label(&state, uri.path());
    let input = ProxyInput { budget, limits, method, uri, headers, peer, body };
    let resp = proxy_inner(state, input).await;
    crate::metrics::record_response(&entry, &resp);
    resp
}

/// Everything `proxy_inner` takes from the request and the router's extensions.
struct ProxyInput {
    budget: BodyBudget,
    limits: Arc<Limits>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<axum::Extension<crate::PeerAddr>>,
    body: Body,
}

/// The length a request declares for its body: `None` when it sends no `Content-Length` or sends a
/// `Transfer-Encoding` (the body then has no declared length). A repeated or non-numeric `Content-Length` is
/// malformed, as hyper treats it.
pub(crate) fn declared_length(headers: &HeaderMap) -> Result<Option<u64>, ReadError> {
    if headers.contains_key(header::TRANSFER_ENCODING) {
        return Ok(None);
    }
    let mut values = headers.get_all(header::CONTENT_LENGTH).iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(ReadError::Malformed);
    }
    let text = first.to_str().map_err(|_| ReadError::Malformed)?;
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ReadError::Malformed);
    }
    text.parse::<u64>().map(Some).map_err(|_| ReadError::Malformed)
}

/// Whether the request sends a body at all: a positive declared length, a `Transfer-Encoding`, or (no length
/// declared, as an HTTP/2 request may do) a body that is not already at its end.
fn sends_a_body(headers: &HeaderMap, declared: Option<u64>, body: &Body) -> bool {
    use axum::body::HttpBody as _;
    headers.contains_key(header::TRANSFER_ENCODING)
        || declared.map_or(!body.is_end_stream(), |n| n > 0)
}

/// Why the request's body was not taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BodyRefusal {
    Read(ReadError),
    Budget(crate::body_budget::Refusal),
}

impl From<ReadError> for BodyRefusal {
    fn from(e: ReadError) -> Self {
        BodyRefusal::Read(e)
    }
}

impl BodyRefusal {
    fn into_response(self) -> Response {
        match self {
            BodyRefusal::Read(e) => body_refusal(e),
            BodyRefusal::Budget(reason) => budget_refusal(reason),
        }
    }
}

fn body_refusal(e: ReadError) -> Response {
    opaque_error(
        e.status(),
        format!("proxy request body refused: {e:?}"),
        e.public(),
    )
}

fn budget_refusal(reason: crate::body_budget::Refusal) -> Response {
    crate::metrics::body_budget_refused(reason.label());
    let mut resp = opaque_error(
        StatusCode::SERVICE_UNAVAILABLE,
        format!("request body budget refused: {}", reason.label()),
        "body budget exhausted",
    );
    resp.headers_mut()
        .insert(header::RETRY_AFTER, header::HeaderValue::from_static("1"));
    resp
}

/// Reserves budget for the request's body and reads it. A request that sends no body reserves nothing and reads
/// nothing. A declared length over the cap is refused before any reservation. The reservation lives until the caller
/// drops it.
async fn read_request_body(
    budget: &BodyBudget,
    limits: &Limits,
    headers: &HeaderMap,
    key: TokenKey,
    body: Body,
) -> Result<(Bytes, Option<BodyReservation>), BodyRefusal> {
    let declared = declared_length(headers)?;
    if !sends_a_body(headers, declared, &body) {
        return Ok((Bytes::new(), None));
    }
    if declared.is_some_and(|n| n > limits.body_max_bytes as u64) {
        return Err(ReadError::TooLarge.into());
    }
    let reservation = budget
        .reserve(key, reserve_kib(declared, limits))
        .map_err(BodyRefusal::Budget)?;
    let bytes = read_body(body, declared, limits).await?;
    Ok((bytes, Some(reservation)))
}

/// The decision, then the request. Pass one decides on the headers alone: a `Deny` answers without a body ever being
/// read. An `Allow` reads the body under a reservation; one that needs the body (a body credential position, or the
/// dynamic route) is decided again with it and only that second verdict is acted on; the others are sent with the
/// pass-one `Allow`.
async fn proxy_inner(state: Arc<AppState>, mut input: ProxyInput) -> Response {
    let target = input
        .uri
        .path_and_query()
        .map_or_else(|| input.uri.path().to_string(), |pq| pq.as_str().to_string());
    let peer = crate::decision::probe_peer(
        Mode::Path,
        &target,
        input.peer.take().map(|axum::Extension(p)| p.0),
    );
    let peer_ip = peer.map_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED), |p| p.ip());
    let meta = |body: Option<Bytes>| RequestMeta {
        mode: Mode::Path,
        method: input.method.clone(),
        target: target.clone(),
        headers: input.headers.clone(),
        body,
        peer,
    };
    let ctx = DecisionCtx::new(&state);
    let first = match decide(&ctx, meta(None)).await {
        Verdict::Deny(deny) => return deny.into_response(),
        Verdict::Allow(allow) => *allow,
    };
    let body = std::mem::take(&mut input.body);
    let (bytes, reservation) =
        match read_request_body(
            &input.budget,
            &input.limits,
            &input.headers,
            TokenKey::of(&first, peer_ip),
            body,
        )
        .await
        {
            Ok(read) => read,
            Err(refusal) => return refusal.into_response(),
        };
    let allow = if first.needs_body || first.route == Route::Dynamic {
        match decide(&ctx, meta(Some(bytes.clone()))).await {
            Verdict::Deny(deny) => return deny.into_response(),
            Verdict::Allow(allow) => {
                // Only the second verdict is acted on; the first is dropped before anything is sent.
                drop(first);
                *allow
            }
        }
    } else {
        first
    };
    let ProxyInput { method, headers, .. } = input;
    match allow.route {
        Route::Public => crate::public::handle(&state, method, headers, bytes, reservation, allow).await,
        Route::Dynamic => crate::dynamic::handle(&state, method, headers, bytes, reservation, allow).await,
        _ => send_static(&state, method, headers, bytes, reservation, allow).await,
    }
}

/// The data plane of a static decision: pin the checked addresses on the client, send, relay, audit the outcome.
async fn send_static(
    state: &Arc<AppState>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
    reservation: Option<BodyReservation>,
    allow: crate::decision::Allow,
) -> Response {
    let who = Actor::who(&allow.actor);
    if allow.needs_body {
        return opaque_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("entry '{}': decision asked for a body it was given", allow.entry_id),
            "internal error",
        );
    }
    let out_headers = allow.apply_headers(&headers);
    let body = allow.body.clone().unwrap_or(body);
    let scheme = match allow.scheme {
        Scheme::Plain => "http",
        Scheme::Tls | Scheme::Tcp => "https",
    };
    // The client resolves nothing itself: it dials exactly the list the decision checked, for the whole request.
    // A scoped request gets its own one-shot client (own pin board, no pool): its list was filtered by the task scope and
    // must not be replaced by another request's pin nor dialled through a connection another request opened.
    let one_shot = allow.is_scoped().then(one_shot_static_client);
    let (client, pins) = match &one_shot {
        Some(Ok((client, pins))) => (client, pins),
        Some(Err(e)) => {
            audit_line(who, &allow.entry_id, &allow.audit.dest, "error", Some(Reason::UpstreamError));
            return opaque_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("entry '{}': scoped client could not be built: {e}", allow.entry_id),
                "upstream request failed",
            );
        }
        None => (&state.http, &state.static_pins),
    };
    let _pin = pins.pin(allow.dial_host(), &allow.dial);
    let upstream_url = format!("{scheme}://{}{}", allow.authority, allow.path_and_query);
    let upstream_req = client
        .request(method, upstream_url)
        .headers(out_headers)
        .body(body);

    let sent = upstream_req.send().await;
    // The upload has gone out: its budget returns before the response is relayed, however long that takes.
    drop(reservation);
    match sent {
        Ok(resp) => {
            if resp.status() == StatusCode::SWITCHING_PROTOCOLS {
                // This path has no upgrade machinery, so a 101 here is always a denial-shaped event, never a
                // response to relay. Exactly one decision line per request: this one, not "allowed".
                audit_line(who, &allow.entry_id, &allow.audit.dest, "denied", Some(Reason::UpstreamError));
                return opaque_error(
                    StatusCode::BAD_GATEWAY,
                    format!(
                        "entry '{}': upstream replied 101 Switching Protocols on the non-upgrade path",
                        allow.entry_id
                    ),
                    "upstream request failed",
                );
            }
            audit_line(who, &allow.entry_id, &allow.audit.dest, "allowed", None);
            relay_upstream_response(resp)
        }
        Err(e) => {
            audit_line(
                who,
                &allow.entry_id,
                &allow.audit.dest,
                "error",
                Some(crate::egress_report::send_error_reason(&e)),
            );
            opaque_error(
                StatusCode::BAD_GATEWAY,
                // reqwest's Display embeds the full URL, query (and so a query-position secret) included.
                format!(
                    "upstream request to entry '{}' failed: {}",
                    allow.entry_id,
                    e.without_url()
                ),
                "upstream request failed",
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::CredentialId;
    use axum::http::HeaderValue;

    /// A tiny keep-alive HTTP/1.1 server that answers every request with `name` as the body and counts connections.
    async fn answering(
        addr: &str,
        name: &'static str,
    ) -> (std::net::SocketAddr, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
        let at = listener.local_addr().unwrap();
        let conns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = conns.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = sock.read(&mut buf).await {
                        if n == 0 {
                            return;
                        }
                        let reply = format!(
                            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{name}",
                            name.len()
                        );
                        if sock.write_all(reply.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (at, conns)
    }

    fn plain_allow(
        port: u16,
        dial: &[std::net::SocketAddr],
        scope_root: &str,
    ) -> crate::decision::Allow {
        use crate::decision::{AuditCtx, Route, Scheme, TimeoutClass};
        crate::decision::Allow {
            route: Route::Static,
            entry_id: "e".into(),
            actor: Some(Actor {
                principal: "p".into(),
                workload: "w".into(),
                turn: String::new(),
                scope_root: scope_root.into(),
            }),
            dial: dial.to_vec(),
            scheme: Scheme::Plain,
            authority: format!("api.test:{port}"),
            path_and_query: "/x".into(),
            set_headers: vec![],
            remove_headers: vec![],
            body: None,
            needs_body: false,
            job: None,
            cap: None,
            timeout: TimeoutClass::None,
            audit: AuditCtx {
                who: None,
                entry_label: "e".into(),
                dest: format!("api.test:{port}"),
                kind: "static".into(),
                dynamic: None,
            },
        }
    }

    async fn body_of(resp: Response) -> String {
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn a_scoped_request_dials_only_its_own_filtered_list() {
        let _ = LOG_LINES.get_or_init(Default::default);
        let state = crate::decision::testkit::state(
            vec![],
            KeyRing::generate("k1"),
            Arc::new(crate::connect::TokioResolver),
            Arc::new(FileSecretStore {
                base_dir: std::env::temp_dir(),
            }),
        );
        let (inside, in_conns) = answering("127.0.0.1:0", "in").await;
        let (outside, out_conns) = answering(&format!("127.0.0.2:{}", inside.port()), "out").await;
        let port = inside.port();
        // An earlier unscoped request to the same name opens (and pools) a connection to the outside address.
        let first = send_static(
            &state,
            Method::GET,
            HeaderMap::new(),
            Bytes::new(),
            None,
            plain_allow(port, &[outside], ""),
        )
        .await;
        assert_eq!(body_of(first).await, "out");
        // A concurrent unscoped request holds a later pin for the name that lists the outside address first.
        let _other = state.static_pins.pin("api.test", &[outside, inside]);
        let before_out = out_conns.load(std::sync::atomic::Ordering::SeqCst);
        let scoped = send_static(
            &state,
            Method::GET,
            HeaderMap::new(),
            Bytes::new(),
            None,
            plain_allow(port, &[inside], "3f2b6d1e-8a54-4c1f-9d57-0a1b2c3d4e5f"),
        )
        .await;
        assert_eq!(
            body_of(scoped).await,
            "in",
            "the scoped request reached the outside address"
        );
        assert_eq!(in_conns.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            out_conns.load(std::sync::atomic::Ordering::SeqCst),
            before_out
        );
    }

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
                &crate::ScopeClaim::Unscoped,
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
                &crate::ScopeClaim::Unscoped,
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
                &crate::ScopeClaim::Unscoped,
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
        let allowed = public_audit_text(Who { principal: "user:alice", workload: "job-1", turn: "", scope_root: "", note: None }, "web-public", "api.example.org", Some(443), PublicDecision::Allowed, Some(200), None);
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
        audit_line(Who { principal: "fmt-p2", workload: "job-7", turn: "t1", scope_root: "", note: None }, "fmt-entry2", "10.0.0.1:80", "denied", Some(Reason::DenyList));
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
    fn scoped_audit_lines_end_with_scope_root() {
        LOG_LINES.get_or_init(|| std::sync::Mutex::new(Vec::new()));
        let mut who = Who::named("scoped-p1");
        who.scope_root = "7d0b6a52-5f0e-4f6c-9d57-0a1f6d3c2b11";
        audit_line(who, "scoped-entry", "10.0.0.1:80", "allowed", None);
        audit_line(who, "scoped-entry", "10.0.0.1:80", "denied", Some(Reason::DenyList));
        let logged = LOG_LINES.get().unwrap().lock().unwrap().join("\n");
        assert!(logged.contains("kubeclaw-broker: audit principal=scoped-p1 workload=- entry=scoped-entry dest=10.0.0.1:80 decision=allowed reason=- scope_root=7d0b6a52-5f0e-4f6c-9d57-0a1f6d3c2b11\n"), "{logged}");
        assert!(logged.ends_with("decision=denied reason=deny_list scope_root=7d0b6a52-5f0e-4f6c-9d57-0a1f6d3c2b11") || logged.contains("decision=denied reason=deny_list scope_root=7d0b6a52-5f0e-4f6c-9d57-0a1f6d3c2b11"), "{logged}");
        let public = public_audit_text(who, "web-public", "api.example.org", Some(443), PublicDecision::Allowed, Some(200), None);
        assert_eq!(
            public,
            "kubeclaw-broker: audit principal=scoped-p1 workload=- entry=web-public kind=public host=api.example.org port=443 decision=allowed status=200 reason=- scope_root=7d0b6a52-5f0e-4f6c-9d57-0a1f6d3c2b11"
        );
        // An unscoped identity is byte-identical to the old line.
        let plain = public_audit_text(Who::named("scoped-p1"), "web-public", "api.example.org", Some(443), PublicDecision::Allowed, Some(200), None);
        assert!(plain.ends_with("status=200 reason=-"), "{plain}");
    }

    #[test]
    fn the_audit_line_carries_reason_and_workload() {
        LOG_LINES.get_or_init(|| std::sync::Mutex::new(Vec::new()));
        let who = Who { principal: "reason-p", workload: "wl evil\nentry=fake", turn: "", scope_root: "", note: None };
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
    use axum::http::HeaderValue;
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
        let (http_builder, static_pins) = hardened_client_builder_pinned(&[], None);
        let state = Arc::new(AppState {
            catalog,
            keyring: keyring.clone(),
            secrets: Arc::new(FileSecretStore {
                base_dir: dir.path().to_path_buf(),
            }),
            http: http_builder.build().unwrap(),
            static_pins,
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
            job_gate: Arc::new(crate::decision::JobGate::test_bypass()),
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
                &crate::ScopeClaim::Unscoped,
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
                &crate::ScopeClaim::Unscoped,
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
                &crate::ScopeClaim::Unscoped,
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
                &crate::ScopeClaim::Unscoped,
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
                &crate::ScopeClaim::Unscoped,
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
                &crate::ScopeClaim::Unscoped,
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
                &crate::ScopeClaim::Unscoped,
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

    /// A request body of the declared length whose bytes stop after a prefix: the stream never ends and never errors.
    fn stalled_body() -> ReqBody {
        let prefix = futures_util::stream::iter(vec![Ok::<_, std::io::Error>(Bytes::from(vec![b'a'; 1024]))]);
        ReqBody::from_stream(futures_util::StreamExt::chain(prefix, futures_util::stream::pending()))
    }

    #[tokio::test]
    async fn a_tokenless_verify_with_a_stalled_body_is_refused_without_the_body_being_read() {
        let (app, _keyring, _dir) = test_app_with_verify_entry("v0secret").await;
        let req = Request::builder()
            .method("POST")
            .uri("/verify/slack-verify")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CONTENT_LENGTH, 2 * 1024 * 1024)
            .body(stalled_body())
            .unwrap();
        let resp = tokio::time::timeout(Duration::from_secs(3), app.clone().oneshot(req))
            .await
            .expect("the refusal does not wait for the body")
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_wrong_workload_verify_with_a_stalled_body_is_refused_without_the_body_being_read() {
        let (app, keyring, _dir) = test_app_with_verify_entry("v0secret").await;
        let token = keyring
            .mint(
                "job-1",
                "user:alice",
                &[CredentialId("slack-verify".into())],
                Duration::from_secs(60),
                &crate::ScopeClaim::Unscoped,
            )
            .unwrap();
        let req = Request::builder()
            .method("POST")
            .uri("/verify/slack-verify")
            .header(HeaderName::from_static(TOKEN_HEADER), &token)
            .header(header::CONTENT_LENGTH, 2 * 1024 * 1024)
            .body(stalled_body())
            .unwrap();
        let resp = tokio::time::timeout(Duration::from_secs(3), app.clone().oneshot(req))
            .await
            .expect("the refusal does not wait for the body")
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn an_authenticated_verify_over_the_two_mib_cap_is_refused_413() {
        let (app, keyring, _dir) = test_app_with_verify_entry("v0secret").await;
        let token = keyring
            .mint(
                "coordinator",
                "coordinator",
                &[CredentialId("slack-verify".into())],
                Duration::from_secs(60),
                &crate::ScopeClaim::Unscoped,
            )
            .unwrap();
        let req = Request::builder()
            .method("POST")
            .uri("/verify/slack-verify")
            .header(HeaderName::from_static(TOKEN_HEADER), &token)
            .header(header::CONTENT_LENGTH, 2 * 1024 * 1024 + 1)
            .body(stalled_body())
            .unwrap();
        let resp = tokio::time::timeout(Duration::from_secs(3), app.clone().oneshot(req))
            .await
            .expect("an oversized declared length is refused before the read")
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    async fn post_raw(app: &Router, path: &str, len: usize) -> Response {
        let req = Request::builder()
            .method("POST")
            .uri(path)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(header::CONTENT_LENGTH, len)
            .body(ReqBody::from(vec![b'a'; len]))
            .unwrap();
        app.clone().oneshot(req).await.unwrap()
    }

    #[tokio::test]
    async fn proxy_fallback_accepts_3_mib_and_refuses_9_mib_with_the_opaque_shape() {
        let catalog = Catalog::from_json(&serde_json::json!({
            "entries": [{
                "id": "open",
                "host": "93.184.216.34",
                "port": 443,
                "position": "header",
                "base_url_envs": {}
            }]
        }))
        .unwrap();
        let (app, _keyring, _dir) = test_app_with_catalog(catalog).await;
        // The cap is exactly PROXY_MAX_BODY_BYTES: a declared length over it is refused after the decision allowed
        // the request and before any body byte is read or any budget is reserved.
        let over = post_raw(&app, "/open/x", PROXY_MAX_BODY_BYTES + 1).await;
        assert_eq!(over.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let big = post_raw(&app, "/open/x", 9 * 1024 * 1024).await;
        assert_eq!(big.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let bytes = http_body_util::BodyExt::collect(big.into_body())
            .await
            .unwrap()
            .to_bytes();
        assert_eq!(&bytes[..], b"request too large");
        // A request the decision denies is answered from its headers, whatever length it declares.
        let denied = post_raw(&app, "/no-such-entry/x", 9 * 1024 * 1024).await;
        assert_eq!(denied.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn the_declared_length_header_parses_strictly() {
        let with = |pairs: &[(&str, &str)]| {
            let mut h = HeaderMap::new();
            for (k, v) in pairs {
                h.append(
                    HeaderName::from_bytes(k.as_bytes()).unwrap(),
                    HeaderValue::from_str(v).unwrap(),
                );
            }
            h
        };
        assert_eq!(declared_length(&with(&[])), Ok(None));
        assert_eq!(declared_length(&with(&[("content-length", "0")])), Ok(Some(0)));
        assert_eq!(declared_length(&with(&[("content-length", "1234")])), Ok(Some(1234)));
        for bad in ["", "-1", "+5", "12a", " 5", "0x10", "99999999999999999999999"] {
            assert_eq!(
                declared_length(&with(&[("content-length", bad)])),
                Err(ReadError::Malformed),
                "{bad:?}"
            );
        }
        assert_eq!(
            declared_length(&with(&[("content-length", "5"), ("content-length", "5")])),
            Err(ReadError::Malformed)
        );
        // A Transfer-Encoding request has no declared length, whatever else it says.
        let chunked = with(&[("transfer-encoding", "chunked"), ("content-length", "5")]);
        assert_eq!(declared_length(&chunked), Ok(None));
        assert!(sends_a_body(&chunked, None, &Body::empty()));
        assert!(sends_a_body(&HeaderMap::new(), None, &Body::from("x")));
        assert!(!sends_a_body(&HeaderMap::new(), None, &Body::empty()));
        assert_eq!(
            reserve_kib(None, &Limits::default()),
            Limits::default().chunked_reserve_kib
        );
    }

    #[tokio::test]
    async fn a_get_without_a_body_reserves_nothing_and_reads_nothing() {
        let budget = BodyBudget::new(&Limits::default());
        let full = budget.available_kib();
        let key = TokenKey::Entry { entry: "e".into(), peer: Ipv4Addr::LOCALHOST.into() };
        let poisoned = Body::empty();
        let (bytes, reservation) =
            read_request_body(&budget, &Limits::default(), &HeaderMap::new(), key.clone(), poisoned)
                .await
                .unwrap();
        assert!(bytes.is_empty() && reservation.is_none());
        assert_eq!(budget.available_kib(), full);
        let mut zero = HeaderMap::new();
        zero.insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
        let (bytes, reservation) =
            read_request_body(&budget, &Limits::default(), &zero, key.clone(), Body::empty())
                .await
                .unwrap();
        assert!(bytes.is_empty() && reservation.is_none());
        // Positive control: a declared body reserves while its guard lives.
        let mut five = HeaderMap::new();
        five.insert(header::CONTENT_LENGTH, HeaderValue::from_static("5"));
        let (bytes, reservation) =
            read_request_body(&budget, &Limits::default(), &five, key, Body::from("hello"))
                .await
                .unwrap();
        assert_eq!(&bytes[..], b"hello");
        assert_eq!(budget.available_kib(), full - 1);
        drop(reservation);
        assert_eq!(budget.available_kib(), full);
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
                &crate::ScopeClaim::Unscoped,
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
                &crate::ScopeClaim::Unscoped,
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
                &crate::ScopeClaim::Unscoped,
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
                &crate::ScopeClaim::Unscoped,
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
