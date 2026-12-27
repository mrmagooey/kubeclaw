//! The accept loop of the Rust data plane (the proxy port): connection deadlines, idle keep-alive and the
//! connection cap, in front of `BrokerService`.
//!
//! * A connection that sends no first byte within `Limits::header_timeout` of being accepted is closed silently.
//! * A request whose head is not complete `Limits::header_timeout` after its first byte is answered `408`.
//! * A connection with no request in flight is closed after `Limits::idle_timeout` (a pooled client that idles past
//!   the head deadline and then reuses its connection is not reset).
//! * At most `Limits::conn_cap` connections are served: the loop takes a permit BEFORE it calls `accept`, so a full
//!   cap leaves new connections in the kernel backlog and never closes an established one. The permit lives in the
//!   socket wrapper, so a CONNECT tunnel or a WebSocket (which owns the socket after the upgrade) keeps its slot for
//!   its whole life.
//! * At most `Limits::peer_cap` connections are served for one peer IP address (a tunnel counts while it lives). A
//!   connection over it is closed at once after `accept`, without waiting, so one pod cannot take every slot. Behind a
//!   node-level SNAT the pods of a node share one address and so share the cap.
//!
//! hyper's own header timer starts when the connection begins waiting for a request head, not at the first byte, and
//! it starts again after every response. Used alone with the head value it would reset an idle pooled connection at
//! the head deadline, so it is set past every deadline of ours and [`HeadGuard`] owns the rules. Both HTTP/1 and
//! HTTP/2 over cleartext are served, as the previous listener did.

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, StatusCode};
use axum::response::Response;
use axum::Router;
use hyper::body::{Body as HttpBody, Frame, Incoming, SizeHint};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use hyper_util::service::TowerToHyperService;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::{Instant, Sleep};
use tower::Service;

use crate::proxy::{opaque_error, AppState};
use crate::shutdown::Shutdown;
use crate::{BrokerService, Limits};

/// What the accept loop takes connections from: a `TcpListener`, or a scripted source in tests.
#[async_trait::async_trait]
pub(crate) trait AcceptSource: Send + Sync {
    async fn accept(&self) -> io::Result<(TcpStream, SocketAddr)>;
}

#[async_trait::async_trait]
impl AcceptSource for tokio::net::TcpListener {
    async fn accept(&self) -> io::Result<(TcpStream, SocketAddr)> {
        tokio::net::TcpListener::accept(self).await
    }
}

/// Connection-level `accept` errors (the peer came and went) are retried at once; anything else (descriptor
/// exhaustion) is logged and waited out for a second so the loop does not spin.
async fn tcp_accept<A: AcceptSource>(source: &A) -> Option<(TcpStream, SocketAddr)> {
    match source.accept().await {
        Ok(conn) => Some(conn),
        Err(e) => {
            let routine = matches!(
                e.kind(),
                io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::ConnectionReset
            );
            if !routine {
                eprintln!("kubeclaw-broker: accept error on the proxy listener: {e}");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            None
        }
    }
}

/// Serves the proxy port on `listener` until `shutdown` fires, then stops accepting, lets every open connection finish
/// its in-flight request and returns `Ok(())` after the last connection task has ended. Upgraded connections (tunnels,
/// WebSockets) are not waited for.
pub async fn run(
    listener: tokio::net::TcpListener,
    state: Arc<AppState>,
    router: Router,
    limits: Arc<Limits>,
    shutdown: Shutdown,
) -> io::Result<()> {
    accept_loop(listener, state, router, limits, shutdown).await
}

pub(crate) async fn accept_loop<A: AcceptSource>(
    source: A,
    state: Arc<AppState>,
    router: Router,
    limits: Arc<Limits>,
    shutdown: Shutdown,
) -> io::Result<()> {
    let cap = Arc::new(Semaphore::new(limits.conn_cap));
    let peers: PeerCounts = Arc::new(Mutex::new(HashMap::new()));
    // Every connection task holds a clone of `drained_tx`; `recv` returns once the last is gone.
    let (drained_tx, mut drained_rx) = tokio::sync::mpsc::channel::<()>(1);
    loop {
        // The slot is taken before `accept`: with the cap full nothing is accepted and nothing is closed.
        let permit = tokio::select! {
            biased;
            _ = shutdown.clone().wait() => break,
            p = cap.clone().acquire_owned() => p.expect("the cap semaphore is never closed"),
        };
        let accepted = tokio::select! {
            biased;
            _ = shutdown.clone().wait() => break,
            c = tcp_accept(&source) => c,
        };
        let Some((stream, peer)) = accepted else {
            continue;
        };
        // Over its share the connection is closed at once; the loop goes straight on to the next accept.
        let Some(slot) = Slot::take(permit, &peers, peer.ip(), limits.peer_cap) else {
            drop(stream);
            continue;
        };
        let service = BrokerService {
            state: state.clone(),
            router: router.clone(),
            peer: Some(peer),
        };
        let conn_shutdown = shutdown.clone();
        let drain_guard = drained_tx.clone();
        let limits = limits.clone();
        tokio::spawn(async move {
            let _drain_guard = drain_guard;
            serve_connection(stream, slot, service, &limits, conn_shutdown).await;
        });
    }
    // Close the listening socket now: new connections are refused while the open ones drain.
    drop(source);
    drop(drained_tx);
    let _ = drained_rx.recv().await;
    Ok(())
}

type PeerCounts = Arc<Mutex<HashMap<IpAddr, usize>>>;

/// A connection's claim on the cap: the global permit and a count against its peer address. Both are given back when it
/// drops, which is when the socket (or the tunnel that took it over) is gone.
struct Slot {
    _permit: OwnedSemaphorePermit,
    peers: PeerCounts,
    ip: IpAddr,
}

impl Slot {
    /// `None` (the permit is released) when `ip` already has `peer_cap` connections.
    fn take(
        permit: OwnedSemaphorePermit,
        peers: &PeerCounts,
        ip: IpAddr,
        peer_cap: usize,
    ) -> Option<Slot> {
        let ip = ip.to_canonical();
        {
            let mut m = peers.lock().unwrap_or_else(|e| e.into_inner());
            let n = m.entry(ip).or_insert(0);
            if *n >= peer_cap {
                return None;
            }
            *n += 1;
        }
        Some(Slot {
            _permit: permit,
            peers: peers.clone(),
            ip,
        })
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut m = self.peers.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = m.get_mut(&self.ip) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                m.remove(&self.ip);
            }
        }
    }
}

