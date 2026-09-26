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
use tokio::io::{copy_bidirectional, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::catalog::{ipv4_is_denied, CatalogEntry, Destination, ServableCatalog};
use crate::proxy::{escape_for_audit_line, AppState};
use kubeclaw_proto::TOKEN_HEADER;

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

/// T14: exact match against `tunnel_host:tunnel_port`, ASCII-lowercased,
/// one trailing dot stripped. A CONNECT authority always carries an
/// explicit port (RFC 7230 §5.3.3) -- no default-port inference is
/// attempted or needed.
fn normalize_authority(authority: &str) -> Option<(String, u16)> {
    let (host, port) = authority.rsplit_once(':')?;
    let host = host.trim_end_matches('.').to_ascii_lowercase();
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
        } => tunnel_host.trim_end_matches('.').to_ascii_lowercase() == host && *tunnel_port == port,
        _ => false,
    })
}

/// T7: one audit line at establishment, one at close -- metadata only
/// (principal, entry, resolved destination, decision), never a body or a
/// token. Reuses `proxy.rs`'s `escape_for_audit_line` (spec E11) rather
/// than duplicating that escaping discipline: `principal` is
/// attacker-influenced (a JWT `sub` claim `token.rs` places no charset
/// constraint on), and `dest` is sourced from an unauthenticated caller's
/// raw CONNECT authority in a denial audit line, before any token has been
/// checked.
fn audit_tunnel(event: &str, principal: &str, entry_id: &str, dest: &str, decision: &str) {
    let principal = escape_for_audit_line(principal);
    let dest = escape_for_audit_line(dest);
    eprintln!(
        "kubeclaw-broker: tunnel_audit event={event} principal={principal} entry={entry_id} dest={dest} decision={decision}"
    );
}

/// Resolves `host` at connect time and checks EVERY resolved address
/// against the deny-list before returning any of them (T4/T5): a mixed DNS
/// answer (some addresses denied, some not) fails the WHOLE attempt, never
/// just the denied addresses -- a rebinding signal, not a menu to pick the
/// safe half of. The returned address is what gets dialed directly, by IP,
/// never by re-resolving `host` a second time (closes the TOCTOU where a
/// second lookup could return a different, unchecked address).
async fn resolve_and_check(
    host: &str,
    port: u16,
    internal_ranges: &[ipnet::Ipv4Net],
    api_server: Option<Ipv4Addr>,
) -> Result<SocketAddr, String> {
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| format!("DNS resolution for '{host}' failed: {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("DNS resolution for '{host}' returned no addresses"));
    }
    let mut first_ipv4: Option<SocketAddr> = None;
    for addr in &addrs {
        let SocketAddr::V4(v4) = addr else {
            return Err(format!(
                "'{host}' resolved a non-IPv4 address ({addr}) -- this feature is IPv4-only"
            ));
        };
        if ipv4_is_denied(*v4.ip(), internal_ranges, api_server) {
            return Err(format!(
                "'{host}' resolved {addr}, which is in the deny-list -- refusing the whole attempt"
            ));
        }
        first_ipv4.get_or_insert(*addr);
    }
    Ok(first_ipv4.expect("addrs was non-empty and every entry either errored or set first_ipv4"))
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
        );
        return plain_response(StatusCode::FORBIDDEN);
    }

    // T4/T5: resolve at connect time, check every resolved address, dial
    // exactly the address that was checked.
    let dial_addr =
        match resolve_and_check(&host, port, &state.internal_ranges, state.api_server).await {
            Ok(addr) => addr,
            Err(_detail) => {
                audit_tunnel(
                    "connect",
                    &claims.sub,
                    &entry_id,
                    &format!("{host}:{port}"),
                    "denied",
                );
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
        let copy = copy_bidirectional(&mut upgraded, &mut upstream);
        // T8: idle timeout, no max lifetime -- a long-lived phone-channel
        // connection is the point, so nothing here bounds total duration.
        let (sent, received) = match timeout(idle_timeout, copy).await {
            Ok(Ok((a, b))) => (a, b),
            Ok(Err(_)) | Err(_) => (0, 0),
        };
        let _ = upstream.shutdown().await;
        drop(permit);
        audit_tunnel(
            "close",
            &principal,
            &entry_id,
            &format!(
                "bytes_sent={sent} bytes_received={received} duration_ms={}",
                started.elapsed().as_millis()
            ),
            "closed",
        );
    });

    Response::builder()
        .status(StatusCode::OK)
        .body(Body::empty())
        .expect("a fixed 200 status with an empty body is always a valid response")
}

/// Test-only entry point: spawns a real broker (`BrokerService`, the exact
/// dispatch `kubeclaw-broker.rs`'s `main()` runs -- Ruling 2) on an
/// ephemeral loopback port, returning the bound address.
/// `crates/broker/tests/proxy.rs`'s `connect_tests` module is the only
/// caller.
#[doc(hidden)]
pub async fn spawn_test_broker(
    catalog: ServableCatalog,
    keyring: crate::token::KeyRing,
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
        tunnel_concurrency: Arc::new(TunnelConcurrency::default()),
        tunnel_idle_timeout: DEFAULT_IDLE_TIMEOUT,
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
