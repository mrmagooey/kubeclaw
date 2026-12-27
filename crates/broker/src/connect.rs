//! The CONNECT tunnel (spec T1/T3/T4/T5/T7/T8/T9/T13(ii)/T14/T15/T19): a
//! byte-opaque TCP passthrough on the SAME 8443 listener `proxy.rs` serves
//! everything else on.
//!
//! This is a genuinely parallel path, not a route `proxy_handler` could
//! add: axum's normal extractor stack consumes the request body (e.g. as
//! `Bytes`, the way `proxy_handler` does) before a handler body ever runs,
//! and once that happens `hyper::upgrade::on` can never fire -- the
//! upgrade must be taken from the original request the connection driver
//! holds, before any extractor has touched it. `is_connect` is checked by
//! `BrokerService` (`crates/broker/src/lib.rs`), a hand-rolled
//! `tower::Service` that sits in front of the axum `Router` on the same
//! listener and branches on `Method::CONNECT` before the request ever
//! reaches either `Router::call` or this module's `handle` -- that branch
//! is the whole reason `BrokerService` exists instead of an ordinary axum
//! route.
use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::Request;
use axum::http::{Method, StatusCode};
use axum::response::Response;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::catalog::{ipv4_is_denied, CatalogEntry, Destination, ServableCatalog};
use crate::decision::{decide, Allow, DecisionCtx, Mode, RequestMeta, Route, Verdict};
use crate::egress_report::{reason_word, Actor, Reason, Who};
use crate::proxy::{escape_for_audit_line, AppState};

/// T4 fix round 1, item 3: the seam that makes `resolve_and_check`'s DNS
/// lookup swappable for a test double. `#[async_trait]` (not a plain
/// `async fn` in the trait) so this stays object-safe -- `AppState` holds
/// this behind `Arc<dyn Resolver>`, and a plain trait with an `async fn`
/// cannot be turned into a trait object at all.
#[async_trait::async_trait]
pub trait Resolver: Send + Sync {
    async fn lookup(&self, host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>>;
}

/// The only resolver the shipped binary ever uses: `tokio::net::lookup_host`,
/// wrapped so it satisfies the object-safe `Resolver` trait above. Behavior
/// is byte-for-byte what `resolve_and_check` did before this seam existed.
pub struct TokioResolver;

#[async_trait::async_trait]
impl Resolver for TokioResolver {
    async fn lookup(&self, host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
        Ok(tokio::net::lookup_host((host, port)).await?.collect())
    }
}

/// A test double returning a fixed, canned answer regardless of `host`/
/// `port` -- what fix round 1's T4 mixed-DNS-answer tests use to construct
/// an answer containing both a denied and an allowed address without
/// depending on real DNS or a rebinding-capable name server.
#[doc(hidden)]
pub struct FixedResolver(pub Vec<SocketAddr>);

#[async_trait::async_trait]
impl Resolver for FixedResolver {
    async fn lookup(&self, _host: &str, _port: u16) -> std::io::Result<Vec<SocketAddr>> {
        Ok(self.0.clone())
    }
}

/// T8: no operator has asked this to vary; overridable only because a real
/// Signal/iMessage keepalive cadence is unknown at design time. Read once
/// at broker startup, not per-connection.
pub const DEFAULT_IDLE_TIMEOUT: Duration = crate::decision::timeouts::PIPE_IDLE;
/// T8: fixed, not configurable.
/// ponytail: a single global constant, not a per-entry catalog field --
/// nothing has asked for per-entry tuning yet. Upgrade path: add an
/// optional `max_concurrency` to `Destination::Tunnel` if that need shows
/// up, defaulting to this constant for every entry that omits it.
pub const MAX_TUNNELS_PER_ENTRY: usize = 8;
/// H9: concurrent public CONNECT pipes per `<entry-id>\n<sub>` (the token's principal). Fixed, not configurable.
pub const MAX_PUBLIC_CONNECTS_PER_PRINCIPAL: usize = 32;
/// H10: how long the pinned dial may take.
const PUBLIC_CONNECT_TIMEOUT: Duration = crate::decision::timeouts::PUBLIC_CONNECT;

/// Per-entry concurrency counters, guarding `MAX_TUNNELS_PER_ENTRY`. A
/// `Mutex<HashMap<..>>` rather than a concurrent map crate: this broker has
/// at most a handful of Tunnel entries (an operator-authored catalog), so
/// lock contention is not a real cost here, and this avoids a new
/// dependency for what a few lines of `std` already does.
#[derive(Default)]
pub struct TunnelConcurrency {
    counts: Mutex<std::collections::HashMap<String, usize>>,
}

/// RAII permit: acquired before dialing, released (decrementing the count)
/// on drop -- including on every early-return error path below, so a
/// denied or failed connect attempt never leaks a permit.
///
/// Holds an owned `Arc<TunnelConcurrency>` (cloned from `AppState`'s), not
/// a borrow of it: the permit outlives `handle`'s own stack frame -- it is
/// held by the `tokio::spawn`ed, `'static` copy task for as long as the
/// pipe stays open, long after `handle` has already returned its response.
///
/// `pub`: it is the type of `decision::CapSlot::permit`, a public field. Callers outside this module never construct
/// one directly; they only ever hold and eventually `drop` the value `try_acquire` hands back.
pub struct TunnelPermit {
    concurrency: Arc<TunnelConcurrency>,
    entry_id: String,
}

impl TunnelConcurrency {
    /// An associated function taking `&Arc<Self>` explicitly, rather than
    /// an arbitrary-self-type `self: &Arc<Self>` method, so the permit can
    /// clone (and hold onto) that `Arc` without relying on a receiver form
    /// that's easy to mis-call from a plain `&TunnelConcurrency`.
    ///
    /// `pub(crate)`: D3 Task 4's `websocket::handle` reuses this exact cap
    /// logic against its own, separate `AppState.ws_concurrency` instance
    /// rather than duplicating the check-then-increment.
    pub(crate) fn try_acquire(
        arc: &Arc<TunnelConcurrency>,
        entry_id: &str,
    ) -> Option<TunnelPermit> {
        Self::try_acquire_capped(arc, entry_id, MAX_TUNNELS_PER_ENTRY)
    }

    /// The cap-parameterised acquire (public CONNECT uses `MAX_PUBLIC_CONNECTS_PER_PRINCIPAL` with an
    /// `<entry-id>\n<sub>` key). A refused acquisition (including cap 0) leaves no key behind.
    pub(crate) fn try_acquire_capped(
        arc: &Arc<TunnelConcurrency>,
        key: &str,
        cap: usize,
    ) -> Option<TunnelPermit> {
        let mut counts = arc.counts.lock().unwrap();
        if counts.get(key).copied().unwrap_or(0) >= cap {
            return None;
        }
        *counts.entry(key.to_string()).or_insert(0) += 1;
        Some(TunnelPermit {
            concurrency: arc.clone(),
            entry_id: key.to_string(),
        })
    }

    /// Envoy plane re-adoption (N3): counts a slot an access-log entry reports for a stream this broker no longer
    /// holds a permit for. No cap check: the rebuilt count may exceed the cap, and new requests are then refused
    /// until it drains.
    pub(crate) fn adopt(arc: &Arc<TunnelConcurrency>, key: &str) -> TunnelPermit {
        *arc.counts.lock().unwrap().entry(key.to_string()).or_insert(0) += 1;
        TunnelPermit {
            concurrency: arc.clone(),
            entry_id: key.to_string(),
        }
    }

    /// How many permits (taken or adopted) `key` holds now.
    pub(crate) fn held(&self, key: &str) -> usize {
        self.counts.lock().unwrap().get(key).copied().unwrap_or(0)
    }

    /// Every permit held across all keys.
    #[cfg(feature = "test-support")]
    pub(crate) fn total_held(&self) -> usize {
        self.counts.lock().unwrap().values().sum()
    }

    #[cfg(test)]
    pub(crate) fn tracked_keys(&self) -> usize {
        self.counts.lock().unwrap().len()
    }
}

impl Drop for TunnelPermit {
    fn drop(&mut self) {
        let mut counts = self.concurrency.counts.lock().unwrap();
        let zero = match counts.get_mut(&self.entry_id) {
            Some(count) => {
                *count = count.saturating_sub(1);
                *count == 0
            }
            None => false,
        };
        if zero {
            counts.remove(&self.entry_id);
        }
    }
}

/// Whether `req` opens a tunnel rather than an ordinary brokered request.
/// Checked by `BrokerService::call` (`lib.rs`) before the request reaches
/// either this module or the axum `Router`.
pub fn is_connect(req: &Request) -> bool {
    req.method() == Method::CONNECT
}

fn plain_response(status: StatusCode) -> Response {
    Response::builder()
        .status(status)
        .body(Body::empty())
        .expect("a fixed status with an empty body is always a valid response")
}

/// T14: strip AT MOST ONE trailing dot -- not `str::trim_end_matches('.')`,
/// which strips an unbounded run of trailing dots (fix round 1, item 1: a
/// real bug caught by spec review -- `"example.com..".trim_end_matches('.')`
/// returns `"example.com"`, silently accepting two trailing dots as if they
/// were one). `strip_suffix` removes the suffix exactly once if present,
/// which is what "one trailing dot stripped" literally means.
fn strip_one_trailing_dot(s: &str) -> &str {
    s.strip_suffix('.').unwrap_or(s)
}

/// T14: exact match against `tunnel_host:tunnel_port`, ASCII-lowercased,
/// one trailing dot stripped. A CONNECT authority always carries an
/// explicit port (RFC 7230 §5.3.3) -- no default-port inference is
/// attempted or needed; an authority with no `:` (and therefore no parsed
/// port) is refused (`None`), not treated as a default port.
pub(crate) fn normalize_authority(authority: &str) -> Option<(String, u16)> {
    let (host, port) = authority.rsplit_once(':')?;
    let host = strip_one_trailing_dot(host).to_ascii_lowercase();
    let port: u16 = port.parse().ok()?;
    Some((host, port))
}

pub(crate) fn find_tunnel_entry<'a>(
    catalog: &'a ServableCatalog,
    host: &str,
    port: u16,
) -> Option<&'a CatalogEntry> {
    catalog.entries().iter().find(|e| match &e.destination {
        Destination::Tunnel {
            tunnel_host,
            tunnel_port,
        } => {
            strip_one_trailing_dot(tunnel_host).to_ascii_lowercase() == host && *tunnel_port == port
        }
        _ => false,
    })
}

/// Follow-up fix (item 8): the sink-push + eprintln tail `audit_tunnel` and
/// `audit_tunnel_close` both had, byte-for-byte identical, factored into one
/// small private fn both call -- so there is exactly one place that decides
/// where an already-formatted audit line goes. Takes the fully formatted
/// `line`, not the individual fields: each caller's own format string stays
/// its own (the two events have different fields), only the "now emit it"
/// tail is shared.
///
/// `pub(crate)`: final-review fix round -- `websocket::handle`'s own
/// upgrade-join and connection-driver error logging (findings #1/#2)
/// reuses this exact sink-push-plus-eprintln tail rather than a second
/// copy.
pub(crate) fn emit(line: String) {
    if let Some(sink) = crate::proxy::LOG_LINES.get() {
        sink.lock().unwrap().push(line.clone());
    }
    eprintln!("{line}");
}