/// The most one connection may buffer of a request head (hyper's own default is about 408 KiB).
pub(crate) const MAX_HEAD_BUFFER: usize = 64 * 1024;

async fn serve_connection(
    stream: TcpStream,
    permit: Slot,
    service: BrokerService,
    limits: &Limits,
    shutdown: Shutdown,
) {
    let shared = Arc::new(Shared::new());
    let guard = HeadGuard::new(stream, shared.clone(), permit, limits);
    let service = TowerToHyperService::new(ConnService {
        inner: service,
        shared,
    });
    let mut builder = auto::Builder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(TokioTimer::new())
        .keep_alive(true)
        // A request head larger than this is refused (431) and the connection closed: the default of about 408 KiB per
        // connection times the connection cap would exceed the pod's memory limit.
        .max_buf_size(MAX_HEAD_BUFFER)
        // Past every deadline of `HeadGuard`, which owns them (see the module comment).
        .header_read_timeout(limits.idle_timeout + limits.header_timeout);
    builder
        .http2()
        .timer(TokioTimer::new())
        .keep_alive_interval(Some(limits.h2_keepalive_interval))
        .keep_alive_timeout(limits.h2_keepalive_timeout)
        .max_concurrent_streams(limits.h2_max_streams);
    // A connection-level error (reset, a deadline of ours) is routine and not worth a line per connection.
    let conn = builder.serve_connection_with_upgrades(TokioIo::new(guard), service);
    tokio::pin!(conn);
    tokio::select! {
        _ = conn.as_mut() => {}
        _ = shutdown.wait() => {
            conn.as_mut().graceful_shutdown();
            let _ = conn.await;
        }
    }
}

// ---- the per-connection deadline state ----

#[derive(Clone, Copy)]
enum Phase {
    /// No bytes of a request yet; since when.
    Waiting(Instant),
    /// Bytes of a request head arrived at this instant and the head is not complete.
    Head(Instant),
    /// The connection was handed to a tunnel or WebSocket: no deadline of ours applies.
    Upgraded,
}

struct Inner {
    phase: Phase,
    in_flight: usize,
    /// A request has been seen on this connection (so a wait is an idle wait, not a first-byte wait).
    started: bool,
    h2: bool,
    /// The first bytes of the connection, until three are known (the HTTP/2 preface check).
    sniff: Vec<u8>,
    /// Live tunnels over HTTP/2 (each a stream of this connection): while any lives, the connection-level
    /// deadlines are lifted.
    tunnels: usize,
    /// Response frames handed to the transport and not yet followed by another poll of their body, by body id.
    unconsumed: std::collections::HashMap<u64, Instant>,
    waker: Option<Waker>,
}

struct Shared(Mutex<Inner>);

impl Shared {
    fn new() -> Self {
        Shared(Mutex::new(Inner {
            phase: Phase::Waiting(Instant::now()),
            in_flight: 0,
            started: false,
            h2: false,
            sniff: Vec::new(),
            tunnels: 0,
            unconsumed: std::collections::HashMap::new(),
            waker: None,
        }))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_upgraded(&self) -> bool {
        matches!(self.lock().phase, Phase::Upgraded)
    }

    fn upgraded(&self) {
        self.lock().phase = Phase::Upgraded;
    }
}

/// One request (or HTTP/2 stream) in flight: held from the call of the service until its response body is dropped.
struct Flight {
    shared: Arc<Shared>,
    tunnel: bool,
}

impl Flight {
    fn start(shared: &Arc<Shared>) -> Flight {
        let mut g = shared.lock();
        g.in_flight += 1;
        g.started = true;
        Flight {
            shared: shared.clone(),
            tunnel: false,
        }
    }

    /// A flight that stands for a tunnel stream of an HTTP/2 connection, for the tunnel's whole life.
    fn tunnel(shared: &Arc<Shared>) -> Flight {
        let mut g = shared.lock();
        g.in_flight += 1;
        g.started = true;
        g.tunnels += 1;
        Flight {
            shared: shared.clone(),
            tunnel: true,
        }
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        let waker = {
            let mut g = self.shared.lock();
            g.in_flight = g.in_flight.saturating_sub(1);
            if self.tunnel {
                g.tunnels = g.tunnels.saturating_sub(1);
            }
            if g.in_flight == 0 && !matches!(g.phase, Phase::Upgraded) {
                g.phase = Phase::Waiting(Instant::now());
            }
            g.waker.take()
        };
        // The reader may be parked with no timer armed (it was in flight); let it arm one now.
        if let Some(w) = waker {
            w.wake();
        }
    }
}

/// Attached to an HTTP/2 CONNECT request so the tunnel task can keep the connection's deadlines lifted while it
/// runs (the tunnel's stream is not the connection's to cut). Taken out of the request by the tunnel task.
#[derive(Clone)]
pub(crate) struct TunnelHold {
    _flight: Arc<Flight>,
}

/// Put on an HTTP/2 CONNECT request in place of a hold: it holds nothing. The handler turns it into a
/// [`TunnelHold`] with [`take_tunnel_hold`] only once it has decided the CONNECT is answered 200, so a refused
/// CONNECT never lifts the connection's deadlines.
#[derive(Clone)]
pub(crate) struct TunnelHoldSource(Arc<Shared>);

/// Removes the [`TunnelHoldSource`] from `req` and starts the hold; `None` when the request is not an HTTP/2
/// CONNECT of an accept-loop connection.
pub(crate) fn take_tunnel_hold(req: &mut axum::extract::Request) -> Option<TunnelHold> {
    let source = req.extensions_mut().remove::<TunnelHoldSource>()?;
    Some(TunnelHold {
        _flight: Arc::new(Flight::tunnel(&source.0)),
    })
}

const HEAD_TIMEOUT_RESPONSE_BODY: &str = "request timeout";

/// The socket of one connection. It arms the deadlines of the module comment on every read, answers `408` when a head
/// is late, and owns the connection's cap permit for as long as the socket lives (an upgrade moves the socket, and
/// with it the permit, into the tunnel).
struct HeadGuard {
    inner: TcpStream,
    shared: Arc<Shared>,
    header_timeout: Duration,
    idle_timeout: Duration,
    sleep: Option<(Instant, Pin<Box<Sleep>>)>,
    /// Armed while a write has been pending; cleared by any progress.
    stall: Option<Pin<Box<Sleep>>>,
    _permit: Slot,
}

impl HeadGuard {
    fn new(inner: TcpStream, shared: Arc<Shared>, permit: Slot, limits: &Limits) -> Self {
        HeadGuard {
            inner,
            shared,
            header_timeout: limits.header_timeout,
            idle_timeout: limits.idle_timeout,
            sleep: None,
            stall: None,
            _permit: permit,
        }
    }

