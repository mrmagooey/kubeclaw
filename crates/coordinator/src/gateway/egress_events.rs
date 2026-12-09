//! `POST /v1/egress-events` (docs/specs/2026-12-09-v2-egress-visibility.md V3-V6): the broker's reports of denied or failed outbound
//! attempts, stored aggregated in `egress_event` with the job, turn and tool they belong to.
//!
//! Authentication is an `egress-report` token (type `egress-report`, audience `coordinator`) in `Authorization: Bearer`; no other token
//! type verifies, and a delegation, broker, tool or identity token is a 401. Only the broker mints one.
//!
//! **No passthrough.** A workload reaches the coordinator's gateway listener only through the broker's `kubeclaw-gateway` passthrough
//! route (the NetworkPolicy admits the broker alone on 9003), and the passthrough strips the caller's `Authorization` header and
//! forwards everything else, so a workload's request can never carry a bearer token here. As defence in depth the route also refuses
//! (403) any request that carries a workload credential header (`x-api-key`, `x-kubeclaw-delegation` or `x-kubeclaw-token`): the
//! broker's own reporter never sends one, and a request that has one came from a workload through the passthrough.
//!
//! Status codes (the broker drops a batch on a 4xx other than 408 and 429, and retries on 5xx, 408 and 429):
//! - 200: the batch was accepted (`accepted` counts the events stored; `dropped` those of an erased user). Events that failed validation were skipped and counted, events over a rate limit were dropped and
//!   counted, so one bad event never loses the batch.
//! - 400: the request is malformed (not JSON, a repeated top-level key, no `events` array, more than 100 events, or a non-empty batch
//!   in which no event is valid).
//! - 401: no token, or a token that is not a valid `egress-report` token. 403: workload credential headers (see above).
//! - 413 / 408: body over 64 KiB / a stalled body. 429 with `Retry-After: 1`: the `egress` pool or its per-caller cap is full.
//! - 500: the database failed (the broker retries).

use super::error::Reason;
use super::metrics::EgressCounts;
use super::wire::{has_duplicate_top_level_key, read_capped_body_with};
use super::{permits::Pool, GatewayState};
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
/// The per-caller key of the `egress` pool: every report comes from the broker.
const VIA: &str = "egress-report";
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
    source: Mutex<Bucket>,
}

impl EgressLimits {
    pub fn new(clock: super::exchange::Clock) -> Self {
        let now = clock();
        EgressLimits {
            clock,
            base_utc: Utc::now(),
            base_instant: now,
            principals: Mutex::default(),
            source: Mutex::new(Bucket {
                tokens: SOURCE_BURST,
                last: now,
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

    /// Takes `n` events from the bucket of `principal` (`None`: the source bucket). An event is charged at most one burst, so an event
    /// whose folded count is larger than the burst still passes once on a full bucket.
    fn allow(&self, principal: Option<&str>, n: u64) -> bool {
        let now = (self.clock)();
        let n = n as f64;
        let Some(p) = principal else {
            return Self::take(
                &mut self.source.lock().unwrap_or_else(|e| e.into_inner()),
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
fn validate(v: serde_json::Value, now: DateTime<Utc>) -> Result<NewEvent, &'static str> {
    let raw: RawEvent = serde_json::from_value(v).map_err(|_| "shape")?;
    let entry = strip_format(&raw.entry);
    if !clean_field(&entry, MAX_FIELD_BYTES) {
        return Err("entry");
    }
    if !valid_dest(&raw.dest) {
        return Err("dest");
    }
    let Some(reason) = EgressReason::ALL.iter().find(|r| r.as_str() == raw.reason) else {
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
    Ok(NewEvent {
        source: "broker",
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

/// Everything after the credentials: the pool permit is held for the rest of the request.
async fn run(
    state: &Arc<GatewayState>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Reason> {
    let pre_auth = state.take_pre_auth()?;
    if WORKLOAD_CREDENTIAL_HEADERS
        .iter()
        .any(|h| headers.contains_key(*h))
    {
        tracing::debug!("egress events refused: the request carries a workload credential header (it came through the broker passthrough)");
        return Err(Reason::NotPermitted);
    }
    let token = bearer(&headers)?;
    state
        .keyring
        .verifying_only()
        .verify_egress_report(token)
        .map_err(|e| {
            tracing::warn!(error = ?e, "egress events refused an egress-report token");
            Reason::BadToken
        })?;
    let _route = state.promote(pre_auth, Pool::Egress, VIA)?;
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
    let sent = batch.events.len();
    let now = state.egress_limits.now_utc();
    let mut valid = Vec::with_capacity(sent);
    let mut invalid = 0usize;
    for v in batch.events {
        match validate(v, now) {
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
        if state.egress_limits.allow(key.as_deref(), e.count as u64) {
            kept.push(e);
        } else {
            limited += e.count as u64;
        }
    }
    EgressCounts::rate_limited("broker", limited);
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
    fn the_buckets_refill_and_a_principal_cannot_spend_anothers() {
        let clock = super::super::exchange::ManualClock::default();
        let l = EgressLimits::new(clock.clock());
        assert!(l.allow(Some("a"), 500));
        assert!(!l.allow(Some("a"), 1), "burst spent");
        assert!(
            l.allow(Some("b"), 1),
            "another principal has its own bucket"
        );
        clock.advance(Duration::from_secs(1));
        assert!(
            l.allow(Some("a"), 100) && !l.allow(Some("a"), 1),
            "100 per second refill"
        );
        assert!(
            l.allow(None, 1000) && !l.allow(None, 1),
            "the source bucket is separate"
        );
    }
}
