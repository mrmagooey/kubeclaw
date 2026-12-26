//! The access-log (ALS gRPC) consumer (N3, spec 5.6 and 5.7): audit lines, egress events, request metrics, and the
//! slot book's refresh, release, expiry and re-adoption.
//!
//! The ext_authz adapter already records everything for a request it denied. An Allow records nothing there: this
//! consumer does, from the access log, with the same audit line formats the Rust handlers write.
//!
//! Two rules bind every line. The ALS `request.path` can carry a query-stamped secret, so it is never read, stored
//! or logged; the only request fields read are `authority` (when a slot lacks its own destination) and the byte
//! counts. And an `HttpAccessLogEntry` is never formatted at all (prost's derived `Debug` prints paths and headers).

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use tonic::{Request, Response, Status, Streaming};

use super::api::envoy::data::accesslog::v3::{
    AccessLogCommon, AccessLogType, HttpAccessLogEntry, ResponseFlags,
};
use super::api::envoy::service::accesslog::v3::{
    access_log_service_server::AccessLogService, stream_access_logs_message::LogEntries,
    StreamAccessLogsMessage, StreamAccessLogsResponse,
};
use super::slots::{SlotBook, SlotInfo};
use crate::connect::{
    audit_public_close, audit_public_connect, audit_tunnel, audit_tunnel_close, ConnectKind,
    MAX_PUBLIC_CONNECTS_PER_PRINCIPAL, MAX_TUNNELS_PER_ENTRY,
};
use crate::decision::{CapKind, Route};
use crate::egress_report::{Reason, Who};
use crate::metrics::Outcome;
use crate::proxy::{audit_line, public_audit_line, AppState, PublicDecision};

/// The dynamic-metadata namespace ext_authz files `CheckResponse.dynamic_metadata` under
/// (`testkit::SLOT_METADATA_NAMESPACE`, with `SLOT_CARRIER == DynamicMetadata`).
/// The `name:` of the control routes in `envoy.yaml` (ext_authz disabled, never metered).
pub const CONTROL_ROUTE: &str = "control";

pub const SLOT_NAMESPACE: &str = "envoy.filters.http.ext_authz";

/// Re-adoption is allowed only this long after the process started or after an access-log stream (re)connected.
/// Every open tunnel is reported again within one flush interval (2 s), so five intervals leaves ample margin, and a
/// forged or stale entry after that cannot take a cap slot.
pub const ADOPT_WINDOW: Duration = Duration::from_secs(10);

/// No more slots than this are ever adopted into the book in total. The per-key cap (8 tunnels or websockets per
/// entry, 32 public CONNECTs per principal) bounds each key; this bounds the sum, whatever the number of keys.
pub const ADOPT_TOTAL_MAX: usize = 4096;

/// The `kind` label of `kubeclaw_broker_egress_events_dropped_total` for a slot value that failed to decode.
const DROP_BAD_SLOT: &str = "als_slot";
/// The same counter's label for a re-adoption the gate refused.
const DROP_ADOPT_REFUSED: &str = "als_adopt";

/// What an access-log entry says about the stream it belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryKind {
    /// The tunnel (CONNECT or upgrade) was established.
    Open,
    /// The periodic flush of a stream that is still open.
    Refresh,
    /// The stream ended.
    Close,
}

impl EntryKind {
    /// `None` for every other log type: those entries are ignored.
    pub(crate) fn of(access_log_type: i32) -> Option<EntryKind> {
        match AccessLogType::try_from(access_log_type).ok()? {
            AccessLogType::DownstreamTunnelSuccessfullyEstablished => Some(EntryKind::Open),
            AccessLogType::DownstreamPeriodic => Some(EntryKind::Refresh),
            AccessLogType::DownstreamEnd => Some(EntryKind::Close),
            _ => None,
        }
    }
}

