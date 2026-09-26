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
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::Request;
use axum::http::{Method, StatusCode};
use axum::response::Response;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::catalog::{ipv4_is_denied, CatalogEntry, Destination, ServableCatalog};
use crate::proxy::{escape_for_audit_line, AppState};
use kubeclaw_proto::TOKEN_HEADER;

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
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
/// T8: fixed, not configurable.
/// ponytail: a single global constant, not a per-entry catalog field --
/// nothing has asked for per-entry tuning yet. Upgrade path: add an
/// optional `max_concurrency` to `Destination::Tunnel` if that need shows
/// up, defaulting to this constant for every entry that omits it.
pub const MAX_TUNNELS_PER_ENTRY: usize = 8;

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
struct TunnelPermit {
    concurrency: Arc<TunnelConcurrency>,
    entry_id: String,
}

impl TunnelConcurrency {
    /// An associated function taking `&Arc<Self>` explicitly, rather than
    /// an arbitrary-self-type `self: &Arc<Self>` method, so the permit can
    /// clone (and hold onto) that `Arc` without relying on a receiver form
    /// that's easy to mis-call from a plain `&TunnelConcurrency`.
    fn try_acquire(arc: &Arc<TunnelConcurrency>, entry_id: &str) -> Option<TunnelPermit> {
        let mut counts = arc.counts.lock().unwrap();
        let count = counts.entry(entry_id.to_string()).or_insert(0);
        if *count >= MAX_TUNNELS_PER_ENTRY {
            return None;
        }
        *count += 1;
        Some(TunnelPermit {
            concurrency: arc.clone(),
            entry_id: entry_id.to_string(),
        })
    }
}