/// T7: one audit line at establishment, one at close -- metadata only
/// (principal, entry, resolved destination, decision), never a body or a
/// token. Reuses `proxy.rs`'s `escape_for_audit_line` (spec E11) rather
/// than duplicating that escaping discipline: `principal` is
/// attacker-influenced (a JWT `sub` claim `token.rs` places no charset
/// constraint on), and `dest` is sourced from an unauthenticated caller's
/// raw CONNECT authority in a denial audit line, before any token has been
/// checked.
///
/// Fix round 1, item 2 (T7): also pushes into `proxy::LOG_LINES`, exactly
/// the way `proxy.rs`'s own `audit_line`/`opaque_error` do -- that sink is
/// what lets a test assert on audit-line *content*, not just infer it from
/// a passing test's stdout capture. A no-op until some test calls
/// `LOG_LINES.get_or_init(..)`; production pays nothing beyond the
/// `.get()` check.
///
/// Task 11 fix round 1 (T7): `reason` distinguishes WHY a denial happened
/// -- `resolve_and_check`'s deny-list hit and its own DNS/resolver failure
/// used to produce an identical line and an identical 403, which made a
/// hostname-into-a-denied-range e2e test pass just as well against a
/// broken resolver as against a real refusal (found in live verification,
/// not by construction). Every OTHER call site here still passes the
/// literal `"-"`: this reason vocabulary is specific to
/// `resolve_and_check`'s three outcomes (see `CheckError` below), not a
/// general "why was this denied" field for the whole handler -- the
/// client-visible response stays an opaque 403 across all of them either
/// way; only this internal audit line's detail changes.
///
/// `pub(crate)`: D3 Task 4's `websocket::handle` reuses this exact shape
/// for its own "ws" event audit lines rather than duplicating the
/// escaping/formatting discipline.
pub(crate) fn audit_tunnel(
    event: &str,
    who: Who<'_>,
    entry_id: &str,
    dest: &str,
    decision: &str,
    reason: Option<Reason>,
) {
    let principal = escape_for_audit_line(who.principal);
    let workload = escape_for_audit_line(who.workload);
    let dest_escaped = escape_for_audit_line(dest);
    let reason_word = reason_word(reason);
    let scope = who.scope_suffix();
    emit(format!(
        "kubeclaw-broker: tunnel_audit event={event} principal={principal} workload={workload} entry={entry_id} dest={dest_escaped} decision={decision} reason={reason_word}{scope}"
    ));
    if let Some(reason) = reason {
        crate::egress_report::report(entry_id, dest, reason, who);
    }
}

/// Follow-up fix (fu-batch item 1): a separate, small close-audit fn rather
/// than growing `audit_tunnel`'s own parameter list -- the close event is
/// the only one with byte/duration metrics to report, and stuffing them
/// into the shared `dest` field (the previous shape) made
/// `escape_for_audit_line` backslash-escape every `=`/space in
/// `"bytes_sent=21 bytes_received=21 duration_ms=1"`, producing
/// `dest=bytes_sent\=21\ bytes_received\=21\ duration_ms\=1` -- unreadable,
/// and it discarded the dialled address entirely. `dest` here is the real
/// dialled address (still escaped, like every other event's `dest`); the
/// three metrics are plain numbers appended as their own unescaped fields,
/// since a `u64`/`u128` can never contain a byte that needs escaping.
///
/// `pub(crate)`: D3 Task 4's `websocket::handle` reuses this exact shape
/// for its own pipe-close audit line.
pub(crate) fn audit_tunnel_close(
    who: Who<'_>,
    entry_id: &str,
    dest: &str,
    bytes_sent: u64,
    bytes_received: u64,
    duration_ms: u128,
) {
    let principal = escape_for_audit_line(who.principal);
    let workload = escape_for_audit_line(who.workload);
    let dest = escape_for_audit_line(dest);
    let scope = who.scope_suffix();
    emit(format!(
        "kubeclaw-broker: tunnel_audit event=close principal={principal} workload={workload} entry={entry_id} dest={dest} bytes_sent={bytes_sent} bytes_received={bytes_received} duration_ms={duration_ms} decision=closed reason=-{scope}"
    ));
}

/// T10: the `kind=` an audit line carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectKind {
    Public,
    Tcp,
}

impl ConnectKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            ConnectKind::Public => "public",
            ConnectKind::Tcp => "tcp",
        }
    }

    /// The kind a decision's `AuditCtx.kind` word names.
    pub(crate) fn from_word(word: &str) -> Self {
        if word == "tcp" {
            ConnectKind::Tcp
        } else {
            ConnectKind::Public
        }
    }

    /// The kind of a chosen (or matched) entry.
    pub(crate) fn of(entry: &CatalogEntry) -> Self {
        if matches!(entry.destination, Destination::Tcp { .. }) {
            ConnectKind::Tcp
        } else {
            ConnectKind::Public
        }
    }

    /// A denial with no chosen entry: `tcp` for a strict IPv4 literal (only a tcp entry could admit it) or when
    /// any candidate is a tcp entry (plan ruling 3), else `public` (item 2's lines, unchanged).
    pub(crate) fn denial(literal: bool, candidates: &[&CatalogEntry]) -> Self {
        if literal || candidates.iter().any(|e| Self::of(e) == ConnectKind::Tcp) {
            ConnectKind::Tcp
        } else {
            ConnectKind::Public
        }
    }
}

/// H11: the public CONNECT open/denial line. `kind=public|tcp` sits between `event=` and `principal=` so no Tunnel/WS
/// selector (`tunnel_audit event=connect principal=`) can match it. Same `emit` sink and escaping as `audit_tunnel`;
/// `host` is the requested `host:port` (attacker-influenced, so escaped like `dest`).
pub(crate) fn audit_public_connect(
    kind: ConnectKind,
    who: Who<'_>,
    entry_id: &str,
    host: &str,
    dest: &str,
    decision: &str,
    reason: Option<Reason>,
) {
    let (principal, workload) = (escape_for_audit_line(who.principal), escape_for_audit_line(who.workload));
    let (entry_escaped, host_escaped, dest) = (escape_for_audit_line(entry_id), escape_for_audit_line(host), escape_for_audit_line(dest));
    let reason_word = reason_word(reason);
    let scope = who.scope_suffix();
    emit(format!(
        "kubeclaw-broker: tunnel_audit event=connect kind={} principal={principal} workload={workload} entry={entry_escaped} host={host_escaped} dest={dest} decision={decision} reason={reason_word}{scope}",
        kind.as_str()
    ));
    if let Some(reason) = reason {
        // The requested `host:port` is what an operator needs to see; `dest` (the pinned address) is `-` on most refusals.
        crate::egress_report::report(entry_id, host, reason, who);
    }
}

/// H11: the close line, with the byte counts and duration of `audit_tunnel_close`.
pub(crate) fn audit_public_close(
    kind: ConnectKind,
    who: Who<'_>,
    entry_id: &str,
    host: &str,
    dest: &str,
    bytes_sent: u64,
    bytes_received: u64,
    duration_ms: u128,
) {
    let (principal, workload) = (escape_for_audit_line(who.principal), escape_for_audit_line(who.workload));
    let entry_id = escape_for_audit_line(entry_id);
    let (host, dest) = (escape_for_audit_line(host), escape_for_audit_line(dest));
    let scope = who.scope_suffix();
    emit(format!(
        "kubeclaw-broker: tunnel_audit event=close kind={} principal={principal} workload={workload} entry={entry_id} host={host} dest={dest} bytes_sent={bytes_sent} bytes_received={bytes_received} duration_ms={duration_ms} decision=closed reason=-{scope}",
        kind.as_str()
    ));
}

/// Task 11 fix round 1 (T7): `resolve_and_check`'s three distinct failure
/// shapes, kept apart so `handle`'s audit line can name WHY an attempt was
/// refused and, for the two shapes that did resolve an address, log that
/// resolved address rather than the caller's raw (unresolved) authority --
/// a plain `Result<SocketAddr, String>` collapsed all three into one
/// indistinguishable "denied" audit line, which made a hostname-resolves-
/// into-a-denied-range e2e test pass just as well on a broken resolver as
/// on a real deny-list hit. The client-facing response is unaffected --
/// `handle` still returns an opaque 403 for all three; only the internal
/// audit line's `reason=`/`dest` differ.
///
/// `pub(crate)`: D3 Task 4's `websocket::handle` reuses `resolve_and_check`
/// (and therefore this error type) directly, rather than re-resolving by
/// hand -- its variants are already implicitly `pub(crate)`-visible once
/// the enum itself is.
///
/// `Debug`: D3 fix round 2's own unit test on `resolve_and_check`'s
/// `exempt` parameter calls `.expect()` on a `Result<_, CheckError>`.
#[derive(Debug)]
pub(crate) enum CheckError {
    /// The resolver itself failed, or returned zero addresses -- no
    /// address was ever resolved, so there is nothing to log but the
    /// requested (unresolved) authority.
    Resolution(String),
    /// A resolved address matched the mandatory deny-list (T5) -- `addr`
    /// is the actual resolved address that was refused.
    Denied { addr: SocketAddr },
    /// A resolved address was not IPv4 -- this feature is IPv4-only;
    /// `addr` is the actual resolved (non-IPv4) address.
    NotIpv4 { addr: SocketAddr },
}

impl CheckError {
    /// The `reason=` value `handle` logs on the audit line -- see
    /// `audit_tunnel`'s own doc comment for why every OTHER call site in
    /// this file just passes the literal `"-"` instead.
    ///
    /// Test-only since the WebSocket handler decides in `decision/`; the
    /// `egress_report` tests pin the mapping.
    #[cfg(test)]
    pub(crate) fn reason(&self) -> Reason {
        match self {
            CheckError::Resolution(_) => Reason::DnsFailed,
            CheckError::Denied { .. } => Reason::DenyList,
            CheckError::NotIpv4 { .. } => Reason::NotIpv4,
        }
    }
}

