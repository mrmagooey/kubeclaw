//! `POST /v1/egress-events` (docs/specs/2026-12-09-v2-egress-visibility.md V3-V6): the broker's reports of denied or failed outbound
//! attempts, stored aggregated in `egress_event` with the job, turn and tool they belong to.
//!
//! Authentication is an `egress-report` token (type `egress-report`, audience `coordinator`) in `Authorization: Bearer`; no other token
//! type verifies, and a delegation, broker, tool or identity token is a 401. Only the broker mints one.
//!
//! **Two callers (E3).** The body's top-level `source` is `broker` (the default when absent) or `cni`, and it must match the caller: an
//! `egress-report` token posts `broker` only, and the Hubble flow reader, a ServiceAccount token TokenReview resolves to
//! `KUBECLAW_FLOW_READER_SERVICE_ACCOUNT` (`system:serviceaccount:<ns>:<sa>`, audience `kubeclaw`, through `exchange::review_service_account`),
//! posts `cni` only. A mismatch is 403, as is any other ServiceAccount (it costs no TokenReview), and every ServiceAccount token when the
//! variable is unset (CNI posting is off). `network_policy` is a reason of `cni` events alone, and `cni` events carry no other reason.
//!
//! **No passthrough.** A workload reaches the coordinator's gateway listener only through the broker's `kubeclaw-gateway` passthrough
//! route (the NetworkPolicy admits the broker alone on 9003), and the passthrough strips the caller's `Authorization` header and
//! forwards everything else, so a workload's request can never carry a bearer token here. As defence in depth the route also refuses
//! (403) any request that carries a workload credential header (`x-api-key`, `x-kubeclaw-delegation` or `x-kubeclaw-token`): the
//! broker's own reporter never sends one, and a request that has one came from a workload through the passthrough.
//!
//! **Pools.** A valid `egress-report` token verifies locally, so a broker report takes one `egress` permit straight after that check
//! and never a pre-auth permit (a full pre-auth pool does not refuse it, and a request without a valid token holds nothing). The flow
//! reader's ServiceAccount token needs a TokenReview, so it spends a pre-auth permit until its `egress` permit is held.
//!
//! Status codes (the broker drops a batch on a 4xx other than 408 and 429, and retries on 5xx, 408 and 429):
//! - 200: the batch was accepted (`accepted` counts the events stored; `dropped` those of an erased user). Events that failed validation were skipped and counted, events over a rate limit were dropped and
//!   counted, so one bad event never loses the batch.
//! - 400: the request is malformed (not JSON, an unknown `source`, a repeated top-level key, no `events` array, more than 100 events, or a non-empty batch
//!   in which no event is valid).
//! - 401: no token, or a token that is neither a valid `egress-report` token nor the flow reader's. 403: workload credential headers (see above), a `source` that is not the caller's, another ServiceAccount.
//! - 413 / 408: body over 64 KiB / a stalled body. 429 with `Retry-After: 1`: the `egress` pool or its per-caller cap is full (or, for the
//!   flow reader, the pre-auth pool).
//! - 500: the database failed (the broker retries).

use super::error::Reason;
use super::metrics::EgressCounts;
use super::wire::{has_duplicate_top_level_key, read_capped_body_with};
use super::{permits, permits::Pool, GatewayState};
use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use kubeclaw_broker::egress_report::Reason as EgressReason;
use kubeclaw_broker::token::EgressReportVerify;
use kubeclaw_store::egress::{self, NewEvent};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Body cap (spec V4).
pub const BODY_CAP_BYTES: usize = 64 * 1024;
/// Events per batch (spec V4).
pub const MAX_EVENTS: usize = 100;
pub const MAX_DEST_BYTES: usize = 255;
pub const MAX_FIELD_BYTES: usize = 128;
/// The per-caller key of the `egress` pool for the broker's reports, and for the flow reader's.
const VIA: &str = "egress-report";
const VIA_CNI: &str = "flow-reader";
/// Headers a workload's own credentials travel in; a request carrying one came through the passthrough.
const WORKLOAD_CREDENTIAL_HEADERS: [&str; 3] =
    ["x-api-key", "x-kubeclaw-delegation", "x-kubeclaw-token"];