impl Drop for TunnelPermit {
    fn drop(&mut self) {
        let mut counts = self.concurrency.counts.lock().unwrap();
        if let Some(count) = counts.get_mut(&self.entry_id) {
            *count = count.saturating_sub(1);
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
fn normalize_authority(authority: &str) -> Option<(String, u16)> {
    let (host, port) = authority.rsplit_once(':')?;
    let host = strip_one_trailing_dot(host).to_ascii_lowercase();
    let port: u16 = port.parse().ok()?;
    Some((host, port))
}

fn find_tunnel_entry<'a>(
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
fn emit(line: String) {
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
fn audit_tunnel(
    event: &str,
    principal: &str,
    entry_id: &str,
    dest: &str,
    decision: &str,
    reason: &str,
) {
    let principal = escape_for_audit_line(principal);
    let dest = escape_for_audit_line(dest);
    emit(format!(
        "kubeclaw-broker: tunnel_audit event={event} principal={principal} entry={entry_id} dest={dest} decision={decision} reason={reason}"
    ));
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
fn audit_tunnel_close(
    principal: &str,
    entry_id: &str,
    dest: &str,
    bytes_sent: u64,
    bytes_received: u64,
    duration_ms: u128,
) {
    let principal = escape_for_audit_line(principal);
    let dest = escape_for_audit_line(dest);
    emit(format!(
        "kubeclaw-broker: tunnel_audit event=close principal={principal} entry={entry_id} dest={dest} bytes_sent={bytes_sent} bytes_received={bytes_received} duration_ms={duration_ms} decision=closed reason=-"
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
enum CheckError {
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
    fn reason(&self) -> &'static str {
        match self {
            CheckError::Resolution(_) => "dns_failed",
            CheckError::Denied { .. } => "deny_list",
            CheckError::NotIpv4 { .. } => "not_ipv4",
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
async fn resolve_and_check(
    resolver: &dyn Resolver,
    host: &str,
    port: u16,
    internal_ranges: &[ipnet::Ipv4Net],
    api_server: Option<Ipv4Addr>,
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
        if ipv4_is_denied(*v4.ip(), internal_ranges, api_server) {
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
async fn copy_with_idle_timeout(
    upgraded: &mut hyper_util::rt::TokioIo<hyper::upgrade::Upgraded>,
    upstream: &mut TcpStream,
    idle: Duration,
) -> (u64, u64) {
    let mut buf_client = [0u8; 8192];
    let mut buf_upstream = [0u8; 8192];
    let mut sent: u64 = 0;
    let mut received: u64 = 0;
    let mut client_open = true;
    let mut upstream_open = true;

    while client_open || upstream_open {
        tokio::select! {
            res = upgraded.read(&mut buf_client), if client_open => {
                match res {
                    Ok(0) | Err(_) => {
                        client_open = false;
                        let _ = upstream.shutdown().await;
                    }
                    Ok(n) => {
                        if upstream.write_all(&buf_client[..n]).await.is_err() {
                            client_open = false;
                        } else {
                            sent += n as u64;
                        }
                    }
                }
            }
            res = upstream.read(&mut buf_upstream), if upstream_open => {
                match res {
                    Ok(0) | Err(_) => {
                        upstream_open = false;
                        let _ = upgraded.shutdown().await;
                    }
                    Ok(n) => {
                        if upgraded.write_all(&buf_upstream[..n]).await.is_err() {
                            upstream_open = false;
                        } else {
                            received += n as u64;
                        }
                    }
                }
            }
            _ = tokio::time::sleep(idle) => {
                // No read completed on either side within `idle`: this IS
                // the idle timeout firing, as opposed to either side
                // reporting a clean close above.
                break;
            }
        }
    }
    let _ = upstream.shutdown().await;
    let _ = upgraded.shutdown().await;
    (sent, received)
}

/// The CONNECT handler proper. Reached only via `BrokerService::call`
/// (never through the axum `Router`), so nothing upstream of this function
/// has touched `req`'s body or extensions -- `hyper::upgrade::on(req)`
/// below still has an intact `OnUpgrade` to take.
pub async fn handle(state: Arc<AppState>, req: Request) -> Response {
    let Some(authority) = req.uri().authority().map(|a| a.as_str().to_string()) else {
        return plain_response(StatusCode::BAD_REQUEST);
    };
    let Some((host, port)) = normalize_authority(&authority) else {
        return plain_response(StatusCode::BAD_REQUEST);
    };
    let Some(entry) = find_tunnel_entry(&state.catalog, &host, port) else {
        audit_tunnel(
            "connect",
            "anonymous",
            "unknown",
            &format!("{host}:{port}"),
            "denied",
            "-",
        );
        return plain_response(StatusCode::NOT_FOUND);
    };
    let entry_id = entry.id.clone();

    // T3/T13(ii)/T19: a tunnel requires a capability token naming the
    // entry, verified with `verify_tunnel` -- never `verify` -- so a
    // TYP_BROKER token is structurally unable to open a tunnel no matter
    // what credentials it names.
    let Some(token) = req
        .headers()
        .get(TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
    else {
        audit_tunnel(
            "connect",
            "anonymous",
            &entry_id,
            &format!("{host}:{port}"),
            "denied",
            "-",
        );
        return plain_response(StatusCode::UNAUTHORIZED);
    };
    let claims = match state.keyring.verify_tunnel(&token) {
        Ok(c) => c,
        Err(_) => {
            audit_tunnel(
                "connect",
                "anonymous",
                &entry_id,
                &format!("{host}:{port}"),
                "denied",
                "-",
            );
            return plain_response(StatusCode::FORBIDDEN);
        }
    };
    if !claims.creds.iter().any(|c| c == &entry_id) {
        audit_tunnel(
            "connect",
            &claims.sub,
            &entry_id,
            &format!("{host}:{port}"),
            "denied",
            "-",
        );
        return plain_response(StatusCode::FORBIDDEN);
    }

    // T4/T5: resolve at connect time, check every resolved address, dial
    // exactly the address that was checked.
    //
    // Task 11 fix round 1 (T7): `err.reason()` and the resolved `addr`
    // (when `err` carries one) go straight onto the audit line -- see
    // `CheckError`'s own doc comment for why a plain `String` error used
    // to make a deny-list hit and a DNS failure indistinguishable on this
    // exact path.
    let dial_addr = match resolve_and_check(
        state.resolver.as_ref(),
        &host,
        port,
        &state.internal_ranges,
        state.api_server,
    )
    .await
    {
        Ok(addr) => addr,
        Err(err) => {
            let reason = err.reason();
            let dest = match &err {
                // The detail string is operator-diagnostic only (e.g. the
                // resolver's own I/O error) -- it never leaves this
                // process (never on the audit line, never in the 403 the
                // caller gets), but is worth a plain eprintln so a real
                // resolver failure is debuggable, not just visible as
                // `reason=dns_failed` with no further context.
                CheckError::Resolution(detail) => {
                    eprintln!("kubeclaw-broker: tunnel resolve_and_check failed: {detail}");
                    format!("{host}:{port}")
                }
                CheckError::Denied { addr } | CheckError::NotIpv4 { addr } => addr.to_string(),
            };
            audit_tunnel("connect", &claims.sub, &entry_id, &dest, "denied", reason);
            return plain_response(StatusCode::FORBIDDEN);
        }
    };

    // T8: per-entry concurrency cap, checked after the token and the
    // deny-list so a capped-out entry never leaks whether an unauthorized
    // or denied attempt would otherwise have succeeded.
    let Some(permit) = TunnelConcurrency::try_acquire(&state.tunnel_concurrency, &entry_id) else {
        audit_tunnel(
            "connect",
            &claims.sub,
            &entry_id,
            &dial_addr.to_string(),
            "denied",
            "-",
        );
        return plain_response(StatusCode::SERVICE_UNAVAILABLE);
    };

    let upstream = match TcpStream::connect(dial_addr).await {
        Ok(s) => s,
        Err(_) => {
            audit_tunnel(
                "connect",
                &claims.sub,
                &entry_id,
                &dial_addr.to_string(),
                "denied",
                "-",
            );
            return plain_response(StatusCode::BAD_GATEWAY);
        }
    };

    audit_tunnel(
        "connect",
        &claims.sub,
        &entry_id,
        &dial_addr.to_string(),
        "allowed",
        "-",
    );
    let principal = claims.sub.clone();
    let idle_timeout = state.tunnel_idle_timeout;

    // T9: the 200 response IS the upgrade signal -- everything after this
    // point is a pure byte copy, never inspected; the broker never touches
    // TLS. T15: `hyper::upgrade::on` is called on `req` (moved into the
    // spawned task) only after the response below has already been
    // returned to the caller -- the upgrade resolves once the connection
    // driver has written that response and handed the raw IO back.
    // T3/T8: the token was already checked once, above; nothing about it
    // is re-checked once the pipe is open, so an open tunnel survives its
    // token's later expiry or revocation by design.
    tokio::spawn(async move {
        let started = Instant::now();
        let upgraded = match hyper::upgrade::on(req).await {
            Ok(u) => u,
            Err(_) => return,
        };
        let mut upgraded = hyper_util::rt::TokioIo::new(upgraded);
        let mut upstream = upstream;
        // T8: a true idle timeout, not a disguised max lifetime -- see
        // `copy_with_idle_timeout`'s doc comment.
        let (sent, received) =
            copy_with_idle_timeout(&mut upgraded, &mut upstream, idle_timeout).await;
        drop(permit);
        audit_tunnel_close(
            &principal,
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

/// Test-only entry point: spawns a real broker (`BrokerService`, the exact
/// dispatch `kubeclaw-broker.rs`'s `main()` runs -- Ruling 2) on an
/// ephemeral loopback port, returning the bound address. The common case,
/// using the real `TokioResolver` and the production idle timeout.
/// `crates/broker/tests/proxy.rs`'s `connect_tests` module is the only
/// caller.
#[doc(hidden)]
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
pub async fn spawn_test_broker_with(
    catalog: ServableCatalog,
    keyring: crate::token::KeyRing,
    resolver: Arc<dyn Resolver>,
    idle_timeout: Duration,
) -> SocketAddr {
    let state = Arc::new(AppState {
        catalog,
        keyring,
        secrets: Arc::new(crate::proxy::FileSecretStore {
            base_dir: std::env::temp_dir(),
        }),
        http: crate::proxy::hardened_client_builder().build().unwrap(),
        internal_ranges: vec![],
        api_server: None,
        resolver,
        tunnel_concurrency: Arc::new(TunnelConcurrency::default()),
        tunnel_idle_timeout: idle_timeout,
    });
    let router = crate::proxy::build_router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            tower::make::Shared::new(crate::broker_service(state, router)),
        )
        .await;
    });
    addr
}