/// Resolves `host` at connect time and checks EVERY resolved address
/// against the deny-list before returning any of them (T4/T5): a mixed DNS
/// answer (some addresses denied, some not) fails the WHOLE attempt, never
/// just the denied addresses -- a rebinding signal, not a menu to pick the
/// safe half of. The returned address is what gets dialed directly, by IP,
/// never by re-resolving `host` a second time (closes the TOCTOU where a
/// second lookup could return a different, unchecked address).
///
/// Final review, finding #3: this is stricter than the ordinary HTTP
/// path's `dns_filter::filter_addrs` on a mixed answer -- that
/// policy keeps every surviving (non-denied) address and dials one of
/// those, where this function fails the whole resolution instead; both
/// are fail-closed, they just draw the "how much of a mixed answer do
/// you trust" line in different places (documented identically at
/// `docs/PROJECT-STATE.md`'s own "address policy is stricter than the
/// HTTP path on a mixed DNS answer" note).
///
/// `exempt`: D3 fix round 2 (Task 5's spec review, finding #1) -- when
/// `true`, every resolved address skips the `ipv4_is_denied` check
/// entirely (still held to the IPv4-only rule below). `connect::handle`
/// (Tunnel) always passes `false`: Tunnel's stricter, unexempted policy
/// is unchanged. `websocket::handle` passes
/// `dns_filter::is_cluster_local_exempt(host)`: a WS upgrade on a `Host`
/// entry must resolve under EXACTLY the same address policy as that same
/// entry's ordinary HTTP requests (spec W1's "runs the same steps as
/// `proxy_handler`"), which already exempts a `.svc.cluster.local` name
/// via `dns_filter::filter_addrs` -- without this, any WS-opted
/// `Host` entry naming a real in-cluster Service would be denied by the
/// Service CIDR in `KUBECLAW_INTERNAL_RANGES`, something the identical,
/// non-WS entry (same host/port) never was.
///
/// `pub(crate)`: D3 Task 4's `websocket::handle` calls this directly
/// (I10/T4/T5 parity) rather than reimplementing the deny-list check --
/// the reqwest client is not in the loop on the WS path at
/// all, since the upstream dial is hand-rolled.
pub(crate) async fn resolve_and_check(
    resolver: &dyn Resolver,
    host: &str,
    port: u16,
    internal_ranges: &[ipnet::Ipv4Net],
    api_server: Option<Ipv4Addr>,
    exempt: bool,
) -> Result<SocketAddr, CheckError> {
    let addrs: Vec<SocketAddr> = resolver
        .lookup(host, port)
        .await
        .map_err(|e| CheckError::Resolution(format!("DNS resolution for '{host}' failed: {e}")))?;
    if addrs.is_empty() {
        return Err(CheckError::Resolution(format!(
            "DNS resolution for '{host}' returned no addresses"
        )));
    }
    let mut first_ipv4: Option<SocketAddr> = None;
    for addr in &addrs {
        let SocketAddr::V4(v4) = addr else {
            return Err(CheckError::NotIpv4 { addr: *addr });
        };
        if !exempt && ipv4_is_denied(*v4.ip(), internal_ranges, api_server) {
            return Err(CheckError::Denied { addr: *addr });
        }
        first_ipv4.get_or_insert(*addr);
    }
    Ok(first_ipv4.expect("addrs was non-empty and every entry either errored or set first_ipv4"))
}

/// T8: a byte-opaque (T9) bidirectional copy under a TRUE idle timeout --
/// torn down only after `idle` elapses with NO activity from either side,
/// never after `idle` elapses in total. `tokio::select!` builds a fresh
/// `tokio::time::sleep(idle)` every loop iteration, so the deadline resets
/// on every read from either direction; a single
/// `tokio::time::timeout(idle, copy_bidirectional(..))` around the whole
/// operation (the first-pass implementation this replaces) computes its
/// deadline ONCE when the timeout is created and does not reset on inner
/// activity -- that is a max lifetime wearing an idle timeout's name, which
/// directly contradicts T8's "no max lifetime". Caught by fix round 1's own
/// idle-timeout control test (an active tunnel must outlive several idle
/// periods).
///
/// Each side's read loop stops (but the other keeps running) once that
/// side reports EOF or an error, so a half-closed tunnel (one direction
/// finished, the other still flowing) is not torn down early; the whole
/// copy ends once both sides are closed or the idle deadline fires.
///
/// `pub(crate)`: D3 Task 4's `websocket::handle` reuses this exact copy
/// loop for an upgraded WS pipe rather than duplicating it -- the
/// generic `AsyncRead + AsyncWrite` bounds already cover a
/// `hyper_util::rt::TokioIo<hyper::upgrade::Upgraded>` on both sides, the
/// same shape a CONNECT tunnel's two ends already use.
pub(crate) async fn copy_with_idle_timeout<A, B>(
    upgraded: &mut A,
    upstream: &mut B,
    idle: Duration,
    mut recheck: Option<Recheck>,
) -> (u64, u64)
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let mut buf_client = [0u8; 8192];
    let mut buf_upstream = [0u8; 8192];
    let mut sent: u64 = 0;
    let mut received: u64 = 0;
    let mut client_open = true;
    let mut upstream_open = true;
    // Only a completed read moves the idle deadline: a re-check tick must not keep a silent tunnel alive.
    let mut deadline = tokio::time::Instant::now() + idle;
    let mut ticker = recheck.as_ref().map(Recheck::ticker);
    let mut in_flight: Option<RecheckFuture> = None;

    while client_open || upstream_open {
        tokio::select! {
            res = upgraded.read(&mut buf_client), if client_open => {
                deadline = tokio::time::Instant::now() + idle;
                match res {
                    Ok(0) | Err(_) => {
                        client_open = false;
                        let _ = tokio::time::timeout(idle, upstream.shutdown()).await;
                    }
                    Ok(n) => match tokio::time::timeout(idle, upstream.write_all(&buf_client[..n])).await {
                        Ok(Ok(())) => sent += n as u64,
                        Ok(Err(_)) => client_open = false,
                        // The peer took nothing for a whole idle period: the tunnel is stalled, not busy.
                        Err(_) => break,
                    },
                }
            }
            res = upstream.read(&mut buf_upstream), if upstream_open => {
                deadline = tokio::time::Instant::now() + idle;
                match res {
                    Ok(0) | Err(_) => {
                        upstream_open = false;
                        let _ = tokio::time::timeout(idle, upgraded.shutdown()).await;
                    }
                    Ok(n) => match tokio::time::timeout(idle, upgraded.write_all(&buf_upstream[..n])).await {
                        Ok(Ok(())) => received += n as u64,
                        Ok(Err(_)) => upstream_open = false,
                        Err(_) => break,
                    },
                }
            }
            verdict = finish_check(&mut in_flight), if in_flight.is_some() => {
                in_flight = None;
                if verdict.is_some() {
                    // The Job behind the tunnel is gone (or no longer the pod's): close both halves.
                    break;
                }
            }
            _ = next_tick(&mut ticker), if in_flight.is_none() => {
                if let Some(r) = recheck.as_mut() {
                    in_flight = Some((r.check)());
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                // No read completed on either side within `idle`: this IS
                // the idle timeout firing, as opposed to either side
                // reporting a clean close above.
                break;
            }
        }
    }
    // A side that takes nothing can stall its own close as well (a TLS close is a write); the pipe is dropped either way.
    let close = idle.min(CLOSE_TIMEOUT);
    let _ = tokio::time::timeout(close, upstream.shutdown()).await;
    let _ = tokio::time::timeout(close, upgraded.shutdown()).await;
    (sent, received)
}

/// The longest a closing pipe waits for each side's shutdown to be written.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// How often an open Job tunnel asks the registry whether its Job still lives (and still has this pod).
pub(crate) const TUNNEL_RECHECK: Duration = Duration::from_secs(10);

pub(crate) type RecheckFuture = Pin<Box<dyn Future<Output = Option<&'static str>> + Send>>;

/// A periodic question put to a running tunnel: `check` answers `Some(reason)` when the tunnel must close. Only the
/// tunnels of Job tokens get one; the check runs beside the copy, never in the way of it.
pub(crate) struct Recheck {
    pub every: Duration,
    pub check: Box<dyn FnMut() -> RecheckFuture + Send>,
}

impl Recheck {
    fn ticker(&self) -> tokio::time::Interval {
        let mut t = tokio::time::interval_at(tokio::time::Instant::now() + self.every, self.every);
        t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        t
    }
}

async fn next_tick(ticker: &mut Option<tokio::time::Interval>) {
    match ticker {
        Some(t) => {
            t.tick().await;
        }
        None => std::future::pending().await,
    }
}

async fn finish_check(in_flight: &mut Option<RecheckFuture>) -> Option<&'static str> {
    match in_flight {
        Some(f) => f.await,
        None => std::future::pending().await,
    }
}

/// [`job_recheck`] for the tunnel an `Allow` opens.
pub(crate) fn recheck_for(state: &AppState, allow: &Allow, peer: Option<SocketAddr>) -> Option<Recheck> {
    job_recheck(state, allow.job, peer, &allow.entry_id, &allow.dial[0].to_string(), &allow.actor)
}

/// The re-check of a tunnel opened by a Job token: the same registry cache the gate uses, so it adds no load beyond one
/// cached lookup per `TUNNEL_RECHECK`. A refusal is counted, logged and reported like the gate's own. `None` for any
/// other token (tunnel tokens and tokens without a Job are never re-checked).
pub(crate) fn job_recheck(
    state: &AppState,
    job: Option<crate::decision::JobRef>,
    peer: Option<SocketAddr>,
    entry: &str,
    dest: &str,
    actor: &Option<Actor>,
) -> Option<Recheck> {
    let job = job?;
    let registry = state.job_gate.registry()?.clone();
    let (entry, dest, actor) = (entry.to_string(), dest.to_string(), actor.clone());
    Some(Recheck {
        every: TUNNEL_RECHECK,
        check: Box::new(move || {
            let (registry, entry, dest, actor) = (registry.clone(), entry.clone(), dest.clone(), actor.clone());
            Box::pin(async move {
                let reason = crate::decision::recheck_job(&registry, &job, peer).await?;
                emit(format!(
                    "kubeclaw-broker: tunnel_revoked job={} reason={} entry={entry}",
                    job.jid,
                    reason.as_str()
                ));
                crate::metrics::job_token_refused(reason.as_str());
                crate::egress_report::report(&entry, &dest, reason, Actor::who(&actor));
                Some(reason.as_str())
            })
        }),
    })
}

/// The CONNECT handler proper. Reached only via `BrokerService::call`
/// (never through the axum `Router`), so nothing upstream of this function
/// has touched `req`'s body or extensions -- `hyper::upgrade::on(req)`
/// below still has an intact `OnUpgrade` to take.
pub async fn handle(state: Arc<AppState>, req: Request) -> Response {
    // `entry` is the label of `kubeclaw_broker_requests_total`: set to the catalog entry once one is resolved.
    let mut entry = crate::metrics::ENTRY_NONE.to_string();
    let resp = handle_inner(state, req, &mut entry).await;
    crate::metrics::record_response(&entry, &resp);
    resp
}