/// Ingest limits (this plan's choice, not the spec's): events per second and burst, per principal and per source for events with no
/// principal.
pub const PRINCIPAL_RATE: f64 = 100.0;
pub const PRINCIPAL_BURST: f64 = 500.0;
pub const SOURCE_RATE: f64 = 200.0;
pub const SOURCE_BURST: f64 = 1000.0;
/// Buckets kept before idle ones are dropped; past it an unknown principal shares one overflow bucket.
const MAX_BUCKETS: usize = 4096;
const OVERFLOW_KEY: &str = "~overflow";
/// An event stamped further in the future than this is clamped to now (a skewed broker clock must not pin `last_seen` ahead).
const MAX_FUTURE_SKEW: i64 = 300;
/// A count above this is clamped (the broker folds one flush's identical attempts, so a real count is small).
const MAX_COUNT: u64 = 1_000_000;

/// Who reported an event (`source` in the body, and the column): the broker, or the Hubble flow reader (`cni`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Source {
    Broker,
    Cni,
}

impl Source {
    fn as_str(self) -> &'static str {
        match self {
            Source::Broker => "broker",
            Source::Cni => "cni",
        }
    }

    /// Absent is `broker`, so the broker's reporter needs no change.
    fn parse(raw: Option<&str>) -> Option<Self> {
        match raw {
            None | Some("broker") => Some(Source::Broker),
            Some("cni") => Some(Source::Cni),
            Some(_) => None,
        }
    }

    /// The reason set of each source: the broker reports every reason but `network_policy`; the flow reader only that one.
    fn takes(self, reason: EgressReason) -> bool {
        (reason == EgressReason::NetworkPolicy) == (self == Source::Cni)
    }
}

struct Bucket {
    tokens: f64,
    last: Instant,
}

/// Token buckets weighted by event count, per principal and one for events without a principal.
pub struct EgressLimits {
    clock: super::exchange::Clock,
    /// The wall time at construction and the clock's reading then: `now_utc` is their sum with the clock's progress, so a test clock
    /// moves the `at` clamp too.
    base_utc: DateTime<Utc>,
    base_instant: Instant,
    principals: Mutex<HashMap<String, Bucket>>,
    /// Events with no principal, one bucket per source (a CNI flood must not spend the broker's allowance).
    source: [Mutex<Bucket>; 2],
}

impl EgressLimits {
    pub fn new(clock: super::exchange::Clock) -> Self {
        let now = clock();
        EgressLimits {
            clock,
            base_utc: Utc::now(),
            base_instant: now,
            principals: Mutex::default(),
            source: [(); 2].map(|()| {
                Mutex::new(Bucket {
                    tokens: SOURCE_BURST,
                    last: now,
                })
            }),
        }
    }

    /// The current time from the injected clock.
    fn now_utc(&self) -> DateTime<Utc> {
        let elapsed = (self.clock)().saturating_duration_since(self.base_instant);
        self.base_utc + chrono::Duration::from_std(elapsed).unwrap_or_default()
    }

    fn take(b: &mut Bucket, now: Instant, rate: f64, burst: f64, n: f64) -> bool {
        let dt = now.saturating_duration_since(b.last).as_secs_f64();
        b.tokens = (b.tokens + dt * rate).min(burst);
        b.last = now;
        if b.tokens >= n {
            b.tokens -= n;
            true
        } else {
            false
        }
    }

    /// Takes `n` events from the bucket of `principal` (`None`: the bucket of `source`). An event is charged at most one burst, so an event
    /// whose folded count is larger than the burst still passes once on a full bucket.
    fn allow(&self, source: Source, principal: Option<&str>, n: u64) -> bool {
        let now = (self.clock)();
        let n = n as f64;
        let Some(p) = principal else {
            return Self::take(
                &mut self.source[source as usize]
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()),
                now,
                SOURCE_RATE,
                SOURCE_BURST,
                n.min(SOURCE_BURST),
            );
        };
        let mut map = self.principals.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= MAX_BUCKETS && !map.contains_key(p) {
            // A bucket idle long enough to be full again carries no state.
            map.retain(|_, b| {
                b.tokens + now.saturating_duration_since(b.last).as_secs_f64() * PRINCIPAL_RATE
                    < PRINCIPAL_BURST
            });
        }
        let key = if map.len() >= MAX_BUCKETS && !map.contains_key(p) {
            OVERFLOW_KEY
        } else {
            p
        };
        let b = map.entry(key.to_string()).or_insert(Bucket {
            tokens: PRINCIPAL_BURST,
            last: now,
        });
        Self::take(
            b,
            now,
            PRINCIPAL_RATE,
            PRINCIPAL_BURST,
            n.min(PRINCIPAL_BURST),
        )
    }
}