/// The closed-set reason of a data-plane failure, from Envoy's response flags and the upstream transport failure
/// reason. `None` is not a failure the broker reports: a downstream disconnect (`DC`), an idle-timeout close (`SI`),
/// a delay injection (`DI`) or no flag at all.
pub(crate) fn reason_of(flags: &ResponseFlags, details: &str) -> Option<Reason> {
    if flags.upstream_connection_failure {
        let tls = ["CERTIFICATE_VERIFY_FAILED", "SSL", "handshake"]
            .iter()
            .any(|w| details.contains(w));
        return Some(if tls {
            Reason::TlsFailed
        } else {
            Reason::DialFailed
        });
    }
    let upstream = flags.upstream_request_timeout
        || flags.upstream_remote_reset
        || flags.upstream_retry_limit_exceeded
        || flags.upstream_connection_termination
        || flags.upstream_overflow
        || flags.no_healthy_upstream
        || flags.upstream_protocol_error;
    upstream.then_some(Reason::UpstreamError)
}

/// The slot value the entry carries (dynamic metadata, `SLOT_CARRIER`).
fn slot_value(common: &AccessLogCommon) -> Option<&str> {
    let field = common
        .metadata
        .as_ref()?
        .filter_metadata
        .get(SLOT_NAMESPACE)?
        .fields
        .get(super::authz::SLOT_FIELD)?;
    match field.kind.as_ref()? {
        prost_types::value::Kind::StringValue(s) => Some(s.as_str()),
        _ => None,
    }
}

/// `/<first segment>` of a request target (`/s/` for the dynamic prefix), cut before any query: the only part of the
/// path this consumer ever looks at, and it is dropped after the label is derived.
fn first_segment_probe(path: &str) -> String {
    let path = path.split(['?', '#']).next().unwrap_or("");
    let trimmed = path.strip_prefix('/').unwrap_or(path);
    let (seg, more) = match trimmed.split_once('/') {
        Some((seg, _)) => (seg, true),
        None => (trimmed, false),
    };
    if seg == "s" && more {
        "/s/".to_string()
    } else {
        format!("/{seg}")
    }
}

fn who_of(info: &SlotInfo) -> Who<'_> {
    Who {
        principal: &info.principal,
        workload: &info.workload,
        turn: info.turn.as_deref().unwrap_or(""),
        scope_root: &info.scope_root,
        note: None,
    }
}

/// The requested `host:port` of a CONNECT (`host=` of its audit line).
fn connect_host(info: &SlotInfo) -> &str {
    &info.audit.authority
}

/// The `entry` label of `kubeclaw_broker_requests_total`, the one the Rust handlers record.
fn metrics_label(info: &SlotInfo) -> &str {
    if info.route == Route::Dynamic {
        crate::metrics::ENTRY_DYNAMIC
    } else {
        &info.entry
    }
}

fn dynamic_ids(info: &SlotInfo) -> (uuid::Uuid, Option<uuid::Uuid>) {
    let svc = info
        .entry
        .strip_prefix("svc:")
        .and_then(|s| s.parse().ok())
        .unwrap_or_default();
    let owner = info.audit.owner.as_deref().and_then(|o| o.parse().ok());
    (svc, owner)
}

/// The audit line (and event) of a data-plane failure of a stream the broker's decision allowed, as the Rust
/// handler for the slot's route writes it.
fn audit_failure(info: &SlotInfo, reason: Reason) {
    let (who, entry, dest) = (who_of(info), info.entry.as_str(), info.audit.dest.as_str());
    match info.route {
        Route::Tunnel => audit_tunnel("connect", who, entry, dest, "denied", Some(reason)),
        Route::WebSocket => audit_tunnel("ws", who, entry, dest, "denied", Some(reason)),
        Route::PublicConnect => {
            let kind = ConnectKind::from_word(&info.audit.kind);
            audit_public_connect(
                kind,
                who,
                entry,
                connect_host(info),
                dest,
                "denied",
                Some(reason),
            );
        }
        Route::Static => audit_line(who, entry, dest, "error", Some(reason)),
        Route::Public => {
            let port = info
                .audit
                .kind
                .strip_prefix("public:")
                .and_then(|p| p.parse().ok());
            public_audit_line(
                who,
                entry,
                dest,
                port,
                PublicDecision::Error,
                None,
                Some(reason),
            );
        }
        Route::Dynamic => {
            let (svc, owner) = dynamic_ids(info);
            let pri = info.audit.pri.as_deref().unwrap_or("");
            crate::dynamic::audit_who(who, pri, svc, owner, dest, "error", Some(reason));
        }
    }
}