async fn handle_inner(state: Arc<AppState>, req: Request, label: &mut String) -> Response {
    let Some(authority) = req.uri().authority().map(|a| a.as_str().to_string()) else {
        return plain_response(StatusCode::BAD_REQUEST);
    };
    let Some((host, port)) = normalize_authority(&authority) else {
        return plain_response(StatusCode::BAD_REQUEST);
    };
    // The decision owns the token, address and cap steps for both CONNECT kinds (`decision/connect.rs`) and writes every
    // refusal line. A tunnel entry's label is known before the verdict; a public or tcp entry's comes with the Allow.
    let tunnel_id = find_tunnel_entry(&state.catalog, &host, port).map(|e| e.id.clone());
    if let Some(id) = &tunnel_id {
        label.clone_from(id);
    }
    let peer = crate::decision::capture_peer(Mode::Connect, &authority, req.extensions());
    let meta = RequestMeta {
        mode: Mode::Connect,
        method: Method::CONNECT,
        target: authority,
        headers: req.headers().clone(),
        body: None,
        peer,
    };
    let mut allow = match decide(&DecisionCtx::new(&state), meta).await {
        Verdict::Allow(allow) => allow,
        Verdict::Deny(deny) => {
            if let Some(entry) = &deny.entry_label {
                label.clone_from(entry);
            }
            return deny.into_response();
        }
    };
    if allow.route == Route::PublicConnect {
        label.clone_from(&allow.audit.entry_label);
        return public_connect(state, req, allow, peer).await;
    }
    let entry_id = allow.entry_id.clone();
    let dial_addr = allow.dial[0];
    let who = Actor::who(&allow.actor);
    let upstream = match TcpStream::connect(dial_addr).await {
        Ok(s) => s,
        Err(_) => {
            // `allow` (and its slot) drops here, returning the permit.
            audit_tunnel("connect", who, &entry_id, &dial_addr.to_string(), "denied", Some(Reason::DialFailed));
            return plain_response(StatusCode::BAD_GATEWAY);
        }
    };

    audit_tunnel("connect", who, &entry_id, &dial_addr.to_string(), "allowed", None);
    let permit = allow.cap.take().map(|slot| slot.permit);
    let recheck = recheck_for(&state, &allow, peer);
    let actor = allow.actor.take().unwrap_or_default();
    let idle_timeout = state.tunnel_idle_timeout;
    let open = crate::metrics::TunnelGauge::open();
    // The CONNECT is decided 200: over HTTP/2 the accept loop's per-connection deadlines are lifted from here for as
    // long as the tunnel task lives.
    let mut req = req;
    let hold = crate::serve::take_tunnel_hold(&mut req);

    // T9: the 200 response IS the upgrade signal -- everything after this
    // point is a pure byte copy, never inspected; the broker never touches
    // TLS. T15: `hyper::upgrade::on` is called on `req` (moved into the
    // spawned task) only after the response below has already been
    // returned to the caller -- the upgrade resolves once the connection
    // driver has written that response and handed the raw IO back.
    // The token was checked once, above, and expires on its own clock without
    // closing the pipe. The tunnel of a Job's token is the exception to "never
    // again": `recheck` asks the Job registry every `TUNNEL_RECHECK` and closes the
    // pipe once the Job has ended. Tunnel tokens and tokens with no Job have none.
    tokio::spawn(async move {
        let _open = open;
        let _hold = hold;
        let started = Instant::now();
        let upgraded = match hyper::upgrade::on(req).await {
            Ok(u) => u,
            Err(e) => {
                // Final review, finding #2: every OTHER exit path in this
                // function gets at least a `-`-reason audit line; this one
                // used to return silently. Not a security decision (the
                // token/deny-list checks already ran, the 200 was already
                // sent), just an operational failure worth a log line --
                // same `emit` tail `audit_tunnel`/`audit_tunnel_close` use,
                // not a full `tunnel_audit` line (no `decision=` to report).
                emit(format!(
                    "kubeclaw-broker: tunnel_upgrade_error entry={entry_id} err={e:?}"
                ));
                return;
            }
        };
        let mut upgraded = hyper_util::rt::TokioIo::new(upgraded);
        let mut upstream = upstream;
        // T8: a true idle timeout, not a disguised max lifetime -- see
        // `copy_with_idle_timeout`'s doc comment.
        let (sent, received) =
            copy_with_idle_timeout(&mut upgraded, &mut upstream, idle_timeout, recheck).await;
        drop(permit);
        audit_tunnel_close(
            Who::of_actor(&actor),
            &entry_id,
            &dial_addr.to_string(),
            sent,
            received,
            started.elapsed().as_millis(),
        );
    });

    Response::builder()
        .status(StatusCode::OK)
        .body(Body::empty())
        .expect("a fixed 200 status with an empty body is always a valid response")
}

/// CONNECT to a Public or Tcp entry (docs/specs/2026-10-25-v2-https-proxy.md 4.1 step 3, widened by
/// 2026-10-26-v2-tcp-entries.md).
/// Responses are `plain_response(status)` as Tunnel's, plus the 407 header. Every denial writes exactly one
/// `audit_public_connect` line; an allowed open writes one, and its close writes one `audit_public_close`. `kind=` per
/// T10.
async fn public_connect(state: Arc<AppState>, req: Request, mut allow: Box<Allow>, peer: Option<SocketAddr>) -> Response {
    // The decision picked the entry and the one pinned address and took the cap slot (H9/T9: RAII permit, held until the
    // pipe closes; every early return below drops `allow` and with it the permit). The same counter for both kinds.
    let kind = ConnectKind::from_word(&allow.audit.kind);
    let who = Actor::who(&allow.actor);
    let (entry_id, hp, dest) = (allow.entry_id.clone(), allow.authority.clone(), allow.audit.dest.clone());
    let dial_addr = allow.dial[0];
    // (g) H10: pinned dial, 10 s.
    let upstream = match tokio::time::timeout(PUBLIC_CONNECT_TIMEOUT, TcpStream::connect(dial_addr)).await {
        Ok(Ok(s)) => s,
        _ => {
            audit_public_connect(kind, who, &entry_id, &hp, &dest, "denied", Some(Reason::DialFailed));
            return plain_response(StatusCode::BAD_GATEWAY);
        }
    };
    // (h) The 200 is the upgrade signal. A Job's token is asked about again while the pipe is open (see `job_recheck`).
    audit_public_connect(kind, who, &entry_id, &hp, &dest, "allowed", None);
    let permit = allow.cap.take().map(|slot| slot.permit);
    let recheck = recheck_for(&state, &allow, peer);
    let actor = allow.actor.take().unwrap_or_default();
    let idle_timeout = state.tunnel_idle_timeout;
    let open = crate::metrics::TunnelGauge::open();
    // The CONNECT is decided 200: over HTTP/2 the accept loop's per-connection deadlines are lifted from here for as
    // long as the tunnel task lives.
    let mut req = req;
    let hold = crate::serve::take_tunnel_hold(&mut req);
    tokio::spawn(async move {
        let _open = open;
        let _hold = hold;
        let started = Instant::now();
        let upgraded = match hyper::upgrade::on(req).await {
            Ok(u) => u,
            Err(e) => {
                emit(format!(
                    "kubeclaw-broker: tunnel_upgrade_error entry={entry_id} kind={} err={e:?}",
                    kind.as_str()
                ));
                return;
            }
        };
        let mut upgraded = hyper_util::rt::TokioIo::new(upgraded);
        let mut upstream = upstream;
        let (sent, received) = copy_with_idle_timeout(&mut upgraded, &mut upstream, idle_timeout, recheck).await;
        drop(permit);
        audit_public_close(kind, Who::of_actor(&actor), &entry_id, &hp, &dest, sent, received, started.elapsed().as_millis());
    });
    plain_response(StatusCode::OK)
}

/// Test-only entry point: spawns a real broker (`BrokerService`, the exact
/// dispatch `kubeclaw-broker.rs`'s `main()` runs -- Ruling 2) on an
/// ephemeral loopback port, returning the bound address. The common case,
/// using the real `TokioResolver` and the production idle timeout.
/// `crates/broker/tests/proxy.rs`'s `connect_tests` module is the only
/// caller.
#[doc(hidden)]
#[cfg(any(test, feature = "test-support"))]
pub async fn spawn_test_broker(
    catalog: ServableCatalog,
    keyring: crate::token::KeyRing,
) -> SocketAddr {
    spawn_test_broker_with(
        catalog,
        keyring,
        Arc::new(TokioResolver),
        DEFAULT_IDLE_TIMEOUT,
    )
    .await
}

/// Fix round 1, items 3/4: the same test-only entry point as
/// `spawn_test_broker`, but with the resolver and idle timeout injectable
/// -- what the T4 mixed-DNS-answer tests (a canned `FixedResolver` answer)
/// and the T8 idle-timeout tests (a short-lived timeout, so a test doesn't
/// have to wait out the real 300s default) both need. Production
/// (`kubeclaw-broker.rs`'s `main()`) always uses `TokioResolver` and
/// `DEFAULT_IDLE_TIMEOUT`; only tests reach for this directly.
#[doc(hidden)]
#[cfg(any(test, feature = "test-support"))]
pub async fn spawn_test_broker_with(
    catalog: ServableCatalog,
    keyring: crate::token::KeyRing,
    resolver: Arc<dyn Resolver>,
    idle_timeout: Duration,
) -> SocketAddr {
    spawn_test_broker_gated(
        catalog,
        keyring,
        resolver,
        idle_timeout,
        crate::decision::JobGate::test_bypass(),
    )
    .await
}

/// As [`spawn_test_broker_with`], with a real job gate (a registry behind it) in place of the bypass: what the tests of
/// Job tokens, pod binding and the tunnel re-check run against.
#[doc(hidden)]
#[cfg(any(test, feature = "test-support"))]
pub async fn spawn_test_broker_gated(
    catalog: ServableCatalog,
    keyring: crate::token::KeyRing,
    resolver: Arc<dyn Resolver>,
    idle_timeout: Duration,
    job_gate: crate::decision::JobGate,
) -> SocketAddr {
    spawn_test_broker_with_limits(
        catalog,
        keyring,
        resolver,
        idle_timeout,
        job_gate,
        &crate::Limits::default(),
    )
    .await
}

/// As [`spawn_test_broker`], with the request limits (body budget, share, deadlines, cap) set by the caller so a test
/// can shrink them.
#[doc(hidden)]
#[cfg(any(test, feature = "test-support"))]
pub async fn spawn_test_broker_limited(
    catalog: ServableCatalog,
    keyring: crate::token::KeyRing,
    limits: &crate::Limits,
) -> SocketAddr {
    spawn_test_broker_with_limits(
        catalog,
        keyring,
        Arc::new(TokioResolver),
        DEFAULT_IDLE_TIMEOUT,
        crate::decision::JobGate::test_bypass(),
        limits,
    )
    .await
}

/// The state the test brokers share: the real hardened client, loopback-free defaults and the given catalog.
#[doc(hidden)]
#[cfg(any(test, feature = "test-support"))]
pub fn test_app_state(
    catalog: ServableCatalog,
    keyring: crate::token::KeyRing,
    resolver: Arc<dyn Resolver>,
    idle_timeout: Duration,
    job_gate: crate::decision::JobGate,
) -> Arc<AppState> {
    let (http_builder, static_pins) = crate::proxy::hardened_client_builder_pinned(&[], None);
    Arc::new(AppState {
        catalog,
        keyring,
        secrets: Arc::new(crate::proxy::FileSecretStore {
            base_dir: std::env::temp_dir(),
        }),
        http: http_builder.build().unwrap(),
        static_pins,
        internal_ranges: vec![],
        api_server: None,
        resolver,
        tunnel_concurrency: Arc::new(TunnelConcurrency::default()),
        tunnel_idle_timeout: idle_timeout,
        ws_concurrency: Arc::new(TunnelConcurrency::default()),
        public_connect_concurrency: Arc::new(TunnelConcurrency::default()),
        ws_tls_config: crate::websocket::production_client_config(),
        dynamic: None,
        public: None,
        job_gate: Arc::new(job_gate),
    })
}