#[derive(Deserialize)]
struct Batch {
    /// `broker` (the default) or `cni`; must match the caller's identity.
    #[serde(default)]
    source: Option<String>,
    events: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct RawEvent {
    entry: String,
    dest: String,
    reason: String,
    #[serde(default)]
    workload: Option<String>,
    #[serde(default)]
    principal: Option<String>,
    #[serde(default)]
    turn: Option<String>,
    at: String,
    #[serde(default)]
    count: Option<u64>,
}

/// Common Unicode format characters (a fixed list of the invisible, category Cf ones, not the whole category): invisible, and able to reorder or hide text in a log or a terminal.
fn is_format_char(c: char) -> bool {
    matches!(c,
        '\u{00AD}' | '\u{0600}'..='\u{0605}' | '\u{061C}' | '\u{06DD}' | '\u{070F}' | '\u{08E2}' | '\u{180E}'
        | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206F}'
        | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}' | '\u{110BD}' | '\u{110CD}' | '\u{1BCA0}'..='\u{1BCA3}'
        | '\u{1D173}'..='\u{1D17A}' | '\u{E0001}' | '\u{E0020}'..='\u{E007F}')
}

fn strip_format(s: &str) -> String {
    s.chars().filter(|c| !is_format_char(*c)).collect()
}

fn clean_field(s: &str, max: usize) -> bool {
    !s.is_empty() && s.len() <= max && !s.chars().any(char::is_control)
}

/// An optional attribution field: absent, `null` and empty are all "none"; anything else must be a short control-free string.
fn optional(s: Option<String>) -> Result<Option<String>, ()> {
    match s.map(|s| strip_format(&s)) {
        None => Ok(None),
        Some(s) if s.is_empty() => Ok(None),
        Some(s) if clean_field(&s, MAX_FIELD_BYTES) => Ok(Some(s)),
        Some(_) => Err(()),
    }
}

/// `host:port`, `ipv4:port` or `[ipv6]:port` and nothing else: no scheme, path, query, userinfo, whitespace or control character.
pub fn valid_dest(dest: &str) -> bool {
    if dest.is_empty() || dest.len() > MAX_DEST_BYTES {
        return false;
    }
    let Some((host, port)) = dest.rsplit_once(':') else {
        return false;
    };
    if !(1..=5).contains(&port.len())
        || !port.bytes().all(|b| b.is_ascii_digit())
        || !matches!(port.parse::<u32>(), Ok(1..=65535))
    {
        return false;
    }
    if let Some(inner) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        return inner.parse::<std::net::Ipv6Addr>().is_ok();
    }
    !host.is_empty()
        && host.len() <= 253
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_')
}

/// Why an event was skipped. Never echoed to the caller beyond a count.
fn validate(
    v: serde_json::Value,
    now: DateTime<Utc>,
    source: Source,
) -> Result<NewEvent, &'static str> {
    let raw: RawEvent = serde_json::from_value(v).map_err(|_| "shape")?;
    let entry = strip_format(&raw.entry);
    if !clean_field(&entry, MAX_FIELD_BYTES) {
        return Err("entry");
    }
    if !valid_dest(&raw.dest) {
        return Err("dest");
    }
    let Some(reason) = EgressReason::ALL
        .iter()
        .find(|r| r.as_str() == raw.reason && source.takes(**r))
    else {
        return Err("reason");
    };
    let at = DateTime::parse_from_rfc3339(&raw.at)
        .map_err(|_| "at")?
        .with_timezone(&Utc);
    let at = at.min(now + chrono::Duration::seconds(MAX_FUTURE_SKEW));
    let count = match raw.count {
        None => 1,
        Some(0) => return Err("count"),
        Some(n) => n.min(MAX_COUNT),
    };
    let workload = optional(raw.workload).map_err(|()| "workload")?;
    // A workload that is a job id is stored in its canonical form, so the registry's backfill finds it.
    let workload = workload.map(|w| uuid::Uuid::parse_str(&w).map_or(w, |u| u.to_string()));
    let principal_raw = optional(raw.principal).map_err(|()| "principal")?;
    let turn = optional(raw.turn).map_err(|()| "turn")?;
    // A flow reader names a Job at most; who it belongs to is whatever the Job's registration says, never the reader's claim.
    let (principal_raw, turn) = match source {
        Source::Broker => (principal_raw, turn),
        Source::Cni => (None, None),
    };
    Ok(NewEvent {
        source: source.as_str(),
        entry,
        // Host names are case-insensitive: one row per destination, not per spelling.
        dest: raw.dest.to_ascii_lowercase(),
        reason: reason.as_str().to_string(),
        workload,
        principal: principal_raw
            .as_deref()
            .and_then(|p| uuid::Uuid::parse_str(p).ok()),
        turn,
        at,
        count: count as i64,
    })
}