/// The "allowed" audit line of a tunnel or websocket the upstream accepted (written once, when first seen).
fn audit_established(info: &SlotInfo) {
    let (who, entry, dest) = (who_of(info), info.entry.as_str(), info.audit.dest.as_str());
    match info.route {
        Route::Tunnel => audit_tunnel("connect", who, entry, dest, "allowed", None),
        Route::WebSocket => audit_tunnel("ws", who, entry, dest, "allowed", None),
        Route::PublicConnect => {
            let kind = ConnectKind::from_word(&info.audit.kind);
            audit_public_connect(kind, who, entry, connect_host(info), dest, "allowed", None);
        }
        _ => {}
    }
}

/// The close line of a tunnel or websocket: byte counts are the entry's final cumulative ones.
fn audit_closed(info: &SlotInfo, sent: u64, received: u64, duration_ms: u128) {
    let (who, entry, dest) = (who_of(info), info.entry.as_str(), info.audit.dest.as_str());
    match info.route {
        Route::PublicConnect => audit_public_close(
            ConnectKind::from_word(&info.audit.kind),
            who,
            entry,
            connect_host(info),
            dest,
            sent,
            received,
            duration_ms,
        ),
        _ => audit_tunnel_close(who, entry, dest, sent, received, duration_ms),
    }
}

/// The single audit line of a finished static, public or dynamic request that did not fail.
fn audit_served(info: &SlotInfo, status: u16) {
    let (who, entry, dest) = (who_of(info), info.entry.as_str(), info.audit.dest.as_str());
    match info.route {
        Route::Static => audit_line(who, entry, dest, "allowed", None),
        Route::Public => {
            let port = info
                .audit
                .kind
                .strip_prefix("public:")
                .and_then(|p| p.parse().ok());
            public_audit_line(
                who,
                entry,
                dest,
                port,
                PublicDecision::Allowed,
                Some(status),
                None,
            );
        }
        Route::Dynamic => {
            let (svc, owner) = dynamic_ids(info);
            let pri = info.audit.pri.as_deref().unwrap_or("");
            crate::dynamic::audit_who(who, pri, svc, owner, dest, "allowed", None);
        }
        _ => {}
    }
}

fn duration_ms(common: &AccessLogCommon) -> u128 {
    common.duration.as_ref().map_or(0, |d| {
        u128::try_from(d.seconds).unwrap_or(0) * 1000
            + u128::try_from(d.nanos / 1_000_000).unwrap_or(0)
    })
}

/// The access-log service. One instance serves every stream; `book` is shared with the ext_authz adapter.
pub struct AlsService {
    state: Arc<AppState>,
    book: Arc<SlotBook>,
    clock: Box<dyn Fn() -> Instant + Send + Sync>,
    process_started: Instant,
    window: Duration,
    adopt_total: usize,
    /// Ids whose "established" line is written (or deliberately not, for an adopted slot). Pruned against the book.
    announced: Mutex<HashSet<[u8; 16]>>,
    streams: AtomicU64,
}

impl AlsService {
    pub fn new(state: Arc<AppState>, book: Arc<SlotBook>) -> Self {
        Self::with_clock(state, book, Instant::now, ADOPT_WINDOW)
    }

    /// `clock` must be the clock `book` was built with, so windows and slot ages agree.
    pub fn with_clock(
        state: Arc<AppState>,
        book: Arc<SlotBook>,
        clock: impl Fn() -> Instant + Send + Sync + 'static,
        window: Duration,
    ) -> Self {
        let process_started = clock();
        AlsService {
            state,
            book,
            clock: Box::new(clock),
            process_started,
            window,
            adopt_total: ADOPT_TOTAL_MAX,
            announced: Mutex::new(HashSet::new()),
            streams: AtomicU64::new(0),
        }
    }