#[cfg(any(test, feature = "test-support"))]
async fn spawn_test_broker_with_limits(
    catalog: ServableCatalog,
    keyring: crate::token::KeyRing,
    resolver: Arc<dyn Resolver>,
    idle_timeout: Duration,
    job_gate: crate::decision::JobGate,
    limits: &crate::Limits,
) -> SocketAddr {
    let state = test_app_state(catalog, keyring, resolver, idle_timeout, job_gate);
    let router = crate::proxy::build_router_with(state.clone(), limits);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let limits = Arc::new(limits.clone());
    tokio::spawn(async move {
        let (_trigger, shutdown) = crate::shutdown::Shutdown::channel();
        let _ = crate::serve::run(listener, state, router, limits, shutdown).await;
    });
    addr
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Risk 97 gap-closure (signed_webhook, T3): a `Verify` entry has no
    /// `tunnel_host`/`tunnel_port` fields to match against at all -- this
    /// pins that `find_tunnel_entry`'s match falls through to its `_ =>
    /// false` arm for it, exactly like any other non-`Tunnel` destination,
    /// rather than relying only on "no test exercises this" as evidence a
    /// future refactor can't accidentally make it matchable.
    #[test]
    fn find_tunnel_entry_never_matches_a_verify_entry() {
        let catalog = crate::catalog::Catalog {
            entries: vec![CatalogEntry {
                requests: None,
                websocket: false,
                id: "slack-verify".to_string(),
                destination: Destination::Verify {
                    algorithm: "hmac_sha256".into(),
                },
                scheme: Default::default(),
                position: crate::catalog::CredentialPosition::Header,
                base_url_envs: Default::default(),
                credential_ref: Some(crate::catalog::SecretRef {
                    kind: "Secret".into(),
                    name: "broker-credentials".into(),
                    key: "slack-signing-secret".into(),
                }),
            }],
        }
        .into_servable(&[], None)
        .unwrap();
        assert!(find_tunnel_entry(&catalog, "slack-verify", 0).is_none());
        // No host/port could ever match a Verify entry, whatever is asked.
        assert!(find_tunnel_entry(&catalog, "anything", 9000).is_none());
    }

    /// D3 fix round 2 (Task 5's own spec review, finding #1): `exempt`
    /// bypasses `ipv4_is_denied` entirely, mirroring
    /// `dns_filter::filter_addrs`'s own `exempt || !ipv4_is_denied(..)`
    /// shape -- proven directly against `resolve_and_check`, with `false`
    /// (Tunnel's own, unchanged behavior) as the positive control that
    /// this same setup is genuinely denied without it.
    #[tokio::test]
    async fn resolve_and_check_exempt_bypasses_the_deny_list() {
        let denied_addr: SocketAddr = "10.96.5.5:443".parse().unwrap();
        let resolver = FixedResolver(vec![denied_addr]);
        let ranges: Vec<ipnet::Ipv4Net> = vec!["10.96.0.0/12".parse().unwrap()];

        let err = resolve_and_check(&resolver, "svc.internal", 443, &ranges, None, false)
            .await
            .expect_err("positive control: not exempt, must be denied");
        assert!(matches!(err, CheckError::Denied { addr } if addr == denied_addr));

        let addr = resolve_and_check(&resolver, "svc.internal", 443, &ranges, None, true)
            .await
            .expect("exempt must bypass the deny-list for the SAME address");
        assert_eq!(addr, denied_addr);
    }

    // Follow-up fix (item 7): `copy_with_idle_timeout`'s generic bounds
    // (`AsyncRead + AsyncWrite + Unpin`, not the concrete
    // `TokioIo<Upgraded>`/`TcpStream` pair the production call site uses)
    // let these tests drive it directly with `tokio::io::duplex` pairs --
    // no real hyper upgrade or TCP socket needed. Each `duplex` pair models
    // one side of the tunnel: the `_near` half is what `copy_with_idle_timeout`
    // itself reads/writes; the `_far` half is the test's own hand on the
    // other end of that pipe (standing in for the real client / upstream).

    /// (a): the positive control for the failed-write test below -- both
    /// directions deliver cleanly, and the returned counters equal exactly
    /// what was written each way.
    #[tokio::test]
    async fn bytes_flow_both_ways_and_the_counters_equal_what_was_delivered() {
        let (mut client_near, mut client_far) = tokio::io::duplex(1024);
        let (mut upstream_near, mut upstream_far) = tokio::io::duplex(1024);

        let copy = tokio::spawn(async move {
            copy_with_idle_timeout(
                &mut client_near,
                &mut upstream_near,
                Duration::from_millis(300),
                None,
            )
            .await
        });

        client_far.write_all(b"hello-upstream").await.unwrap();
        let mut buf = [0u8; 32];
        let n = upstream_far.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"hello-upstream");

        upstream_far.write_all(b"hi-client").await.unwrap();
        let n = client_far.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"hi-client");

        drop(client_far);
        drop(upstream_far);
        let (sent, received) = tokio::time::timeout(Duration::from_secs(5), copy)
            .await
            .expect("copy_with_idle_timeout must return once both sides are closed")
            .unwrap();
        assert_eq!(sent, "hello-upstream".len() as u64);
        assert_eq!(received, "hi-client".len() as u64);
    }

    /// (b): the negative counterpart to the test above -- the upstream
    /// side's peer (its `_far` half) is dropped before the copy loop ever
    /// runs, so every client -> upstream forwarding write is guaranteed to
    /// fail. The `sent` counter must stay at zero: this is exactly the bug
    /// fu-batch item 4 fixed (bytes used to be counted as soon as they were
    /// READ from the client, before the forwarding write's own result was
    /// known).
    #[tokio::test]
    async fn a_failed_forwarding_write_does_not_count_the_bytes_that_never_delivered() {
        let (mut client_near, mut client_far) = tokio::io::duplex(1024);
        let (mut upstream_near, upstream_far) = tokio::io::duplex(1024);
        drop(upstream_far);

        let copy = tokio::spawn(async move {
            copy_with_idle_timeout(
                &mut client_near,
                &mut upstream_near,
                Duration::from_millis(300),
                None,
            )
            .await
        });

        client_far.write_all(b"never-arrives").await.unwrap();
        drop(client_far);

        let (sent, received) = tokio::time::timeout(Duration::from_secs(5), copy)
            .await
            .expect("copy_with_idle_timeout must return once both sides are closed")
            .unwrap();
        assert_eq!(
            sent, 0,
            "a failed forwarding write must not be counted as delivered"
        );
        assert_eq!(received, 0);
    }

    /// (c)'s positive control: sending faster than the idle timeout keeps
    /// the pipe open across several idle periods, with an exact byte count
    /// -- the unit-level equivalent of `crates/broker/tests/proxy.rs`'s
    /// `an_idle_tunnel_is_torn_down_after_the_timeout_while_active_traffic_keeps_it_open`,
    /// exercising `copy_with_idle_timeout` directly rather than through a
    /// live broker.
    #[tokio::test]
    async fn active_traffic_keeps_the_pipe_open_across_several_idle_periods() {
        let idle = Duration::from_millis(80);
        let (mut client_near, mut client_far) = tokio::io::duplex(1024);
        let (mut upstream_near, mut upstream_far) = tokio::io::duplex(1024);

        let copy = tokio::spawn(async move {
            copy_with_idle_timeout(&mut client_near, &mut upstream_near, idle, None).await
        });

        let mut buf = [0u8; 8];
        for _ in 0..5 {
            tokio::time::sleep(idle / 4).await;
            client_far.write_all(b"a").await.unwrap();
            let n = upstream_far.read(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], b"a");
        }
        drop(client_far);
        drop(upstream_far);

        let (sent, received) = tokio::time::timeout(Duration::from_secs(5), copy)
            .await
            .expect("copy_with_idle_timeout must return once both sides are closed")
            .unwrap();
        assert_eq!(
            sent, 5,
            "each of the 5 sends, spaced under the idle timeout, should have been forwarded and counted"
        );
        assert_eq!(received, 0);
    }

    /// (c): the negative -- once activity stops, the idle timeout tears the
    /// pipe down on its own (neither side ever signals EOF, and neither
    /// `_far` half is ever dropped), and the counters returned reflect only
    /// what was actually delivered before the timeout fired.
    #[tokio::test]
    async fn an_idle_timeout_tears_the_pipe_down_and_counts_only_what_was_delivered() {
        let idle = Duration::from_millis(80);
        let (mut client_near, mut client_far) = tokio::io::duplex(1024);
        let (mut upstream_near, mut upstream_far) = tokio::io::duplex(1024);

        let copy = tokio::spawn(async move {
            copy_with_idle_timeout(&mut client_near, &mut upstream_near, idle, None).await
        });

        client_far.write_all(b"only-this-much").await.unwrap();
        let mut buf = [0u8; 32];
        let n = upstream_far.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"only-this-much");

        // Neither side sends anything else, and neither `_far` half is
        // dropped -- the idle timeout is the ONLY thing that can end this
        // copy.
        let (sent, received) = tokio::time::timeout(Duration::from_secs(5), copy)
            .await
            .expect("the idle timeout must tear the pipe down on its own")
            .unwrap();
        assert_eq!(sent, "only-this-much".len() as u64);
        assert_eq!(received, 0);
    }

    /// A write the other side never takes is not activity: once it has stalled for the idle timeout the pipe is torn
    /// down, with or without a re-check, and only what was delivered is counted.
    #[tokio::test(start_paused = true)]
    async fn a_write_stalled_for_the_idle_timeout_tears_the_pipe_down() {
        let idle = Duration::from_secs(30);
        let (mut client_near, mut client_far) = tokio::io::duplex(64);
        // The upstream takes 8 bytes and then nothing: `upstream_far` is never read.
        let (mut upstream_near, _upstream_far) = tokio::io::duplex(8);
        let recheck = Recheck {
            every: Duration::from_secs(10),
            check: Box::new(|| Box::pin(async { None })),
        };
        let copy = tokio::spawn(async move {
            copy_with_idle_timeout(&mut client_near, &mut upstream_near, idle, Some(recheck)).await
        });
        client_far.write_all(&[7u8; 32]).await.unwrap();
        let started = tokio::time::Instant::now();
        let (sent, received) = tokio::time::timeout(Duration::from_secs(3600), copy)
            .await
            .expect("a stalled write must not hold the pipe open for ever")
            .unwrap();
        assert_eq!((sent, received), (0, 0), "the stalled chunk was never delivered whole");
        let took = started.elapsed();
        assert!(took >= idle && took < idle * 2, "closed {took:?} after the stall began");
    }

    /// Review Focus 3 / H9: a key whose count reaches 0 is removed, so the map cannot grow without bound.
    #[test]
    fn zeroed_keys_are_removed_from_the_map() {
        let c = Arc::new(TunnelConcurrency::default());
        let a1 = TunnelConcurrency::try_acquire_capped(&c, "e\nalice", 4).unwrap();
        let a2 = TunnelConcurrency::try_acquire_capped(&c, "e\nalice", 4).unwrap();
        let b = TunnelConcurrency::try_acquire_capped(&c, "e\nbob", 4).unwrap();
        assert_eq!(c.tracked_keys(), 2);
        drop(a1);
        assert_eq!(c.tracked_keys(), 2, "alice still holds one permit");
        drop(a2);
        assert_eq!(c.tracked_keys(), 1, "alice's key is gone at zero");
        drop(b);
        assert_eq!(c.tracked_keys(), 0);
        // A refused acquisition (cap reached) leaves nothing behind either.
        let held = TunnelConcurrency::try_acquire_capped(&c, "e\ncarol", 1).unwrap();
        assert!(TunnelConcurrency::try_acquire_capped(&c, "e\ncarol", 1).is_none());
        drop(held);
        assert_eq!(c.tracked_keys(), 0);
        assert!(TunnelConcurrency::try_acquire_capped(&c, "e\nzero", 0).is_none());
        assert_eq!(c.tracked_keys(), 0, "cap 0 leaves no key");
    }

    #[test]
    fn the_capped_acquire_counts_per_key_and_frees_on_drop() {
        let c = Arc::new(TunnelConcurrency::default());
        let p1 = TunnelConcurrency::try_acquire_capped(&c, "k1", 2).unwrap();
        let _p2 = TunnelConcurrency::try_acquire_capped(&c, "k1", 2).unwrap();
        assert!(
            TunnelConcurrency::try_acquire_capped(&c, "k1", 2).is_none(),
            "third refused"
        );
        assert!(
            TunnelConcurrency::try_acquire_capped(&c, "k2", 2).is_some(),
            "another key is independent"
        );
        drop(p1);
        assert!(
            TunnelConcurrency::try_acquire_capped(&c, "k1", 2).is_some(),
            "a freed slot is reusable"
        );
        // The Tunnel/WS entry point still caps at MAX_TUNNELS_PER_ENTRY.
        let held: Vec<_> = (0..MAX_TUNNELS_PER_ENTRY)
            .map(|_| TunnelConcurrency::try_acquire(&c, "t").unwrap())
            .collect();
        assert!(TunnelConcurrency::try_acquire(&c, "t").is_none());
        drop(held);
    }

    use crate::catalog::{Catalog, CredentialId, CredentialPosition, PublicPolicy};
    use crate::token::KeyRing;
    use axum::http::header;
    use base64::Engine;

    fn pub_entry<S: AsRef<str>>(id: &str, hosts: &[&str], any_public: bool, ports: &[u16], allow: &[S]) -> CatalogEntry {
        CatalogEntry {
            requests: None,
            websocket: false,
            id: id.to_string(),
            destination: Destination::Public {
                public: PublicPolicy {
                    hosts: hosts.iter().map(|h| h.to_string()).collect(),
                    any_public,
                    ports: ports.to_vec(),
                    allow_private_cidrs: allow.iter().map(|c| c.as_ref().parse().unwrap()).collect(),
                },
            },
            scheme: Default::default(),
            position: CredentialPosition::Header,
            base_url_envs: Default::default(),
            credential_ref: None,
        }
    }

    fn tcp_entry<S: AsRef<str>>(id: &str, hosts: &[&str], cidrs: &[S], ports: &[u16]) -> CatalogEntry {
        CatalogEntry {
            requests: None,
            websocket: false,
            id: id.to_string(),
            destination: Destination::Tcp {
                tcp: crate::catalog::TcpPolicy {
                    hosts: hosts.iter().map(|h| h.to_string()).collect(),
                    cidrs: cidrs.iter().map(|c| c.as_ref().parse().unwrap()).collect(),
                    ports: ports.to_vec(),
                },
            },
            scheme: Default::default(),
            position: CredentialPosition::Header,
            base_url_envs: Default::default(),
            credential_ref: None,
        }
    }

    /// Fails the test if the handler resolves anything: a literal authority must be dialled with no lookup (T4).
    struct NoLookup;
    #[async_trait::async_trait]
    impl Resolver for NoLookup {
        async fn lookup(&self, host: &str, _port: u16) -> std::io::Result<Vec<SocketAddr>> {
            panic!("a literal authority must not be resolved (looked up {host})");
        }
    }

    /// A broker state whose connect resolver is `resolver`; internal range 10.96.0.0/12.
    fn pstate(entries: Vec<CatalogEntry>, resolver: Arc<dyn Resolver>) -> (Arc<AppState>, KeyRing) {
        crate::proxy::LOG_LINES.get_or_init(|| Mutex::new(Vec::new()));
        let internal: Vec<ipnet::Ipv4Net> = vec!["10.96.0.0/12".parse().unwrap()];
        let catalog = Catalog { entries }.into_servable(&internal, None).unwrap();
        let keyring = KeyRing::generate("k1");
        let (http_builder, static_pins) = crate::proxy::hardened_client_builder_pinned(&[], None);
        let state = Arc::new(AppState {
            catalog,
            keyring: keyring.clone(),
            secrets: Arc::new(crate::proxy::FileSecretStore { base_dir: std::env::temp_dir() }),
            http: http_builder.build().unwrap(),
            static_pins,
            internal_ranges: internal,
            api_server: None,
            resolver,
            tunnel_concurrency: Arc::new(TunnelConcurrency::default()),
            tunnel_idle_timeout: Duration::from_secs(30),
            ws_concurrency: Arc::new(TunnelConcurrency::default()),
            public_connect_concurrency: Arc::new(TunnelConcurrency::default()),
            ws_tls_config: crate::websocket::client_config_with_roots(rustls::RootCertStore::empty()),
            dynamic: None,
            public: None,
            job_gate: Arc::new(crate::decision::JobGate::test_bypass()),
        });
        (state, keyring)
    }

    /// This host's route-selected non-loopback IPv4 (needs one outbound-capable route, as public_egress.rs).
    fn local_non_loopback_ipv4() -> std::net::Ipv4Addr {
        let socket = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        socket.connect("8.8.8.8:80").expect("needs one outbound-routable non-loopback interface");
        match socket.local_addr().unwrap().ip() {
            std::net::IpAddr::V4(v4) => v4,
            _ => panic!("expected an IPv4 local address"),
        }
    }

    /// `["<ip>/32"]` when this host's address is private/shared space (so the entry must open it), else empty.
    fn open_local_strs() -> Vec<String> {
        let ip = local_non_loopback_ipv4();
        if crate::dynamic::private_shared_space().iter().any(|n| n.contains(&ip)) { vec![format!("{ip}/32")] } else { vec![] }
    }

    fn connect_req(authority: &str, headers: &[(&str, &str)]) -> Request {
        let mut b = Request::builder().method(Method::CONNECT).uri(authority);
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        b.body(Body::empty()).unwrap()
    }

    fn tok(keyring: &KeyRing, sub: &str, creds: &[&str]) -> String {
        let creds: Vec<CredentialId> = creds.iter().map(|c| CredentialId(c.to_string())).collect();
        keyring.mint("job-1", sub, &creds, Duration::from_secs(60), &crate::ScopeClaim::Unscoped).unwrap()
    }

    fn basic_header(token: &str) -> String {
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("kubeclaw:{token}")))
    }

    fn audit_lines_with(needle: &str) -> Vec<String> {
        crate::proxy::LOG_LINES
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.starts_with("kubeclaw-broker: tunnel_audit ") && l.contains(needle))
            .cloned()
            .collect()
    }

    /// H11, exact: the open and close lines (the format other tasks and the e2e select on).
    #[test]
    fn the_public_audit_lines_have_the_pinned_format() {
        crate::proxy::LOG_LINES.get_or_init(|| Mutex::new(Vec::new()));
        audit_public_connect(ConnectKind::Public, Who::named("fmt-p1"), "fmt-e", "a.b.test:443", "1.2.3.4:443", "allowed", None);
        audit_public_connect(ConnectKind::Public, Who::ANON, "unknown", "fmt-evil\n.test:443", "-", "denied", Some(Reason::NoCredential));
        audit_public_close(ConnectKind::Public, Who { principal: "fmt-p1", workload: "job-3", turn: "", scope_root: "", note: None }, "fmt-e", "a.b.test:443", "1.2.3.4:443", 3, 4, 5);
        audit_public_connect(ConnectKind::Tcp, Who::named("fmt-p2"), "fmt-t", "10.1.2.3:22", "10.1.2.3:22", "allowed", None);
        audit_public_close(ConnectKind::Tcp, Who::named("fmt-p2"), "fmt-t", "10.1.2.3:22", "10.1.2.3:22", 6, 7, 8);
        let all = audit_lines_with("fmt-");
        assert!(all.contains(&"kubeclaw-broker: tunnel_audit event=connect kind=public principal=fmt-p1 workload=- entry=fmt-e host=a.b.test:443 dest=1.2.3.4:443 decision=allowed reason=-".to_string()), "{all:#?}");
        assert!(all.contains(&"kubeclaw-broker: tunnel_audit event=connect kind=public principal=anonymous workload=- entry=unknown host=fmt-evil\\n.test:443 dest=- decision=denied reason=no_credential".to_string()), "host is escaped: {all:#?}");
        assert!(all.contains(&"kubeclaw-broker: tunnel_audit event=close kind=public principal=fmt-p1 workload=job-3 entry=fmt-e host=a.b.test:443 dest=1.2.3.4:443 bytes_sent=3 bytes_received=4 duration_ms=5 decision=closed reason=-".to_string()), "{all:#?}");
        assert!(all.contains(&"kubeclaw-broker: tunnel_audit event=connect kind=tcp principal=fmt-p2 workload=- entry=fmt-t host=10.1.2.3:22 dest=10.1.2.3:22 decision=allowed reason=-".to_string()), "{all:#?}");
        assert!(all.contains(&"kubeclaw-broker: tunnel_audit event=close kind=tcp principal=fmt-p2 workload=- entry=fmt-t host=10.1.2.3:22 dest=10.1.2.3:22 bytes_sent=6 bytes_received=7 duration_ms=8 decision=closed reason=-".to_string()), "{all:#?}");
    }

    #[test]
    fn scoped_tunnel_lines_end_with_scope_root() {
        crate::proxy::LOG_LINES.get_or_init(|| Mutex::new(Vec::new()));
        let mut who = Who::named("sfmt-p1");
        who.scope_root = "7d0b6a52-5f0e-4f6c-9d57-0a1f6d3c2b11";
        audit_tunnel("connect", who, "sfmt-t", "10.1.2.3:22", "allowed", None);
        audit_tunnel_close(who, "sfmt-t", "10.1.2.3:22", 1, 2, 3);
        audit_public_connect(ConnectKind::Public, who, "sfmt-e", "a.b.test:443", "1.2.3.4:443", "allowed", None);
        audit_public_close(ConnectKind::Tcp, who, "sfmt-e2", "a.b.test:22", "1.2.3.4:22", 4, 5, 6);
        let all = audit_lines_with("sfmt-");
        for want in [
            "kubeclaw-broker: tunnel_audit event=connect principal=sfmt-p1 workload=- entry=sfmt-t dest=10.1.2.3:22 decision=allowed reason=- scope_root=7d0b6a52-5f0e-4f6c-9d57-0a1f6d3c2b11",
            "kubeclaw-broker: tunnel_audit event=close principal=sfmt-p1 workload=- entry=sfmt-t dest=10.1.2.3:22 bytes_sent=1 bytes_received=2 duration_ms=3 decision=closed reason=- scope_root=7d0b6a52-5f0e-4f6c-9d57-0a1f6d3c2b11",
            "kubeclaw-broker: tunnel_audit event=connect kind=public principal=sfmt-p1 workload=- entry=sfmt-e host=a.b.test:443 dest=1.2.3.4:443 decision=allowed reason=- scope_root=7d0b6a52-5f0e-4f6c-9d57-0a1f6d3c2b11",
            "kubeclaw-broker: tunnel_audit event=close kind=tcp principal=sfmt-p1 workload=- entry=sfmt-e2 host=a.b.test:22 dest=1.2.3.4:22 bytes_sent=4 bytes_received=5 duration_ms=6 decision=closed reason=- scope_root=7d0b6a52-5f0e-4f6c-9d57-0a1f6d3c2b11",
        ] {
            assert!(all.contains(&want.to_string()), "{want}: {all:#?}");
        }
    }

    /// A refused CONNECT queues exactly one event, shaped for the coordinator, and an allowed one queues none.
    #[tokio::test]
    async fn a_refused_connect_is_queued_for_the_coordinator() {
        let reporter = crate::egress_report::installed().cloned().unwrap_or_else(|| {
            let r = crate::egress_report::Reporter::new(1024, 256);
            crate::egress_report::install(r.clone());
            crate::egress_report::installed().unwrap().clone()
        });
        let (state, keyring) = pstate(vec![pub_entry("q-e", &["api.q1.test"], false, &[443], &[] as &[&str])], Arc::new(FixedResolver(vec![])));
        let t = tok(&keyring, "q-p", &["q-e"]);
        // Not admitted: the port is outside the entry's `ports`.
        let resp = handle(state.clone(), connect_req("api.q1.test:9999", &[("x-kubeclaw-token", &t)])).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let mine: Vec<_> = reporter.snapshot().into_iter().filter(|e| e.dest == "api.q1.test:9999").collect();
        assert_eq!(mine.len(), 1, "{mine:?}");
        let e = &mine[0];
        assert_eq!((e.entry.as_str(), e.reason), ("unknown", "not_admitted"));
        assert_eq!((e.principal.as_deref(), e.workload.as_deref(), e.turn.as_deref()), (Some("q-p"), Some("job-1"), None));
        // Unauthenticated: no credential, no attribution.
        let resp = handle(state, connect_req("api.q1.test:443", &[])).await;
        assert_eq!(resp.status(), StatusCode::PROXY_AUTHENTICATION_REQUIRED);
        let anon: Vec<_> = reporter.snapshot().into_iter().filter(|e| e.dest == "api.q1.test:443").collect();
        assert_eq!(anon.len(), 1, "{anon:?}");
        assert_eq!((anon[0].reason, anon[0].principal.as_deref(), anon[0].workload.as_deref()), ("no_credential", None, None));
    }

    #[tokio::test]
    async fn no_credential_on_a_non_tunnel_authority_gets_407_with_the_challenge() {
        let (state, _k) = pstate(vec![pub_entry("u-e", &["api.u1.test"], false, &[443], &[] as &[&str])], Arc::new(FixedResolver(vec![])));
        let resp = handle(state, connect_req("api.u1.test:443", &[])).await;
        assert_eq!(resp.status(), StatusCode::PROXY_AUTHENTICATION_REQUIRED);
        assert_eq!(resp.headers().get(header::PROXY_AUTHENTICATE).unwrap(), "Basic realm=\"kubeclaw\"");
        // Same answer for a name no entry covers: no catalog content leaks.
        let (state, _k) = pstate(vec![], Arc::new(FixedResolver(vec![])));
        let resp = handle(state, connect_req("nothing.u2.test:443", &[])).await;
        assert_eq!(resp.status(), StatusCode::PROXY_AUTHENTICATION_REQUIRED);
        assert!(audit_lines_with(" host=nothing.u2.test:443 ").iter().any(|l| {
            l.contains("principal=anonymous workload=- entry=unknown") && l.ends_with("dest=- decision=denied reason=no_credential")
        }));
    }

    /// Review Focus 1: unusable Basic is "no credential" (407), never 403.
    #[tokio::test]
    async fn a_malformed_proxy_authorization_gets_407_not_403() {
        let (state, _k) = pstate(vec![pub_entry("m-e", &["api.m1.test"], false, &[443], &[] as &[&str])], Arc::new(FixedResolver(vec![])));
        for bad in ["Bearer abc", "Basic !!!", "Basic Zm9v" /* "foo": no colon */] {
            let resp = handle(state.clone(), connect_req("api.m1.test:443", &[("proxy-authorization", bad)])).await;
            assert_eq!(resp.status(), StatusCode::PROXY_AUTHENTICATION_REQUIRED, "{bad}");
        }
    }

    #[tokio::test]
    async fn invalid_and_wrong_typ_tokens_get_403_and_anonymous_audit() {
        let (state, _keyring) = pstate(vec![pub_entry("i-e", &["api.i1.test"], false, &[443], &[] as &[&str])], Arc::new(FixedResolver(vec![])));
        let garbage = connect_req("api.i1.test:443", &[("proxy-authorization", &basic_header("not.a.jwt"))]);
        assert_eq!(handle(state.clone(), garbage).await.status(), StatusCode::FORBIDDEN);
        let lines = audit_lines_with(" host=api.i1.test:443 ");
        assert_eq!(lines.len(), 1, "{lines:#?}");
        assert!(lines[0].contains("kind=public principal=anonymous workload=- entry=unknown") && lines[0].ends_with("decision=denied reason=invalid_token"));
        // A validly signed token of another typ (identity), not a tunnel token: `verify` rejects it, so 403 + invalid_token.
        let (state, keyring) = pstate(vec![pub_entry("i-e2", &["api.i2.test"], false, &[443], &[] as &[&str])], Arc::new(FixedResolver(vec![])));
        let identity = keyring.mint_identity("i-p2", "chan", "conv", "aud", Duration::from_secs(60)).unwrap();
        let req = connect_req("api.i2.test:443", &[("x-kubeclaw-token", &identity)]);
        assert_eq!(handle(state, req).await.status(), StatusCode::FORBIDDEN);
        let lines = audit_lines_with(" host=api.i2.test:443 ");
        assert_eq!(lines.len(), 1, "{lines:#?}");
        assert!(lines[0].contains("kind=public principal=anonymous workload=- entry=unknown") && lines[0].ends_with("decision=denied reason=invalid_token"));
    }

    /// Plan ruling S4: a tunnel token fails `verify` (H2) so it never opens a public CONNECT, and on a non-Tunnel
    /// authority it gets the OLD answer: 404 plus the old Tunnel-style denial line (no `kind=public`).
    #[tokio::test]
    async fn a_tunnel_token_on_a_non_tunnel_authority_gets_404_and_the_old_denial_line() {
        let (state, keyring) = pstate(vec![pub_entry("tt-e", &["api.tt1.test"], false, &[443], &[] as &[&str])], Arc::new(FixedResolver(vec![])));
        let tunnel = keyring.mint_tunnel("w", "channel:x", &[CredentialId("tt-e".into())], Duration::from_secs(60)).unwrap();
        let req = connect_req("api.tt1.test:443", &[("x-kubeclaw-token", &tunnel)]);
        assert_eq!(handle(state.clone(), req).await.status(), StatusCode::NOT_FOUND);
        let lines = audit_lines_with(" dest=api.tt1.test:443 ");
        assert_eq!(lines.len(), 1, "{lines:#?}");
        assert_eq!(
            lines[0],
            "kubeclaw-broker: tunnel_audit event=connect principal=anonymous workload=- entry=unknown dest=api.tt1.test:443 decision=denied reason=invalid_token"
        );
        // Control: a garbage token on the same authority is 403, not 404.
        let req = connect_req("api.tt1.test:443", &[("x-kubeclaw-token", "not.a.jwt")]);
        assert_eq!(handle(state, req).await.status(), StatusCode::FORBIDDEN);
    }

    /// Review Focus 4: host spellings, all refused with 403 and a reason; case and one trailing dot are normalised.
    #[tokio::test]
    async fn host_spellings_table() {
        let (state, keyring) = pstate(
            vec![pub_entry("h-e", &[], true, &[443], &[] as &[&str])],
            // Denied, so an admitted name stops at `denied` (no dial happens).
            Arc::new(FixedResolver(vec!["10.96.5.5:443".parse().unwrap()])),
        );
        let t = tok(&keyring, "h-p", &["h-e"]);
        for authority in [
            "127.0.0.1:443",
            "10.0.0.5:443",
            "[::1]:443",
            "localhost:443",
            "api.h1.test..:443",
            "api.h1.test:9999",
            "api.h1.test:443",
            "API.H1.TEST:443",
            "api.h1.test.:443",
        ] {
            let resp = handle(state.clone(), connect_req(authority, &[("x-kubeclaw-token", &t)])).await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{authority}");
        }
        let lines = audit_lines_with(" principal=h-p ");
        for (host, reason) in [
            ("127.0.0.1:443", "not_admitted"), // plan ruling 1: a strict literal is not_admitted, kind=tcp
            ("[::1]:443", "not_admitted"),
            ("localhost:443", "not_admitted"),
            ("api.h1.test.:443", "not_admitted"),           // two trailing dots: one stripped, one left
            ("api.h1.test:9999", "not_admitted"),       // port not in `ports`
            ("api.h1.test:443", "deny_list"),              // admitted by the rule, refused by the address filter
        ] {
            assert!(
                lines.iter().any(|l| l.contains(&format!(" host={host} ")) && l.ends_with(&format!("decision=denied reason={reason}"))),
                "{host} -> {reason}: {lines:#?}"
            );
        }
        // "API.H1.TEST:443" and "api.h1.test.:443" were case-folded / dot-stripped to the same audited host as the plain one.
        assert!(lines.iter().filter(|l| l.contains(" host=api.h1.test:443 ")).count() >= 3, "{lines:#?}");
        // A bare apex of a glob is not admitted (no candidate).
        let (state, keyring) = pstate(vec![pub_entry("g-e", &["*.g1.test"], false, &[443], &[] as &[&str])], Arc::new(FixedResolver(vec![])));
        let t = tok(&keyring, "g-p", &["g-e"]);
        assert_eq!(handle(state, connect_req("g1.test:443", &[("x-kubeclaw-token", &t)])).await.status(), StatusCode::FORBIDDEN);
        assert!(audit_lines_with(" principal=g-p ").iter().any(|l| l.ends_with("reason=not_admitted")));
    }

    #[tokio::test]
    async fn dns_failure_not_ipv4_and_denied_each_have_their_own_reason() {
        let entries = || vec![pub_entry("d-e", &["api.d1.test"], false, &[443], &[] as &[&str])];
        for (resolver, reason) in [
            (Arc::new(FixedResolver(vec![])) as Arc<dyn Resolver>, "dns_failed"),
            (Arc::new(FixedResolver(vec!["[2001:db8::1]:443".parse().unwrap()])), "not_ipv4"),
            (Arc::new(FixedResolver(vec!["10.96.5.5:443".parse().unwrap()])), "deny_list"),
            (Arc::new(crate::dynamic::HostMapResolver(Default::default())), "dns_failed"), // the lookup itself errors
        ] {
            let (state, keyring) = pstate(entries(), resolver);
            let sub = format!("d-p-{reason}");
            let t = tok(&keyring, &sub, &["d-e"]);
            let resp = handle(state, connect_req("api.d1.test:443", &[("x-kubeclaw-token", &t)])).await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{reason}");
            let lines = audit_lines_with(&format!(" principal={sub} "));
            assert!(lines.iter().any(|l| l.ends_with(&format!("decision=denied reason={reason}"))), "{reason}: {lines:#?}");
        }
    }

    /// Plan ruling 1 + Review Focus 4: a strict IPv4 literal no tcp entry admits is `not_admitted`, `kind=tcp`;
    /// non-strict numeric spellings stay `bad_host`, `kind=public`; both are 403.
    #[tokio::test]
    async fn a_literal_without_a_tcp_entry_is_not_admitted_and_audited_as_tcp() {
        let (state, keyring) = pstate(
            vec![
                pub_entry("l-e", &[], true, &[443], &[] as &[&str]),
                tcp_entry("l-t", &["db.l1.test"], &["198.51.100.0/24"], &[22]),
            ],
            Arc::new(NoLookup),
        );
        let only_public = tok(&keyring, "l-p", &["l-e"]);
        for (authority, kind, reason) in [
            // inside the tcp entry's cidrs, but the token does not name it
            ("198.51.100.9:22", "tcp", "not_admitted"),
            ("127.0.0.1:443", "tcp", "not_admitted"),
            ("127.1:443", "public", "not_admitted"),
            ("0x7f.0.0.1:443", "public", "not_admitted"),
            ("010.0.0.1:443", "public", "not_admitted"),
            ("2130706433:443", "public", "not_admitted"),
            ("1.2.3.4.5:443", "public", "not_admitted"),
            ("localhost:443", "public", "not_admitted"),
        ] {
            let resp = handle(state.clone(), connect_req(authority, &[("x-kubeclaw-token", &only_public)])).await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{authority}");
            let lines = audit_lines_with(" principal=l-p ");
            assert!(
                lines.iter().any(|l| {
                    l.contains(&format!("kind={kind} principal=l-p workload=job-1 entry=unknown host={authority} dest=- "))
                        && l.ends_with(&format!("decision=denied reason={reason}"))
                }),
                "{authority}: {lines:#?}"
            );
        }
    }

    /// Review Focus 4 (T10): the kind follows the chosen or matched entry; a denial with no candidate is `tcp` only for
    /// a literal; a denial WITH candidates takes `tcp` when any candidate is tcp (plan ruling 3).
    #[tokio::test]
    async fn audit_kind_follows_the_chosen_or_matched_entry() {
        let entries = || {
            vec![
                pub_entry("k-pub", &["db.k1.test"], false, &[5432], &[] as &[&str]),
                tcp_entry("k-tcp", &["db.k1.test"], &["198.51.100.0/24"], &[5432, 22]),
            ]
        };
        let denied_answer: Arc<dyn Resolver> = Arc::new(FixedResolver(vec!["10.96.5.5:5432".parse().unwrap()]));
        let failing: Arc<dyn Resolver> = Arc::new(crate::dynamic::HostMapResolver(Default::default()));
        // (resolver, creds, authority, kind, reason)
        let rows: [(Arc<dyn Resolver>, &[&str], &str, &str, &str); 5] = [
            // tcp candidate, all filtered
            (denied_answer.clone(), &["k-tcp"], "db.k1.test:5432", "tcp", "deny_list"),
            // item 2's line, unchanged
            (denied_answer.clone(), &["k-pub"], "db.k1.test:5432", "public", "deny_list"),
            // mixed: ruling 3
            (denied_answer.clone(), &["k-pub", "k-tcp"], "db.k1.test:5432", "tcp", "deny_list"),
            (failing.clone(), &["k-tcp"], "db.k1.test:5432", "tcp", "dns_failed"),
            (failing, &["k-pub"], "db.k1.test:5432", "public", "dns_failed"),
        ];
        for (i, (resolver, creds, authority, kind, reason)) in rows.into_iter().enumerate() {
            let (state, keyring) = pstate(entries(), resolver);
            let sub = format!("k-p{i}");
            let t = tok(&keyring, &sub, creds);
            let resp = handle(state, connect_req(authority, &[("x-kubeclaw-token", &t)])).await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "row {i}");
            let lines = audit_lines_with(&format!(" principal={sub} "));
            assert!(
                lines.iter().any(|l| {
                    l.contains(&format!("kind={kind} ")) && l.ends_with(&format!("decision=denied reason={reason}"))
                }),
                "row {i} ({kind}/{reason}): {lines:#?}"
            );
        }
        // No candidate: a NAME is kind=public, a LITERAL is kind=tcp (even with no credential at all).
        let (state, keyring) = pstate(entries(), Arc::new(NoLookup));
        let t = tok(&keyring, "k-pn", &["k-tcp"]);
        for (authority, kind) in [("db.k1.test:9999", "public"), ("198.51.100.9:9999", "tcp")] {
            let resp = handle(state.clone(), connect_req(authority, &[("x-kubeclaw-token", &t)])).await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN);
            assert!(audit_lines_with(" principal=k-pn ")
                .iter()
                .any(|l| {
                    l.contains(&format!("kind={kind} "))
                        && l.contains(&format!(" host={authority} "))
                        && l.ends_with("reason=not_admitted")
                }));
        }
        for (authority, kind) in [("db.k1.test:5432", "public"), ("198.51.100.9:22", "tcp")] {
            let resp = handle(state.clone(), connect_req(authority, &[])).await;
            assert_eq!(resp.status(), StatusCode::PROXY_AUTHENTICATION_REQUIRED);
            assert!(audit_lines_with(&format!(" host={authority} "))
                .iter()
                .any(|l| {
                    l.contains(&format!("kind={kind} principal=anonymous workload=- entry=unknown"))
                        && l.ends_with("reason=no_credential")
                }));
        }
    }

    /// Review Focus 3 (T4): a literal is dialled with no lookup, the audit names the literal as both host and dest,
    /// and a failed dial frees its permit and removes the key.
    #[tokio::test]
    async fn a_literal_is_dialled_without_any_lookup_and_a_failed_dial_frees_the_permit() {
        let ip = local_non_loopback_ipv4();
        // The listener is dropped at the end of the block, so the port is closed.
        let port = {
            let l = std::net::TcpListener::bind((ip, 0)).unwrap();
            l.local_addr().unwrap().port()
        };
        let (state, keyring) = pstate(
            vec![tcp_entry("n-t", &[], &[format!("{ip}/32")], &[port])],
            Arc::new(NoLookup),
        );
        let t = tok(&keyring, "n-p", &["n-t"]);
        let authority = format!("{ip}:{port}");
        let resp = handle(state.clone(), connect_req(&authority, &[("x-kubeclaw-token", &t)])).await;
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(state.public_connect_concurrency.tracked_keys(), 0, "permit released, key removed");
        assert!(audit_lines_with(" principal=n-p ").iter().any(|l| {
            l.contains(&format!(
                "kind=tcp principal=n-p workload=job-1 entry=n-t host={authority} dest={authority} decision=denied reason=dial_failed"
            ))
        }));
    }

    /// Review Focus 3 (T4 pin): a NAME answering with a public address OUTSIDE the entry's cidrs passes the filter.
    /// The cap is pre-filled so the handler stops at `cap_reached` (after the pick, before any dial) with the public
    /// dest in the line.
    #[tokio::test]
    async fn a_name_resolving_to_a_public_address_outside_cidrs_passes_the_filter() {
        let (state, keyring) = pstate(
            vec![tcp_entry("o-t", &["db.o1.test"], &["198.51.100.0/24"], &[5432])],
            Arc::new(FixedResolver(vec!["8.8.4.4:5432".parse().unwrap()])),
        );
        let held: Vec<_> = (0..MAX_PUBLIC_CONNECTS_PER_PRINCIPAL)
            .map(|_| {
                TunnelConcurrency::try_acquire_capped(
                    &state.public_connect_concurrency,
                    "o-t\no-p",
                    MAX_PUBLIC_CONNECTS_PER_PRINCIPAL,
                )
                .unwrap()
            })
            .collect();
        let t = tok(&keyring, "o-p", &["o-t"]);
        let resp = handle(state.clone(), connect_req("db.o1.test:5432", &[("x-kubeclaw-token", &t)])).await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(audit_lines_with(" principal=o-p ")
            .iter()
            .any(|l| l.contains("kind=tcp ") && l.contains("dest=8.8.4.4:5432 decision=denied reason=cap_reached")));
        drop(held);
    }

    /// H9: cap 32 per `<entry>\n<sub>`; exhausted -> 503 with `cap_reached`.
    #[tokio::test]
    async fn the_per_principal_cap_answers_503() {
        let public_ip = "8.8.4.4:443".parse().unwrap();
        let (state, keyring) = pstate(vec![pub_entry("c-e", &["api.c1.test"], false, &[443], &[] as &[&str])], Arc::new(FixedResolver(vec![public_ip])));
        let held: Vec<_> = (0..MAX_PUBLIC_CONNECTS_PER_PRINCIPAL)
            .map(|_| {
                TunnelConcurrency::try_acquire_capped(&state.public_connect_concurrency, "c-e\nc-p", MAX_PUBLIC_CONNECTS_PER_PRINCIPAL)
                    .unwrap()
            })
            .collect();
        let t = tok(&keyring, "c-p", &["c-e"]);
        let resp = handle(state.clone(), connect_req("api.c1.test:443", &[("x-kubeclaw-token", &t)])).await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(audit_lines_with(" principal=c-p ").iter().any(|l| l.contains("dest=8.8.4.4:443 decision=denied reason=cap_reached")));
        drop(held);
    }

    /// Review Focus 3: a failed dial releases its permit and leaves no key.
    #[tokio::test]
    async fn a_failed_dial_releases_its_permit_and_the_key_is_gone() {
        // No Internet: dial a closed port on this host's own non-loopback address, which the entry opens as a /32 (the
        // `local_non_loopback_ipv4()` + `open_local()` technique of tests/public_egress.rs; copy those two helpers into this
        // test module). When that address is public space no opening is needed.
        let ip = local_non_loopback_ipv4();
        let port = { let l = std::net::TcpListener::bind((ip, 0)).unwrap(); l.local_addr().unwrap().port() }; // bound then dropped: closed
        let dead = SocketAddr::new(ip.into(), port);
        let (state, keyring) = pstate(vec![pub_entry("f-e", &["api.f1.test"], false, &[port], &open_local_strs())], Arc::new(FixedResolver(vec![dead])));
        let t = tok(&keyring, "f-p", &["f-e"]);
        let resp = handle(state.clone(), connect_req(&format!("api.f1.test:{port}"), &[("x-kubeclaw-token", &t)])).await;
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(state.public_connect_concurrency.tracked_keys(), 0, "the permit was released and its key removed");
        assert!(audit_lines_with(" principal=f-p ").iter().any(|l| l.ends_with(&format!("dest={dead} decision=denied reason=dial_failed"))));
    }
}