fn bearer(headers: &HeaderMap) -> Result<&str, Reason> {
    let value = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or(Reason::NoToken)?;
    let (scheme, token) = value.split_once(' ').ok_or(Reason::BadToken)?;
    let token = token.trim();
    if !scheme.eq_ignore_ascii_case("bearer") || token.is_empty() {
        return Err(Reason::BadToken);
    }
    Ok(token)
}

/// 503 for an ingest that could not get the write lock in time; the broker retries a 5xx.
fn busy() -> Response {
    tracing::warn!("egress events: the write lock was not available within the timeout");
    let body = serde_json::json!({"type": "error", "error": {"type": "api_error", "message": "egress_busy: the event store is busy; retry"}});
    let mut resp = (StatusCode::SERVICE_UNAVAILABLE, axum::Json(body)).into_response();
    resp.headers_mut()
        .insert(header::RETRY_AFTER, header::HeaderValue::from(1u64));
    resp.extensions_mut()
        .insert(super::metrics::GatewayOutcome("egress_busy"));
    resp
}

pub(crate) async fn handler(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    match run(&state, headers, body).await {
        Ok(resp) => resp,
        Err(reason) => reason.into_response(),
    }
}

/// Who the bearer is: the broker (an `egress-report` token), or the flow reader (a ServiceAccount token that TokenReview resolves to
/// `KUBECLAW_FLOW_READER_SERVICE_ACCOUNT`). Without that variable CNI posting is off: a ServiceAccount-shaped token is `403`, anything
/// else `401`. With it, any other identity is `403` (no review is spent on it) and a token the apiserver refuses is `401`.
async fn authenticate(state: &Arc<GatewayState>, token: &str) -> Result<Source, Reason> {
    let broker = state.keyring.verifying_only().verify_egress_report(token);
    let Err(e) = broker else {
        return Ok(Source::Broker);
    };
    match &state.flow_reader {
        Some(expected) => {
            match super::exchange::review_service_account(state, token, expected).await {
                Ok(()) => Ok(Source::Cni),
                Err(reason @ Reason::BadToken) => {
                    // Neither an egress-report token nor a reviewable reader token. The token itself is never logged.
                    tracing::warn!(error = ?e, "egress events refused a bearer: not an egress-report token and not a reviewable flow reader token");
                    Err(reason)
                }
                Err(reason) => Err(reason),
            }
        }
        None if super::exchange::service_account_claim(token).is_some() => {
            tracing::debug!("egress events refused a service account token: KUBECLAW_FLOW_READER_SERVICE_ACCOUNT is not set");
            Err(Reason::NotPermitted)
        }
        None => {
            tracing::warn!(error = ?e, "egress events refused an egress-report token");
            Err(Reason::BadToken)
        }
    }
}

/// What the bearer proved and the pool permit it bought: the permit is held for the rest of the request.
struct Admitted {
    caller: Source,
    _route: permits::RoutePermit,
}