    /// Lowers the total adoption bound (tests; production keeps `ADOPT_TOTAL_MAX`).
    pub fn with_adopt_total(mut self, total: usize) -> Self {
        self.adopt_total = total.min(ADOPT_TOTAL_MAX);
        self
    }

    /// Frees expired slots and forgets the "established" marks of slots that are gone. Returns how many expired.
    pub fn sweep(&self) -> usize {
        let n = self.book.expire();
        self.prune();
        n
    }

    fn prune(&self) {
        self.announced
            .lock()
            .unwrap()
            .retain(|id| self.book.holds(id));
    }

    /// A background task running `sweep` every `every` (production: 1 s).
    pub fn spawn_expiry(self: &Arc<Self>, every: Duration) -> tokio::task::JoinHandle<()> {
        let this = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(every);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                this.sweep();
            }
        })
    }

    /// The access-log stream `stream` ended or broke: Envoy can no longer report its slots.
    pub fn stream_ended(&self, stream: u64) {
        self.book.release_stream(stream);
        self.prune();
    }

    /// Opens a stream: its id and the instant its re-adoption window starts.
    pub fn stream_started(&self) -> (u64, Instant) {
        (self.streams.fetch_add(1, Ordering::SeqCst), (self.clock)())
    }

    fn in_window(&self, stream_started: Instant) -> bool {
        let now = (self.clock)();
        let since = |t: Instant| now.saturating_duration_since(t) <= self.window;
        since(stream_started) || since(self.process_started)
    }

    /// Handles one batch of entries from stream `stream`, which started at `stream_started`.
    pub fn process(&self, stream: u64, stream_started: Instant, entries: &[HttpAccessLogEntry]) {
        for e in entries {
            #[cfg(feature = "test-support")]
            super::testkit::record_als_entry(e);
            self.entry(stream, stream_started, e);
        }
    }

    fn entry(&self, stream: u64, started: Instant, e: &HttpAccessLogEntry) {
        let Some(common) = e.common_properties.as_ref() else {
            return;
        };
        let Some(kind) = EntryKind::of(common.access_log_type) else {
            return;
        };
        let flags = common.response_flags.unwrap_or_default();
        // The adapter answered this request itself (a deny): it already recorded metrics, audit and event. A request
        // with no slot is the same thing seen from the other side.
        if flags.unauthorized_details.is_some() {
            return;
        }
        let Some(raw) = slot_value(common) else {
            // No slot: an Allow always carries one, so a final entry without it is a reply Envoy made itself (the
            // 413 of the buffer filter, an ext_authz error or timeout, an overload 503).
            if kind == EntryKind::Close {
                self.local_reply(e, common);
            }
            return;
        };
        let info = match SlotInfo::decode(raw) {
            Ok(info) => info,
            Err(_) => {
                crate::metrics::egress_events_dropped(DROP_BAD_SLOT, 1);
                return;
            }
        };
        match kind {
            EntryKind::Open => self.seen(&info, stream, started),
            // Envoy's periodic flush starts when the stream is created, so a CONNECT or upgrade that is still
            // dialling emits periodic entries too. Those carry no response code (probed on the pinned image: the
            // 200 / 101 is set once the tunnel is up); they keep the slot alive but are not an established tunnel.
            EntryKind::Refresh if !tunnel_is_up(&info, e) => self.keep_alive(&info, stream),
            EntryKind::Refresh => self.seen(&info, stream, started),
            EntryKind::Close => self.closed(&info, e, common, &flags),
        }
    }

    /// Counts a reply Envoy made itself, as the Rust plane counts the same refusal, under the label of the FIRST path
    /// segment only (the rule of `decision::path_entry_label`). Nothing else of the path or query is kept.
    fn local_reply(&self, e: &HttpAccessLogEntry, common: &AccessLogCommon) {
        // Only a reply Envoy itself generated: its response code details name the local reply (`via_upstream` is an
        // upstream answer). The control routes (`/keys`, `/healthz`, ...; route name `control`) are never metered,
        // as on the Rust plane.
        let details = e
            .response
            .as_ref()
            .map_or("", |r| r.response_code_details.as_str());
        if common.route_name == CONTROL_ROUTE || details.is_empty() || details == "via_upstream" {
            return;
        }
        let code = e
            .response
            .as_ref()
            .and_then(|r| r.response_code)
            .unwrap_or(0);
        let Some(status) = u16::try_from(code)
            .ok()
            .and_then(|c| StatusCode::from_u16(c).ok())
        else {
            return;
        };
        let path = e.request.as_ref().map_or("", |r| r.path.as_str());
        let label = crate::decision::path_entry_label(&self.state, &first_segment_probe(path));
        crate::metrics::record_request(&label, Outcome::classify(status, false));
    }

    /// An entry of a stream that is still dialling: extends a slot this process holds, nothing else (no adoption,
    /// no "established" audit line, no request metric).
    fn keep_alive(&self, info: &SlotInfo, stream: u64) {
        if info.kind.is_some() {
            self.book.refresh(&info.id, stream);
        }
    }

    /// An entry of a stream that is open: extend the slot, or re-adopt it when the gate allows.
    fn seen(&self, info: &SlotInfo, stream: u64, started: Instant) {
        if info.kind.is_none() {
            return;
        }
        let known = self.book.refresh(&info.id, stream);
        if !known && !self.adopt(info, stream, started) {
            return;
        }
        let first = self.announced.lock().unwrap().insert(info.id);
        // An adopted slot was audited by the process that took it; only a slot this process took is announced.
        if first && known {
            audit_established(info);
            // The Rust plane counts a tunnel when it is established, so an Envoy kill (no Close) still counts it.
            crate::metrics::record_request(metrics_label(info), Outcome::Ok);
        }
    }

    /// The re-adoption gate (carried item 3): inside the window, only for an entry in the current catalog, within the
    /// total bound and the kind's cap for the key, and never for an id released in this process (the book checks).
    fn adopt(&self, info: &SlotInfo, stream: u64, started: Instant) -> bool {
        let Some(kind) = info.kind else { return false };
        let allowed = self.in_window(started)
            && self
                .state
                .catalog
                .entries()
                .iter()
                .any(|c| c.id == info.entry);
        let (concurrency, cap) = match kind {
            CapKind::Tunnel => (&self.state.tunnel_concurrency, MAX_TUNNELS_PER_ENTRY),
            CapKind::WebSocket => (&self.state.ws_concurrency, MAX_TUNNELS_PER_ENTRY),
            CapKind::PublicConnect => (
                &self.state.public_connect_concurrency,
                MAX_PUBLIC_CONNECTS_PER_PRINCIPAL,
            ),
        };
        let adopted = allowed
            && self
                .book
                .adopt_bounded(info, concurrency, stream, self.adopt_total, cap);
        if !adopted {
            crate::metrics::egress_events_dropped(DROP_ADOPT_REFUSED, 1);
        }
        if adopted {
            self.announced.lock().unwrap().insert(info.id);
        }
        adopted
    }

    /// The final entry of a stream: release the slot, then account for the request.
    fn closed(
        &self,
        info: &SlotInfo,
        e: &HttpAccessLogEntry,
        common: &AccessLogCommon,
        flags: &ResponseFlags,
    ) {
        let capped = info.kind.is_some();
        let age = self.book.close(&info.id);
        let was_announced = self.announced.lock().unwrap().remove(&info.id);
        if capped && age.is_none() && !was_announced {
            // Not a stream this process holds or ever saw (a stranger after a restart, an expired slot, a
            // duplicate): nothing of ours to account for.
            return;
        }
        let reason = reason_of(flags, &common.upstream_transport_failure_reason);
        let code = e
            .response
            .as_ref()
            .and_then(|r| r.response_code)
            .unwrap_or(0);
        let status = match (code, reason) {
            // A stream that ended with no response code at all: the client went away, or the upstream failed.
            (0, None) => StatusCode::from_u16(499).unwrap_or(StatusCode::BAD_REQUEST),
            (0, Some(_)) => StatusCode::BAD_GATEWAY,
            (c, _) => u16::try_from(c)
                .ok()
                .and_then(|c| StatusCode::from_u16(c).ok())
                .unwrap_or(StatusCode::BAD_GATEWAY),
        };
        let replied = flags_empty(flags);
        // A reply Envoy made itself to a request the decision allowed (the 413 of the body cap): counted as the
        // refusal it is, with no audit line and no event, as the Rust plane refuses the body before any decision.
        if !capped && reason.is_none() && replied && is_local_reply(e) {
            crate::metrics::record_request(metrics_label(info), Outcome::classify(status, false));
            return;
        }
        // A stream that was established is already counted (at its first Open); the rest are counted here.
        if !(capped && was_announced) {
            crate::metrics::record_request(metrics_label(info), Outcome::classify(status, replied));
        }
        match (capped, reason, was_announced) {
            // The upstream never accepted: the Rust handler writes a refusal line and no close line.
            (true, Some(reason), false) => audit_failure(info, reason),
            // A websocket upgrade the upstream answered normally (not 101): Rust writes `relayed`, no close line.
            (true, None, false) if info.route == Route::WebSocket && code != 0 && code != 101 => {
                let (who, entry) = (who_of(info), info.entry.as_str());
                audit_tunnel("ws", who, entry, &info.audit.dest, "relayed", None);
            }
            (true, _, announced) => {
                if !announced {
                    audit_established(info);
                }
                let sent = e.request.as_ref().map_or(0, |r| r.request_body_bytes);
                let received = e.response.as_ref().map_or(0, |r| r.response_body_bytes);
                let ms = age.map_or_else(|| duration_ms(common), |a| a.as_millis());
                audit_closed(info, sent, received, ms);
            }
            (false, Some(reason), _) => audit_failure(info, reason),
            (false, None, _) => audit_served(info, status.as_u16()),
        }
    }
}