    /// Bytes arrived: the start of a request head when none is in flight. The HTTP/2 prior-knowledge preface starts
    /// with `PRI`; until three bytes are known the connection is treated as a head in progress (so a stalled
    /// preface is still cut at the head deadline).
    fn note_bytes(&self, bytes: &[u8]) {
        let mut g = self.shared.lock();
        if !g.started && !g.h2 && g.sniff.len() < 3 {
            let take = (3 - g.sniff.len()).min(bytes.len());
            g.sniff.extend_from_slice(&bytes[..take]);
            if g.sniff == b"PRI" {
                // There is no request head to wait for on HTTP/2; only idleness applies.
                g.h2 = true;
                g.started = true;
                g.phase = Phase::Waiting(Instant::now());
                return;
            }
        }
        if g.in_flight > 0 || g.h2 {
            return;
        }
        if matches!(g.phase, Phase::Waiting(_)) {
            g.phase = Phase::Head(Instant::now());
        }
    }

    /// The instant the connection must be closed at, and whether a `408` is owed, or `None` while a request is in flight.
    fn deadline(&self, cx: &Context<'_>) -> Option<(Instant, bool)> {
        let mut g = self.shared.lock();
        g.waker = Some(cx.waker().clone());
        if g.in_flight > 0 {
            if g.tunnels > 0 {
                return None;
            }
            // A response frame that nothing has asked a successor of for the idle timeout: the peer is not taking
            // the stream (a flow-control window it never opens). Cut the connection.
            return g
                .unconsumed
                .values()
                .min()
                .map(|at| (*at + self.idle_timeout, false));
        }
        match g.phase {
            Phase::Upgraded => None,
            Phase::Head(at) => Some((at + self.header_timeout, true)),
            Phase::Waiting(at) => {
                let wait = if g.started {
                    self.idle_timeout
                } else {
                    self.header_timeout
                };
                Some((at + wait, false))
            }
        }
    }

    /// A write that makes no progress for the idle timeout ends the connection (a peer that stopped reading holds
    /// its request in flight for ever otherwise). Never applied after an upgrade: a tunnel's byte stream is not
    /// ours to cut.
    fn write_deadline<T>(
        &mut self,
        cx: &mut Context<'_>,
        r: Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        if r.is_ready() || self.shared.is_upgraded() || self.shared.lock().tunnels > 0 {
            self.stall = None;
            return r;
        }
        let idle = self.idle_timeout;
        let sleep = self
            .stall
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(idle)));
        if sleep.as_mut().poll(cx).is_ready() {
            self.stall = None;
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "write stalled",
            )));
        }
        Poll::Pending
    }

    fn late(&mut self, answer_408: bool) -> io::Error {
        if answer_408 {
            // Called for its log line only (the response is written below, by hand).
            let _ = opaque_error(
                StatusCode::REQUEST_TIMEOUT,
                "request head not complete before the header deadline",
                HEAD_TIMEOUT_RESPONSE_BODY,
            );
            let resp = format!(
                "HTTP/1.1 408 Request Timeout\r\ncontent-type: text/plain; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                HEAD_TIMEOUT_RESPONSE_BODY.len(),
                HEAD_TIMEOUT_RESPONSE_BODY
            );
            // Best effort: the socket's send buffer is empty at this point of a request that has not been answered.
            let _ = self.inner.try_write(resp.as_bytes());
        }
        io::Error::new(io::ErrorKind::TimedOut, "connection deadline")
    }
}

impl AsyncRead for HeadGuard {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        if let Poll::Ready(r) = Pin::new(&mut this.inner).poll_read(cx, buf) {
            if r.is_ok() && buf.filled().len() > before {
                this.note_bytes(&buf.filled()[before..]);
            }
            return Poll::Ready(r);
        }
        let Some((at, answer_408)) = this.deadline(cx) else {
            this.sleep = None;
            return Poll::Pending;
        };
        match &mut this.sleep {
            Some((armed, _)) if *armed == at => {}
            Some((armed, sleep)) => {
                sleep.as_mut().reset(at);
                *armed = at;
            }
            None => this.sleep = Some((at, Box::pin(tokio::time::sleep_until(at)))),
        }
        let (_, sleep) = this.sleep.as_mut().expect("armed above");
        if sleep.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(this.late(answer_408)));
        }
        Poll::Pending
    }
}