/// The credential checks, then the `egress` pool permit. The broker's own `egress-report` token verifies locally (no lookup), so a
/// broker report takes the `egress` pool directly and never the shared pre-auth pool: a flood of other routes cannot refuse it, and a
/// flood without a valid token holds nothing. Any other bearer (the flow reader's ServiceAccount token, which costs a TokenReview)
/// spends a pre-auth permit until the route permit is held.
async fn admit(state: &Arc<GatewayState>, headers: &HeaderMap) -> Result<Admitted, Reason> {
    if WORKLOAD_CREDENTIAL_HEADERS
        .iter()
        .any(|h| headers.contains_key(*h))
    {
        tracing::debug!("egress events refused: the request carries a workload credential header (it came through the broker passthrough)");
        return Err(Reason::NotPermitted);
    }
    let token = bearer(headers)?;
    if state
        .keyring
        .verifying_only()
        .verify_egress_report(token)
        .is_ok()
    {
        let _route = state.take_route_via(Pool::Egress, 1, VIA)?;
        return Ok(Admitted {
            caller: Source::Broker,
            _route,
        });
    }
    let pre_auth = state.take_pre_auth()?;
    let caller = authenticate(state, token).await?;
    let _route = state.promote(
        pre_auth,
        Pool::Egress,
        match caller {
            Source::Broker => VIA,
            Source::Cni => VIA_CNI,
        },
    )?;
    Ok(Admitted { caller, _route })
}