/// Whether a periodic entry shows the tunnel is up: the response code is the one that opens it, 101 on a WebSocket
/// route and 200 on a CONNECT route. A dial in progress has no code; a WebSocket answered with another status and a
/// held-open body is not an upgrade (the Rust plane says `relayed`), so it only keeps its slot alive.
fn tunnel_is_up(info: &SlotInfo, e: &HttpAccessLogEntry) -> bool {
    let want = if info.route == Route::WebSocket {
        101
    } else {
        200
    };
    e.response.as_ref().and_then(|r| r.response_code) == Some(want)
}

/// Whether the response was generated by Envoy (its response code details name the local reply) rather than relayed
/// from the upstream (`via_upstream`).
fn is_local_reply(e: &HttpAccessLogEntry) -> bool {
    let details = e
        .response
        .as_ref()
        .map_or("", |r| r.response_code_details.as_str());
    !details.is_empty() && details != "via_upstream"
}

/// Whether Envoy set no response flag at all: an upstream replied (or the tunnel ended normally).
fn flags_empty(f: &ResponseFlags) -> bool {
    *f == ResponseFlags::default()
}

#[tonic::async_trait]
impl AccessLogService for AlsService {
    async fn stream_access_logs(
        &self,
        request: Request<Streaming<StreamAccessLogsMessage>>,
    ) -> Result<Response<StreamAccessLogsResponse>, Status> {
        let (id, started) = self.stream_started();
        let mut stream = request.into_inner();
        // A clean end and a break both mean Envoy can no longer report this stream's slots.
        while let Ok(Some(message)) = stream.message().await {
            if let Some(LogEntries::HttpLogs(h)) = message.log_entries {
                self.process(id, started, &h.log_entry);
            }
        }
        self.stream_ended(id);
        Ok(Response::new(StreamAccessLogsResponse {}))
    }
}

#[cfg(test)]
#[path = "als_tests.rs"]
mod tests;