impl AsyncWrite for HeadGuard {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let r = Pin::new(&mut this.inner).poll_write(cx, buf);
        this.write_deadline(cx, r)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        // A flush of a socket is a no-op that is always ready: it is not progress, and must not clear a stall.
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let r = Pin::new(&mut this.inner).poll_write_vectored(cx, bufs);
        this.write_deadline(cx, r)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

// ---- the service hyper drives ----

/// `BrokerService` seen from hyper: maps the body type, counts the request as in flight until its response body is
/// dropped, and marks the connection upgraded when the response hands it to a tunnel or a WebSocket.
#[derive(Clone)]
struct ConnService {
    inner: BrokerService,
    shared: Arc<Shared>,
}

impl Service<hyper::Request<Incoming>> for ConnService {
    type Response = Response;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Response, Infallible>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: hyper::Request<Incoming>) -> Self::Future {
        let flight = Flight::start(&self.shared);
        let shared = self.shared.clone();
        let was_connect = req.method() == Method::CONNECT;
        let h2 = req.version() == hyper::Version::HTTP_2;
        let mut req = req.map(Body::new);
        if was_connect && h2 {
            req.extensions_mut()
                .insert(TunnelHoldSource(self.shared.clone()));
        }
        let fut = self.inner.call(req);
        Box::pin(async move {
            let resp = fut.await?;
            let status = resp.status();
            // HTTP/1: the whole connection becomes the tunnel's byte stream. HTTP/2 tunnels are streams, held by
            // `TunnelHold` instead.
            if !h2
                && (status == StatusCode::SWITCHING_PROTOCOLS
                    || (was_connect && status.is_success()))
            {
                shared.upgraded();
            }
            let (parts, body) = resp.into_parts();
            Ok(Response::from_parts(
                parts,
                Body::new(Tracked {
                    body,
                    id: NEXT_BODY_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                    shared: shared.clone(),
                    _flight: flight,
                }),
            ))
        })
    }
}

static NEXT_BODY_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// A response body that keeps its request in flight until it is dropped, and records each data frame it hands out
/// until its body is polled again (see `Inner::unconsumed`).
struct Tracked {
    body: Body,
    id: u64,
    shared: Arc<Shared>,
    _flight: Flight,
}

impl Drop for Tracked {
    fn drop(&mut self) {
        self.shared.lock().unconsumed.remove(&self.id);
    }
}