/// Everything after the credentials: the pool permit is held for the rest of the request.
async fn run(
    state: &Arc<GatewayState>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Reason> {
    let Admitted { caller, _route } = admit(state, &headers).await?;
    let bytes = read_capped_body_with(state, &headers, body, BODY_CAP_BYTES).await?;
    const MALFORMED: Reason = Reason::InvalidRequest(
        "invalid_request_error: the body must be {\"events\": [...]} with at most 100 events",
    );
    if has_duplicate_top_level_key(&bytes) {
        return Err(Reason::InvalidRequest(
            "invalid_request_error: the body repeats a top-level key",
        ));
    }
    let batch: Batch = serde_json::from_slice(&bytes).map_err(|_| MALFORMED)?;
    if batch.events.len() > MAX_EVENTS {
        return Err(MALFORMED);
    }
    let source = Source::parse(batch.source.as_deref()).ok_or(MALFORMED)?;
    if source != caller {
        tracing::warn!(
            caller = caller.as_str(),
            source = source.as_str(),
            "egress events refused: the source does not match the caller's identity"
        );
        return Err(Reason::NotPermitted);
    }
    let sent = batch.events.len();
    let now = state.egress_limits.now_utc();
    let mut valid = Vec::with_capacity(sent);
    let mut invalid = 0usize;
    for v in batch.events {
        match validate(v, now, source) {
            Ok(e) => valid.push(e),
            Err(why) => {
                invalid += 1;
                tracing::debug!(why, "an egress event was skipped");
            }
        }
    }
    if sent > 0 && valid.is_empty() {
        EgressCounts::invalid(invalid as u64);
        return Err(Reason::InvalidRequest(
            "invalid_request_error: no event in the batch is valid",
        ));
    }
    let (mut limited, mut kept) = (0u64, Vec::with_capacity(valid.len()));
    for e in valid {
        let key = e.principal.map(|p| p.to_string());
        if state
            .egress_limits
            .allow(source, key.as_deref(), e.count as u64)
        {
            kept.push(e);
        } else {
            limited += e.count as u64;
        }
    }
    EgressCounts::rate_limited(source.as_str(), limited);
    EgressCounts::invalid(invalid as u64);
    let stored = if kept.is_empty() {
        egress::Ingested::default()
    } else {
        match egress::ingest(&state.pool, &kept).await {
            Ok(n) => n,
            Err(e) if e.downcast_ref::<egress::LockTimeout>().is_some() => return Ok(busy()),
            Err(e) => return Err(super::internal("storing egress events failed")(e)),
        }
    };
    EgressCounts::ingested(stored.stored as u64, stored.folded as u64);
    EgressCounts::dropped_erased(stored.dropped_erased as u64);
    // `accepted` counts the events that were stored (own row or folded); the ones dropped because their user is erased are in `dropped`.
    let body = serde_json::json!({"accepted": kept.len() - stored.dropped_erased as usize, "folded": stored.folded, "dropped": stored.dropped_erased, "invalid": invalid, "rate_limited": limited});
    Ok((StatusCode::OK, axum::Json(body)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn dests_are_host_port_only() {
        for ok in [
            "evil.example.net:443",
            "10.1.2.3:5432",
            "[2001:db8::1]:443",
            "a_b-c.d:1",
            "localhost:65535",
        ] {
            assert!(valid_dest(ok), "{ok}");
        }
        for bad in [
            "",
            "host",
            "host:",
            ":443",
            "host:0",
            "host:65536",
            "host:443/path",
            "host:443?q=1",
            "http://host:443",
            "user@host:443",
            "host :443",
            "host:44\n3",
            "ho\u{0}st:443",
            "2001:db8::1:443",
            "[::1]",
            "[nope]:443",
            "host:+80",
            "ho/st:80",
            &format!("{}:80", "a".repeat(255)),
        ] {
            assert!(!valid_dest(bad), "{bad:?}");
        }
    }

    #[test]
    fn ingest_accepts_the_scope_reasons_from_the_broker_only() {
        let now = Utc::now();
        let event = |reason: &str| {
            serde_json::json!({
                "entry": "web", "dest": "a.example:443", "reason": reason,
                "at": now.to_rfc3339(), "count": 1
            })
        };
        for reason in ["out_of_scope", "path_not_allowed"] {
            let got = validate(event(reason), now, Source::Broker).expect(reason);
            assert_eq!(got.reason, reason);
            assert_eq!(
                validate(event(reason), now, Source::Cni).unwrap_err(),
                "reason"
            );
        }
    }

    #[test]
    fn ingest_accepts_the_job_reasons_from_the_broker_and_refuses_an_unknown_word() {
        let now = Utc::now();
        let event = |reason: &str| {
            serde_json::json!({
                "entry": "web", "dest": "a.example:443", "reason": reason,
                "at": now.to_rfc3339(), "count": 1
            })
        };
        for reason in [
            "job_ended",
            "job_unknown",
            "registry_unavailable",
            "peer_mismatch",
            "peer_unregistered",
        ] {
            let got = validate(event(reason), now, Source::Broker).expect(reason);
            assert_eq!(got.reason, reason);
            assert_eq!(
                validate(event(reason), now, Source::Cni).unwrap_err(),
                "reason"
            );
        }
        assert_eq!(
            validate(event("job_revoked"), now, Source::Broker).unwrap_err(),
            "reason"
        );
    }

    #[test]
    fn a_host_less_gate_refusal_event_is_stored() {
        let now = Utc::now();
        // The destination the broker reports for a job-gate refusal on an entry with no host.
        let v = serde_json::json!({
            "entry": "t-db", "dest": "-:1", "reason": "job_ended",
            "at": now.to_rfc3339(), "count": 1
        });
        let got = validate(v, now, Source::Broker).expect("stored");
        assert_eq!(got.dest, "-:1");
        assert!(!valid_dest("-:0"));
    }

    #[test]
    fn each_source_takes_only_its_own_reasons() {
        for r in EgressReason::ALL {
            let cni = r == EgressReason::NetworkPolicy;
            assert_eq!(Source::Cni.takes(r), cni, "{r:?}");
            assert_eq!(Source::Broker.takes(r), !cni, "{r:?}");
        }
        assert_eq!(Source::parse(None), Some(Source::Broker));
        assert_eq!(Source::parse(Some("cni")), Some(Source::Cni));
        assert_eq!(Source::parse(Some("CNI")), None);
        assert_eq!(Source::parse(Some("")), None);
    }

    #[test]
    fn the_buckets_refill_and_a_principal_cannot_spend_anothers() {
        let clock = super::super::exchange::ManualClock::default();
        let l = EgressLimits::new(clock.clock());
        assert!(l.allow(Source::Broker, Some("a"), 500));
        assert!(!l.allow(Source::Broker, Some("a"), 1), "burst spent");
        assert!(
            l.allow(Source::Broker, Some("b"), 1),
            "another principal has its own bucket"
        );
        clock.advance(Duration::from_secs(1));
        assert!(
            l.allow(Source::Broker, Some("a"), 100) && !l.allow(Source::Broker, Some("a"), 1),
            "100 per second refill"
        );
        assert!(
            l.allow(Source::Broker, None, 1000) && !l.allow(Source::Broker, None, 1),
            "the source bucket is separate"
        );
        assert!(
            l.allow(Source::Cni, None, 1000) && !l.allow(Source::Cni, None, 1),
            "and so is each source's"
        );
    }
}