impl HttpBody for Tracked {
    type Data = axum::body::Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        // Being polled again means the previous frame was taken.
        self.shared.lock().unconsumed.remove(&self.id);
        let polled = Pin::new(&mut self.body).poll_frame(cx);
        if let Poll::Ready(Some(Ok(frame))) = &polled {
            if frame.is_data() {
                let waker = {
                    let mut g = self.shared.lock();
                    g.unconsumed.insert(self.id, Instant::now());
                    g.waker.take()
                };
                if let Some(w) = waker {
                    w.wake();
                }
            }
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant as StdInstant;

    use axum::extract::Extension;
    use axum::routing::{get, post};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use crate::connect::{test_app_state, TokioResolver};
    use crate::shutdown::Trigger;

    /// Wraps a listener: counts the connections accepted and replays scripted `accept` errors first.
    struct TestSource {
        listener: tokio::net::TcpListener,
        errors: Mutex<VecDeque<io::ErrorKind>>,
        accepted: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl AcceptSource for TestSource {
        async fn accept(&self) -> io::Result<(TcpStream, SocketAddr)> {
            if let Some(kind) = self.errors.lock().unwrap().pop_front() {
                return Err(io::Error::from(kind));
            }
            let r = self.listener.accept().await;
            if r.is_ok() {
                self.accepted.fetch_add(1, Ordering::SeqCst);
            }
            r
        }
    }

    struct Rig {
        addr: SocketAddr,
        trigger: Trigger,
        done: tokio::task::JoinHandle<io::Result<()>>,
        accepted: Arc<AtomicUsize>,
    }

    fn limits(head_ms: u64, idle_ms: u64, cap: usize) -> Limits {
        Limits {
            header_timeout: Duration::from_millis(head_ms),
            idle_timeout: Duration::from_millis(idle_ms),
            conn_cap: cap,
            ..Limits::default()
        }
    }

    fn test_router() -> Router {
        Router::new()
            .route("/get", get(|| async { "ok" }))
            .route(
                "/slow",
                get(|| async {
                    tokio::time::sleep(Duration::from_millis(800)).await;
                    "slow-done"
                }),
            )
            .route("/big", get(|| async { big_body(BIG) }))
            .route("/big_paused", get(|| async { big_body_after_head(BIG) }))
            .route(
                "/post",
                post(|body: axum::body::Bytes| async move { body.len().to_string() }),
            )
            .route(
                "/peer",
                get(|Extension(p): Extension<crate::PeerAddr>| async move { p.0.to_string() }),
            )
    }

    async fn rig_with(limits: Limits, errors: Vec<io::ErrorKind>) -> Rig {
        let catalog = crate::Catalog { entries: vec![] }
            .into_servable(&[], None)
            .unwrap();
        let state = test_app_state(
            catalog,
            crate::KeyRing::generate("k1"),
            Arc::new(TokioResolver),
            Duration::from_secs(30),
            crate::decision::JobGate::test_bypass(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let source = TestSource {
            listener,
            errors: Mutex::new(errors.into()),
            accepted: accepted.clone(),
        };
        let (trigger, shutdown) = Shutdown::channel();
        let done = tokio::spawn(accept_loop(
            source,
            state,
            test_router(),
            Arc::new(limits),
            shutdown,
        ));
        Rig {
            addr,
            trigger,
            done,
            accepted,
        }
    }

    async fn rig(limits: Limits) -> Rig {
        rig_with(limits, vec![]).await
    }

    /// Reads one response (status, body) by its content-length; `None` when the connection ended first.
    async fn read_response(sock: &mut TcpStream) -> Option<(u16, String)> {
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if sock.read(&mut b).await.ok()? == 0 {
                return None;
            }
            head.push(b[0]);
        }
        let text = String::from_utf8_lossy(&head).to_string();
        let status = text.split_whitespace().nth(1)?.parse().ok()?;
        let len = text
            .lines()
            .find_map(|l| {
                l.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|v| v.trim().parse::<usize>().unwrap())
            })
            .unwrap_or(0);
        let mut body = vec![0u8; len];
        sock.read_exact(&mut body).await.ok()?;
        Some((status, String::from_utf8_lossy(&body).to_string()))
    }

    async fn fetch(sock: &mut TcpStream, path: &str) -> Option<(u16, String)> {
        let req = format!("GET {path} HTTP/1.1\r\nHost: t\r\n\r\n");
        sock.write_all(req.as_bytes()).await.ok()?;
        read_response(sock).await
    }

    /// Seconds until the peer closes the socket (reading to EOF), or `None` after `limit`.
    async fn closed_after(sock: &mut TcpStream, limit: Duration) -> Option<(Duration, Vec<u8>)> {
        let start = StdInstant::now();
        let mut got = Vec::new();
        let mut buf = [0u8; 256];
        loop {
            match tokio::time::timeout(limit.saturating_sub(start.elapsed()), sock.read(&mut buf))
                .await
            {
                Err(_) => return None,
                Ok(Ok(0)) | Ok(Err(_)) => return Some((start.elapsed(), got)),
                Ok(Ok(n)) => got.extend_from_slice(&buf[..n]),
            }
        }
    }

    #[tokio::test]
    async fn a_connection_with_no_first_byte_is_dropped_at_the_header_deadline_not_the_idle_value()
    {
        let r = rig(limits(1000, 3000, 100)).await;
        let mut s = TcpStream::connect(r.addr).await.unwrap();
        let (after, got) = closed_after(&mut s, Duration::from_secs(5))
            .await
            .expect("closed");
        assert!(got.is_empty(), "closed silently: {got:?}");
        assert!(
            after >= Duration::from_millis(950) && after < Duration::from_millis(1900),
            "{after:?}"
        );
    }

    #[tokio::test]
    async fn a_slow_header_is_408_at_the_header_deadline() {
        let r = rig(limits(1000, 3000, 100)).await;
        let mut s = TcpStream::connect(r.addr).await.unwrap();
        s.write_all(b"GET /get HT").await.unwrap();
        let (after, got) = closed_after(&mut s, Duration::from_secs(5))
            .await
            .expect("closed");
        let text = String::from_utf8_lossy(&got).to_string();
        assert!(text.starts_with("HTTP/1.1 408"), "{text}");
        assert!(text.ends_with("request timeout"), "{text}");
        assert!(
            after >= Duration::from_millis(950) && after < Duration::from_millis(1900),
            "{after:?}"
        );
    }

    #[tokio::test]
    async fn a_pooled_client_idle_past_the_header_deadline_can_post_without_a_reset() {
        let r = rig(limits(1000, 4000, 100)).await;
        let mut s = TcpStream::connect(r.addr).await.unwrap();
        assert_eq!(fetch(&mut s, "/get").await, Some((200, "ok".into())));
        tokio::time::sleep(Duration::from_millis(2000)).await;
        s.write_all(b"POST /post HTTP/1.1\r\nHost: t\r\ncontent-length: 5\r\n\r\nhello")
            .await
            .unwrap();
        assert_eq!(read_response(&mut s).await, Some((200, "5".into())));
        assert_eq!(
            r.accepted.load(Ordering::SeqCst),
            1,
            "one connection served both"
        );
    }

    #[tokio::test]
    async fn an_idle_connection_is_closed_at_the_idle_deadline() {
        let r = rig(limits(500, 2000, 100)).await;
        let mut s = TcpStream::connect(r.addr).await.unwrap();
        assert_eq!(fetch(&mut s, "/get").await, Some((200, "ok".into())));
        let (after, got) = closed_after(&mut s, Duration::from_secs(6))
            .await
            .expect("closed");
        assert!(got.is_empty(), "silent: {got:?}");
        assert!(
            after >= Duration::from_millis(1900) && after < Duration::from_millis(2300),
            "{after:?}"
        );
    }

    #[tokio::test]
    async fn a_request_in_progress_is_not_idle() {
        let r = rig(limits(500, 1500, 100)).await;
        let mut s = TcpStream::connect(r.addr).await.unwrap();
        s.write_all(b"POST /post HTTP/1.1\r\nHost: t\r\ncontent-length: 4\r\n\r\n")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(2500)).await; // longer than the idle value
        s.write_all(b"body").await.unwrap();
        assert_eq!(read_response(&mut s).await, Some((200, "4".into())));
    }

    #[tokio::test]
    async fn the_cap_stops_accepting_without_closing_established_connections() {
        let r = rig(limits(5000, 20_000, 3)).await;
        let mut held = Vec::new();
        for _ in 0..3 {
            let mut s = TcpStream::connect(r.addr).await.unwrap();
            assert_eq!(fetch(&mut s, "/get").await, Some((200, "ok".into())));
            held.push(s);
        }
        // The fourth completes the TCP handshake (kernel backlog) and then gets nothing.
        let mut fourth = TcpStream::connect(r.addr).await.unwrap();
        fourth
            .write_all(b"GET /get HTTP/1.1\r\nHost: t\r\n\r\n")
            .await
            .unwrap();
        let waited =
            tokio::time::timeout(Duration::from_millis(700), read_response(&mut fourth)).await;
        assert!(
            waited.is_err(),
            "no response while the cap is full: {waited:?}"
        );
        assert_eq!(
            r.accepted.load(Ordering::SeqCst),
            3,
            "the fourth was left in the backlog, not accepted"
        );
        for s in held.iter_mut() {
            assert_eq!(
                fetch(s, "/get").await,
                Some((200, "ok".into())),
                "established connections still answer"
            );
        }
        drop(held.pop());
        let late = tokio::time::timeout(Duration::from_secs(3), read_response(&mut fourth)).await;
        assert_eq!(
            late.expect("served once a slot freed"),
            Some((200, "ok".into()))
        );
    }

    #[tokio::test]
    async fn an_oversized_request_head_is_refused_and_frees_its_slot() {
        let r = rig(limits(5000, 20_000, 1)).await;
        let mut s = TcpStream::connect(r.addr).await.unwrap();
        let mut head = b"GET /get HTTP/1.1\r\nHost: t\r\nX-Pad: ".to_vec();
        head.extend(std::iter::repeat_n(b'a', 100 * 1024));
        head.extend_from_slice(b"\r\n\r\n");
        // The server may close before the whole head is written; that is fine.
        let _ = s.write_all(&head).await;
        let (_, got) = closed_after(&mut s, Duration::from_secs(3))
            .await
            .expect("the connection is closed");
        let text = String::from_utf8_lossy(&got).to_string();
        assert!(
            text.starts_with("HTTP/1.1 431"),
            "431 expected, got {text:?}"
        );
        drop(s);
        // The only slot is free again.
        let mut again = TcpStream::connect(r.addr).await.unwrap();
        let ok = tokio::time::timeout(Duration::from_secs(3), fetch(&mut again, "/get")).await;
        assert_eq!(ok.expect("slot freed"), Some((200, "ok".into())));
    }

    /// A head far under `MAX_HEAD_BUFFER` is served and one far over it is refused with 431 (neither size is near the boundary, so
    /// how the bytes are read cannot change the outcome).
    #[tokio::test]
    async fn a_16_kib_head_is_served_and_a_256_kib_head_is_refused() {
        let r = rig(limits(5000, 20_000, 2)).await;
        for (pad, expect_ok) in [(16 * 1024, true), (256 * 1024, false)] {
            let mut s = TcpStream::connect(r.addr).await.unwrap();
            let mut head = b"GET /get HTTP/1.1\r\nHost: t\r\nX-Pad: ".to_vec();
            head.extend(std::iter::repeat_n(b'a', pad));
            head.extend_from_slice(b"\r\n\r\n");
            // The server may close before the whole head is written; that is fine.
            let _ = s.write_all(&head).await;
            if expect_ok {
                let got = tokio::time::timeout(Duration::from_secs(3), read_response(&mut s)).await;
                assert_eq!(
                    got.expect("answered"),
                    Some((200, "ok".into())),
                    "{pad} bytes"
                );
            } else {
                let (_, got) = closed_after(&mut s, Duration::from_secs(3))
                    .await
                    .expect("the connection is closed");
                let text = String::from_utf8_lossy(&got).to_string();
                assert!(
                    text.starts_with("HTTP/1.1 431"),
                    "431 expected for {pad} bytes, got {text:?}"
                );
            }
        }
    }

    async fn connect_from(local: &str, to: SocketAddr) -> TcpStream {
        let sock = tokio::net::TcpSocket::new_v4().unwrap();
        sock.bind(format!("{local}:0").parse().unwrap()).unwrap();
        sock.connect(to).await.unwrap()
    }

    #[tokio::test]
    async fn one_peer_cannot_take_more_than_its_share_of_the_slots() {
        let r = rig(Limits {
            peer_cap: 2,
            ..limits(5000, 20_000, 10)
        })
        .await;
        let mut a = connect_from("127.0.0.1", r.addr).await;
        let mut b = connect_from("127.0.0.1", r.addr).await;
        assert_eq!(fetch(&mut a, "/get").await, Some((200, "ok".into())));
        assert_eq!(fetch(&mut b, "/get").await, Some((200, "ok".into())));
        // The third from the same address is closed at once, not left waiting.
        let mut third = connect_from("127.0.0.1", r.addr).await;
        let _ = third
            .write_all(b"GET /get HTTP/1.1\r\nHost: t\r\n\r\n")
            .await;
        let (after, got) = closed_after(&mut third, Duration::from_secs(2))
            .await
            .expect("closed");
        assert!(after < Duration::from_secs(1), "closed after {after:?}");
        assert!(got.is_empty(), "nothing is served to it: {got:?}");
        // Another address is served meanwhile (the accept loop was not blocked) and the first two are untouched.
        let mut other = connect_from("127.0.0.2", r.addr).await;
        assert_eq!(fetch(&mut other, "/get").await, Some((200, "ok".into())));
        assert_eq!(fetch(&mut a, "/get").await, Some((200, "ok".into())));
        // A freed slot of the capped address is usable again.
        drop(b);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut again = connect_from("127.0.0.1", r.addr).await;
        assert_eq!(fetch(&mut again, "/get").await, Some((200, "ok".into())));
    }

    #[tokio::test]
    async fn a_freed_slot_is_accepted_again() {
        let r = rig(limits(5000, 20_000, 1)).await;
        for _ in 0..3 {
            let mut s = TcpStream::connect(r.addr).await.unwrap();
            assert_eq!(fetch(&mut s, "/get").await, Some((200, "ok".into())));
            drop(s);
        }
    }

    #[tokio::test]
    async fn an_accept_error_does_not_end_the_loop() {
        let r = rig_with(
            limits(5000, 20_000, 10),
            vec![
                io::ErrorKind::ConnectionAborted,
                io::ErrorKind::ConnectionReset,
                io::ErrorKind::Other,
            ],
        )
        .await;
        let mut s = TcpStream::connect(r.addr).await.unwrap();
        let served = tokio::time::timeout(Duration::from_secs(5), fetch(&mut s, "/get")).await;
        assert_eq!(
            served.expect("served after the errors"),
            Some((200, "ok".into()))
        );
        assert!(!r.done.is_finished(), "the loop is still running");
    }

    #[tokio::test]
    async fn the_peer_address_is_the_sockets_not_a_header() {
        let r = rig(limits(5000, 20_000, 10)).await;
        let mut s = TcpStream::connect(r.addr).await.unwrap();
        let own = s.local_addr().unwrap();
        s.write_all(b"GET /peer HTTP/1.1\r\nHost: t\r\nX-Forwarded-For: 203.0.113.9\r\nForwarded: for=203.0.113.9\r\n\r\n")
            .await
            .unwrap();
        assert_eq!(read_response(&mut s).await, Some((200, own.to_string())));
    }

    #[tokio::test]
    async fn shutdown_drains_in_flight_requests_and_returns_ok() {
        let r = rig(limits(5000, 20_000, 10)).await;
        let mut s = TcpStream::connect(r.addr).await.unwrap();
        s.write_all(b"GET /slow HTTP/1.1\r\nHost: t\r\n\r\n")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        r.trigger.fire();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !r.done.is_finished(),
            "the loop waits for the request in flight"
        );
        assert_eq!(
            read_response(&mut s).await,
            Some((200, "slow-done".into())),
            "the in-flight request completed"
        );
        let ended = tokio::time::timeout(Duration::from_secs(5), r.done)
            .await
            .expect("the loop ended");
        assert!(ended.unwrap().is_ok());
    }

    /// A streamed response of `total` bytes in 64 KiB chunks.
    fn big_body(total: usize) -> axum::body::Body {
        let chunks = total / 65_536;
        axum::body::Body::from_stream(futures_util::stream::iter((0..chunks).map(|_| {
            Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(vec![7u8; 65_536]))
        })))
    }

    /// As `big_body`, but the first chunk goes out at once and the rest after a pause, so a client has its response
    /// head before the flood starts.
    fn big_body_after_head(total: usize) -> axum::body::Body {
        use futures_util::StreamExt;
        let chunks = total / 65_536;
        axum::body::Body::from_stream(futures_util::stream::iter(0..chunks).then(|i| async move {
            if i == 1 {
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(vec![7u8; 65_536]))
        }))
    }

    const BIG: usize = 64 * 1024 * 1024;

    #[tokio::test]
    async fn an_http1_client_that_never_reads_a_large_response_is_closed_after_the_idle_window() {
        let r = rig(limits(500, 1500, 100)).await;
        // Control: a client that reads promptly gets every byte.
        let mut ok = TcpStream::connect(r.addr).await.unwrap();
        ok.write_all(b"GET /big HTTP/1.1\r\nHost: t\r\n\r\n")
            .await
            .unwrap();
        let mut total = 0usize;
        let mut buf = vec![0u8; 1 << 20];
        while total < BIG {
            match ok.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => total += n,
            }
        }
        assert!(
            total >= BIG,
            "a reading client gets the whole body ({total})"
        );
        // A client that stops reading is cut once the write has been stuck for the idle window.
        let mut s = TcpStream::connect(r.addr).await.unwrap();
        s.write_all(b"GET /big HTTP/1.1\r\nHost: t\r\n\r\n")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(3000)).await;
        let mut total = 0usize;
        loop {
            match tokio::time::timeout(Duration::from_secs(5), s.read(&mut buf)).await {
                Ok(Ok(n)) if n > 0 => total += n,
                _ => break,
            }
        }
        assert!(
            total < BIG,
            "the connection was closed before the body finished ({total})"
        );
    }

    #[tokio::test]
    async fn an_h2c_stream_held_open_by_a_client_that_stops_reading_is_closed() {
        let r = rig(limits(500, 1500, 100)).await;
        let mut s = TcpStream::connect(r.addr).await.unwrap();
        // Hand-built h2: the preface, SETTINGS with a 1 GiB stream window, a connection window update and one GET.
        let mut out = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
        out.extend_from_slice(&[0, 0, 6, 4, 0, 0, 0, 0, 0, 0, 4, 0x40, 0, 0, 0]);
        out.extend_from_slice(&[0, 0, 4, 8, 0, 0, 0, 0, 0, 0x3f, 0xff, 0, 0]);
        let mut block = vec![0x82, 0x86, 0x44, 11];
        block.extend_from_slice(b"/big_paused");
        block.extend_from_slice(&[0x41, 1, b't']);
        out.extend_from_slice(&[0, 0, block.len() as u8, 1, 0x5, 0, 0, 0, 1]);
        out.extend_from_slice(&block);
        s.write_all(&out).await.unwrap();
        // Never read while the server floods the socket: the write stalls and the server cuts the connection.
        tokio::time::sleep(Duration::from_millis(3500)).await;
        let mut total = 0usize;
        let mut buf = vec![0u8; 1 << 20];
        loop {
            match tokio::time::timeout(Duration::from_secs(5), s.read(&mut buf)).await {
                Ok(Ok(n)) if n > 0 => total += n,
                Ok(_) => break,
                Err(_) => panic!("never closed"),
            }
        }
        assert!(
            total < BIG,
            "the stalled connection was cut before the body finished ({total})"
        );
    }

    /// The bytes of an h2 client: preface, SETTINGS (default windows), and one GET of `path`.
    fn h2_get(path: &str) -> Vec<u8> {
        let mut out = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
        out.extend_from_slice(&[0, 0, 0, 4, 0, 0, 0, 0, 0]);
        let mut block = vec![0x82, 0x86, 0x44, path.len() as u8];
        block.extend_from_slice(path.as_bytes());
        block.extend_from_slice(&[0x41, 1, b't']);
        out.extend_from_slice(&[0, 0, block.len() as u8, 1, 0x5, 0, 0, 0, 1]);
        out.extend_from_slice(&block);
        out
    }

    /// Drives a raw h2 client for `total`: acknowledges SETTINGS and PING, counts DATA bytes, and (when asked) grants
    /// 16 KiB of window on the connection and stream 1 every `grant_every`. Returns the data bytes and whether the
    /// server closed the connection, with the time that took.
    async fn h2_drive(
        s: &mut TcpStream,
        total: Duration,
        grant_every: Option<Duration>,
    ) -> (usize, bool, Duration) {
        let start = StdInstant::now();
        let mut buf: Vec<u8> = Vec::new();
        let mut data = 0usize;
        let mut chunk = vec![0u8; 1 << 16];
        let mut tick = tokio::time::interval(grant_every.unwrap_or(Duration::from_secs(3600)));
        tick.tick().await;
        let end = tokio::time::sleep(total);
        tokio::pin!(end);
        loop {
            tokio::select! {
                _ = &mut end => return (data, false, start.elapsed()),
                _ = tick.tick(), if grant_every.is_some() => {
                    let upd = [0u8, 0, 4, 8, 0, 0, 0, 0, 0, 0, 0, 0x40, 0, 0, 0, 4, 8, 0, 0, 0, 0, 1, 0, 0, 0x40, 0];
                    if s.write_all(&upd).await.is_err() { return (data, true, start.elapsed()); }
                }
                n = s.read(&mut chunk) => {
                    let n = match n { Ok(n) if n > 0 => n, _ => return (data, true, start.elapsed()) };
                    buf.extend_from_slice(&chunk[..n]);
                    while buf.len() >= 9 {
                        let len = ((buf[0] as usize) << 16) | ((buf[1] as usize) << 8) | buf[2] as usize;
                        if buf.len() < 9 + len { break; }
                        let (ty, flags) = (buf[3], buf[4]);
                        let payload = buf[9..9 + len].to_vec();
                        buf.drain(..9 + len);
                        match ty {
                            0 => data += len,
                            4 if flags & 1 == 0 => { let _ = s.write_all(&[0, 0, 0, 4, 1, 0, 0, 0, 0]).await; }
                            6 if flags & 1 == 0 => {
                                let mut ack = vec![0, 0, 8, 6, 1, 0, 0, 0, 0];
                                ack.extend_from_slice(&payload);
                                let _ = s.write_all(&ack).await;
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    fn h2_limits() -> Limits {
        Limits {
            h2_keepalive_interval: Duration::from_millis(300),
            h2_keepalive_timeout: Duration::from_secs(20),
            ..limits(500, 1500, 1)
        }
    }

    #[tokio::test]
    async fn an_h2_stream_stalled_by_flow_control_is_cut_while_pings_are_answered() {
        let r = rig(h2_limits()).await;
        let mut s = TcpStream::connect(r.addr).await.unwrap();
        s.write_all(&h2_get("/big")).await.unwrap();
        let (data, closed, after) = h2_drive(&mut s, Duration::from_secs(6), None).await;
        assert!(closed, "the connection was cut ({data} data bytes)");
        assert!(data <= 70_000, "only the default window went out ({data})");
        assert!(after < Duration::from_millis(4500), "{after:?}");
        // The connection's slot is free again (the cap is one).
        let mut again = TcpStream::connect(r.addr).await.unwrap();
        let served = tokio::time::timeout(Duration::from_secs(3), fetch(&mut again, "/get")).await;
        assert_eq!(served.expect("slot freed"), Some((200, "ok".into())));
    }

    #[tokio::test]
    async fn an_h2_stream_whose_client_grants_window_slowly_but_steadily_is_not_cut() {
        // The stall window is far wider than the gap between grants, so a loaded host cannot make the gap look like a
        // stall.
        let r = rig(Limits {
            idle_timeout: Duration::from_secs(4),
            ..h2_limits()
        })
        .await;
        let mut s = TcpStream::connect(r.addr).await.unwrap();
        s.write_all(&h2_get("/big")).await.unwrap();
        let (data, closed, _) = h2_drive(
            &mut s,
            Duration::from_secs(6),
            Some(Duration::from_millis(250)),
        )
        .await;
        assert!(!closed, "a progressing reader is kept");
        assert!(data > 200_000, "data kept flowing ({data})");
    }

    #[tokio::test]
    async fn an_h2_connection_with_no_stream_in_flight_closes_at_idle() {
        let r = rig(limits(500, 1500, 100)).await;
        let stream = TcpStream::connect(r.addr).await.unwrap();
        let (_send, conn) = hyper::client::conn::http2::handshake::<
            _,
            _,
            http_body_util::Empty<axum::body::Bytes>,
        >(TokioExecutor::new(), TokioIo::new(stream))
        .await
        .unwrap();
        let start = StdInstant::now();
        let _ = tokio::time::timeout(Duration::from_secs(6), conn)
            .await
            .expect("closed at idle");
        let after = start.elapsed();
        assert!(
            after >= Duration::from_millis(1400) && after < Duration::from_millis(2600),
            "{after:?}"
        );
    }

    #[tokio::test]
    async fn an_h2_stream_in_flight_past_the_idle_window_is_not_idle() {
        let r = rig(limits(300, 500, 100)).await; // /slow takes 800 ms
        let stream = TcpStream::connect(r.addr).await.unwrap();
        let (mut send, conn) = hyper::client::conn::http2::handshake::<
            _,
            _,
            http_body_util::Empty<axum::body::Bytes>,
        >(TokioExecutor::new(), TokioIo::new(stream))
        .await
        .unwrap();
        tokio::spawn(conn);
        let req = hyper::Request::get("http://t/slow")
            .body(http_body_util::Empty::new())
            .unwrap();
        assert_eq!(send.send_request(req).await.unwrap().status(), 200);
    }

    #[tokio::test]
    async fn a_split_h2_preface_is_still_h2() {
        let r = rig(limits(500, 20_000, 100)).await;
        let mut s = TcpStream::connect(r.addr).await.unwrap();
        s.write_all(b"P").await.unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        s.write_all(b"RI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
            .await
            .unwrap();
        s.write_all(&[0, 0, 0, 4, 0, 0, 0, 0, 0]).await.unwrap(); // an empty SETTINGS frame
                                                                  // Past the head deadline: an h2 connection is not answered with an HTTP/1 408.
        let got = closed_after(&mut s, Duration::from_millis(1200)).await;
        assert!(got.is_none(), "the connection stays open");
        let mut buf = [0u8; 512];
        let n = tokio::time::timeout(Duration::from_millis(300), s.read(&mut buf)).await;
        if let Ok(Ok(n)) = n {
            assert!(
                !String::from_utf8_lossy(&buf[..n]).contains("HTTP/1.1"),
                "no HTTP/1 answer on an h2 connection"
            );
        }
    }

    #[tokio::test]
    async fn an_h2c_request_is_served_and_not_idled_out_while_streams_run() {
        let r = rig(limits(500, 20_000, 10)).await;
        let stream = TcpStream::connect(r.addr).await.unwrap();
        let (mut send, conn) = hyper::client::conn::http2::handshake::<
            _,
            _,
            http_body_util::Empty<axum::body::Bytes>,
        >(TokioExecutor::new(), TokioIo::new(stream))
        .await
        .unwrap();
        tokio::spawn(conn);
        // Past the head deadline: an h2 connection has no head to wait for.
        tokio::time::sleep(Duration::from_millis(900)).await;
        let req = hyper::Request::get("http://t/get")
            .body(http_body_util::Empty::new())
            .unwrap();
        let resp = send.send_request(req).await.unwrap();
        assert_eq!(resp.status(), 200);
    }
}
