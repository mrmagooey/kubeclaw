//! Shared HTTP-listener plumbing for the coordinator's admin (:9002) and
//! blob-upload (:9001) axum servers -- NOT the gRPC `ChannelService`
//! (:9000), which gets HTTP2 keepalive instead of a whole-request timeout
//! (see `server/serve.rs`'s `GRPC_HTTP2_KEEPALIVE_INTERVAL` doc
//! comment for why: a request timeout would kill every long-lived channel
//! session).
//!
//! F1 follow-up (att-f1-brief.md, controller design decisions #1/#2).

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Router;
use kubeclaw_broker::shutdown::Shutdown;

use crate::supervise::LoopHealth;

/// `GET /healthz`: no auth. 200 "ok" while no registered background loop has ended unexpectedly; otherwise 503 with a JSON body:
/// the error envelope (`code` `not_healthy`) plus `{"status":"loop_ended","loops":[names]}` (sorted), so the kubelet's liveness probe restarts the pod instead of leaving a dead
/// loop silent. `health` is injected (production: [`LoopHealth::global`]). Merged OUTSIDE each router's timeout/concurrency layers so
/// a saturated upload gate never fails a probe. The gateway listener has its own constant-`ok` `/healthz` and does not use this.
pub fn healthz_router(health: LoopHealth) -> Router {
    Router::new().route(
        "/healthz",
        axum::routing::get(move || {
            let ended = health.ended();
            async move {
                if ended.is_empty() {
                    (StatusCode::OK, "ok".to_string()).into_response()
                } else {
                    // The envelope plus the keys the probes already read. A dead loop does not heal, so no `Retry-After`: the
                    // kubelet restarts the pod.
                    let body = serde_json::json!({
                        "code": "not_healthy",
                        "message": "a background loop of the coordinator has ended",
                        "status": "loop_ended",
                        "loops": ended,
                    });
                    let mut resp =
                        (StatusCode::SERVICE_UNAVAILABLE, axum::Json(body)).into_response();
                    resp.extensions_mut()
                        .insert(crate::admin::envelope::Enveloped);
                    resp
                }
            }
        }),
    )
}

/// The declaration of `GET /healthz` for the OpenAPI document (the probe is not in the admin route table).
pub(crate) fn healthz_doc() -> crate::admin::openapi::RouteDoc {
    crate::admin::openapi::doc(
        "GET",
        "/healthz",
        "Liveness probe: `ok`, or 503 `not_healthy` when a background loop has ended.",
        "probes",
    )
    .probe()
    .ok_text(200, "ok")
    .errors(&["not_healthy"])
}

/// `GET /readyz`: 200 "ok" while the readiness state says the database is reachable (and, once a startup phase was named, the coordinator
/// has started), else 503 `starting: <phase>` during startup or "database unavailable". No auth and no
/// database access in the handler (it reads only the state the checker maintains). Merged outside the layers like [`healthz_router`].
pub fn readyz_router(readiness: crate::readiness::Readiness) -> Router {
    Router::new().route(
        "/readyz",
        axum::routing::get(move || {
            let ready = readiness.is_ready(std::time::Instant::now());
            let phase = readiness.starting_phase();
            let draining = readiness.is_draining();
            async move {
                match (ready, phase) {
                    (_, _) if draining => (StatusCode::SERVICE_UNAVAILABLE, "draining".to_string()),
                    (true, _) => (StatusCode::OK, "ok".to_string()),
                    (false, Some(p)) => (StatusCode::SERVICE_UNAVAILABLE, format!("starting: {p}")),
                    (false, None) => (
                        StatusCode::SERVICE_UNAVAILABLE,
                        "database unavailable".to_string(),
                    ),
                }
            }
        }),
    )
}

/// A whole-request timeout: any handler that hasn't produced a response
/// within `timeout` has its future dropped (cancelling whatever read it
/// was blocked on -- e.g. a stalled upload body) and a synthetic 408 is
/// returned in its place. Shared by the admin and blob routers; wired via
/// `axum::middleware::from_fn_with_state(state.request_timeout, ..)` so
/// the duration is a per-`Router` state parameter (production consts as
/// the default), never an env var or a `cfg(test)` branch.
pub async fn request_timeout_layer(
    State(timeout): State<Duration>,
    req: Request,
    next: Next,
) -> Response {
    match tokio::time::timeout(timeout, next.run(req)).await {
        Ok(resp) => resp,
        Err(_) => (
            StatusCode::REQUEST_TIMEOUT,
            "request did not complete in time",
        )
            .into_response(),
    }
}

/// Adapts an `axum::Router` (a `tower_service::Service<axum::extract::Request>`,
/// i.e. `Service<http::Request<axum::body::Body>>`) into the
/// `tower_service::Service<http::Request<hyper::body::Incoming>>`
/// `hyper_util`'s connection builder expects, by mapping the incoming
/// body type -- the same mapping `axum::serve`'s own accept loop does
/// internally (see its `serve.rs`), just not exposed for reuse.
#[derive(Clone)]
struct RouterService(Router, std::net::SocketAddr);

impl tower_service::Service<axum::http::Request<hyper::body::Incoming>> for RouterService {
    type Response = Response;
    type Error = std::convert::Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Response, std::convert::Infallible>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        tower_service::Service::<Request>::poll_ready(&mut self.0, cx)
    }

    fn call(&mut self, req: axum::http::Request<hyper::body::Incoming>) -> Self::Future {
        let mut req = req.map(axum::body::Body::new);
        // What `axum::serve(.. into_make_service_with_connect_info)` would
        // do: handlers see the TCP peer via `ConnectInfo<SocketAddr>`.
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(self.1));
        Box::pin(tower_service::Service::<Request>::call(&mut self.0, req))
    }
}

/// What `tcp_accept` should do about an `accept()` error, per
/// `classify_accept_error`'s doc comment.
#[derive(Debug, PartialEq, Eq)]
enum AcceptErrorAction {
    /// A connection that came and went before `accept()` could return it
    /// (peer reset, aborted, refused) -- routine on a busy listener, retry
    /// immediately.
    RetryImmediately,
    /// Anything else (the case `axum::serve`'s own doc comment cites hyper
    /// 0.14 citing: `EMFILE`/fd exhaustion) -- log it and back off a
    /// second before retrying, so a burst of these doesn't spin the loop.
    Backoff,
}

/// Mirrors `axum::serve`'s private `is_connection_error` (`axum-0.7.9/src/
/// serve.rs`) exactly: these three `ErrorKind`s are connection-level and
/// routine; everything else gets the backoff treatment.
fn classify_accept_error(e: &std::io::Error) -> AcceptErrorAction {
    if matches!(
        e.kind(),
        std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::ConnectionReset
    ) {
        AcceptErrorAction::RetryImmediately
    } else {
        AcceptErrorAction::Backoff
    }
}

/// Seam for testing the accept loop's error-recovery behavior without
/// needing to provoke a real OS-level `accept()` failure (racy and
/// platform-dependent -- exactly the kind of flaky test to avoid).
/// `tokio::net::TcpListener` is the only production implementation;
/// `#[cfg(test)]`'s `ScriptedThenReal` is the other.
#[async_trait::async_trait]
trait AcceptSource: Send + Sync {
    async fn accept(&self) -> std::io::Result<(tokio::net::TcpStream, std::net::SocketAddr)>;
}

#[async_trait::async_trait]
impl AcceptSource for tokio::net::TcpListener {
    async fn accept(&self) -> std::io::Result<(tokio::net::TcpStream, std::net::SocketAddr)> {
        tokio::net::TcpListener::accept(self).await
    }
}

/// `axum::serve`'s own `tcp_accept`, reimplemented against `AcceptSource`
/// instead of a bare `TcpListener` so it's testable: on `Err`, this NEVER
/// propagates -- it classifies the error, waits if the classification
/// says so, and returns `None` either way, so the caller just tries
/// again. Only `Ok` produces `Some`.
async fn tcp_accept<A: AcceptSource>(
    source: &A,
) -> Option<(tokio::net::TcpStream, std::net::SocketAddr)> {
    match source.accept().await {
        Ok(conn) => Some(conn),
        Err(e) => {
            if classify_accept_error(&e) == AcceptErrorAction::Backoff {
                // From hyper::Server in 0.14 (axum::serve's own `tcp_accept`
                // cites the same source): a big deal, so log loudly, then
                // give the OS a second to free resources (e.g. fds) before
                // trying again -- never return, or the listener goes dark
                // for the rest of the process from one transient hiccup.
                tracing::error!(error = ?e, "accept error on coordinator HTTP listener");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            None
        }
    }
}

/// Serves `router` on `listener`, configuring hyper's HTTP/1
/// `header_read_timeout` directly -- guards against a client that
/// trickles the request line/headers themselves (slowloris), which
/// `request_timeout_layer` above never sees: that timer only starts once
/// hyper has already assembled a complete `Request` to hand to the
/// service. `axum::serve` doesn't expose this knob (its own doc comment:
/// "intentionally simple... use hyper or hyper-util if you need
/// configuration"), so this reimplements axum::serve's own accept loop
/// with the one extra call -- including its accept-error handling
/// (`tcp_accept` above): a transient `accept()` error must never end this
/// loop, or the whole listener goes dark for the rest of the process.
///
/// Graceful shutdown: once `shutdown` fires the loop stops accepting, every
/// open connection is told to finish its in-flight request and close (idle
/// keep-alive connections close at once), and this returns `Ok(())` after the
/// last connection has ended. The caller bounds the drain with
/// `kubeclaw_broker::shutdown::with_deadline`.
pub async fn serve_with_header_timeout(
    listener: tokio::net::TcpListener,
    router: Router,
    header_read_timeout: Duration,
    shutdown: Shutdown,
) -> std::io::Result<()> {
    accept_loop(listener, router, header_read_timeout, shutdown, None).await
}

/// `serve_with_header_timeout`, optionally terminating TLS first. With
/// `tls: Some(..)` every accepted connection must complete a TLS handshake
/// (bounded by `header_read_timeout`) before hyper sees a byte; a plaintext
/// client fails the handshake and is dropped. `ConnectInfo<SocketAddr>` is
/// injected on both paths (the TCP peer, not the TLS layer).
pub async fn serve_maybe_tls(
    listener: tokio::net::TcpListener,
    router: Router,
    header_read_timeout: Duration,
    shutdown: Shutdown,
    tls: Option<tokio_rustls::TlsAcceptor>,
) -> std::io::Result<()> {
    accept_loop(listener, router, header_read_timeout, shutdown, tls).await
}

/// Listener TLS material (`KUBECLAW_LISTENER_TLS_CERT_FILE` / `_KEY_FILE`),
/// loaded once at startup and shared by the gRPC (tonic) and HTTP (axum)
/// listeners so all of them present the same identity.
#[derive(Clone)]
pub struct ListenerTls {
    pub acceptor: tokio_rustls::TlsAcceptor,
    pub grpc: tonic::transport::ServerTlsConfig,
}

impl ListenerTls {
    /// Reads and validates the PEM files. Any problem (unreadable file, no
    /// certificate, no key, key not matching the certificate) is an error so
    /// the coordinator refuses to start rather than silently serving plaintext.
    pub fn load(cert_file: &std::path::Path, key_file: &std::path::Path) -> anyhow::Result<Self> {
        use anyhow::Context;
        use rustls::pki_types::pem::PemObject;
        let cert_pem = std::fs::read(cert_file).with_context(|| {
            format!(
                "reading KUBECLAW_LISTENER_TLS_CERT_FILE {}",
                cert_file.display()
            )
        })?;
        let key_pem = std::fs::read(key_file).with_context(|| {
            format!(
                "reading KUBECLAW_LISTENER_TLS_KEY_FILE {}",
                key_file.display()
            )
        })?;
        let certs = rustls::pki_types::CertificateDer::pem_slice_iter(&cert_pem)
            .collect::<Result<Vec<_>, _>>()
            .context("parsing KUBECLAW_LISTENER_TLS_CERT_FILE as PEM certificates")?;
        anyhow::ensure!(
            !certs.is_empty(),
            "KUBECLAW_LISTENER_TLS_CERT_FILE contains no certificate"
        );
        let key = rustls::pki_types::PrivateKeyDer::from_pem_slice(&key_pem)
            .context("parsing KUBECLAW_LISTENER_TLS_KEY_FILE as a PEM private key")?;
        // Explicit ring provider: never the ambiguous process-default lookup
        // (see tests/rustls_crypto_provider_unification.rs).
        let mut cfg = rustls::ServerConfig::builder_with_provider(std::sync::Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .context("selecting TLS protocol versions")?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("KUBECLAW_LISTENER_TLS_CERT_FILE / _KEY_FILE do not form a valid identity")?;
        cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Ok(Self {
            acceptor: tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(cfg)),
            grpc: tonic::transport::ServerTlsConfig::new()
                .identity(tonic::transport::Identity::from_pem(cert_pem, key_pem)),
        })
    }
}

/// Serves one connection (plaintext or already-TLS) until it ends or shutdown fires.
async fn serve_conn<I>(
    io: I,
    router: Router,
    remote_addr: std::net::SocketAddr,
    header_read_timeout: Duration,
    conn_shutdown: Shutdown,
) where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let io = hyper_util::rt::TokioIo::new(io);
    let hyper_service =
        hyper_util::service::TowerToHyperService::new(RouterService(router, remote_addr));
    let mut builder =
        hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new());
    builder
        .http1()
        .timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(header_read_timeout);
    // A connection-level error here (client disconnected mid
    // request, reset, etc.) isn't worth logging per-connection --
    // axum::serve's own accept loop makes the same call.
    let conn = builder.serve_connection_with_upgrades(io, hyper_service);
    tokio::pin!(conn);
    tokio::select! {
        _ = conn.as_mut() => {}
        _ = conn_shutdown.wait() => {
            conn.as_mut().graceful_shutdown();
            let _ = conn.await;
        }
    }
}

async fn accept_loop<A: AcceptSource>(
    source: A,
    router: Router,
    header_read_timeout: Duration,
    shutdown: Shutdown,
    tls: Option<tokio_rustls::TlsAcceptor>,
) -> std::io::Result<()> {
    // Every connection task holds a clone of `drained_tx`; `drained_rx.recv()`
    // returns once the last one is dropped, i.e. the drain is complete.
    let (drained_tx, mut drained_rx) = tokio::sync::mpsc::channel::<()>(1);
    loop {
        let accepted = tokio::select! {
            biased;
            _ = shutdown.clone().wait() => break,
            conn = tcp_accept(&source) => conn,
        };
        let Some((stream, remote_addr)) = accepted else {
            continue;
        };
        let router = router.clone();
        let conn_shutdown = shutdown.clone();
        let drain_guard = drained_tx.clone();
        let tls = tls.clone();
        tokio::spawn(async move {
            let _drain_guard = drain_guard;
            match tls {
                None => {
                    serve_conn(
                        stream,
                        router,
                        remote_addr,
                        header_read_timeout,
                        conn_shutdown,
                    )
                    .await
                }
                Some(acceptor) => {
                    // A plaintext or stalled client fails/times out here and is dropped.
                    match tokio::time::timeout(header_read_timeout, acceptor.accept(stream)).await {
                        Ok(Ok(tls_stream)) => {
                            serve_conn(
                                tls_stream,
                                router,
                                remote_addr,
                                header_read_timeout,
                                conn_shutdown,
                            )
                            .await
                        }
                        Ok(Err(e)) => {
                            tracing::debug!(%remote_addr, error = %e, "TLS handshake failed on coordinator HTTP listener")
                        }
                        Err(_) => {
                            tracing::debug!(%remote_addr, "TLS handshake timed out on coordinator HTTP listener")
                        }
                    }
                }
            }
        });
    }
    // Close the listening socket now (not at function exit): new connections
    // are refused while the in-flight ones drain.
    drop(source);
    drop(drained_tx);
    let _ = drained_rx.recv().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn healthz(health: LoopHealth) -> (u16, String) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = healthz_router(health);
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let r = reqwest::get(format!("http://{addr}/healthz"))
            .await
            .unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    }

    #[tokio::test]
    async fn healthz_is_200_ok_when_no_loop_ended() {
        assert_eq!(
            healthz(LoopHealth::fixed(vec![])).await,
            (200, "ok".to_string())
        );
    }

    #[tokio::test]
    async fn healthz_is_503_with_the_sorted_loop_names_when_a_loop_ended() {
        let (status, body) = healthz(LoopHealth::fixed(vec!["scheduler", "retention"])).await;
        assert_eq!(status, 503);
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"code": "not_healthy", "message": "a background loop of the coordinator has ended", "status": "loop_ended", "loops": ["retention", "scheduler"]})
        );
    }

    #[test]
    fn connection_level_errors_retry_immediately() {
        assert_eq!(
            classify_accept_error(&std::io::Error::from(std::io::ErrorKind::ConnectionRefused)),
            AcceptErrorAction::RetryImmediately
        );
        assert_eq!(
            classify_accept_error(&std::io::Error::from(std::io::ErrorKind::ConnectionAborted)),
            AcceptErrorAction::RetryImmediately
        );
        assert_eq!(
            classify_accept_error(&std::io::Error::from(std::io::ErrorKind::ConnectionReset)),
            AcceptErrorAction::RetryImmediately
        );
    }

    #[test]
    fn every_other_error_backs_off() {
        // Positive control above already proves the three connection-level
        // kinds retry immediately; this proves the default isn't also
        // "retry immediately" for something that looks nothing like one --
        // including the EMFILE-shaped case axum::serve's own comment cites
        // (`ErrorKind::Other` is the closest stable `std::io::ErrorKind`
        // has to it).
        assert_eq!(
            classify_accept_error(&std::io::Error::from(std::io::ErrorKind::Other)),
            AcceptErrorAction::Backoff
        );
        assert_eq!(
            classify_accept_error(&std::io::Error::other("EMFILE")),
            AcceptErrorAction::Backoff
        );
        assert_eq!(
            classify_accept_error(&std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
            AcceptErrorAction::Backoff
        );
    }

    /// An `AcceptSource` that hands out a scripted sequence of `accept()`
    /// errors before falling back to a real bound listener -- lets the
    /// integration test below drive `accept_loop` through BOTH error
    /// branches deterministically, without provoking a real OS-level
    /// `accept()` failure (racy, platform-dependent, and exactly the kind
    /// of flaky test this is meant to avoid).
    struct ScriptedThenReal {
        scripted: tokio::sync::Mutex<std::collections::VecDeque<std::io::ErrorKind>>,
        real: tokio::net::TcpListener,
    }

    #[async_trait::async_trait]
    impl AcceptSource for ScriptedThenReal {
        async fn accept(&self) -> std::io::Result<(tokio::net::TcpStream, std::net::SocketAddr)> {
            let next = self.scripted.lock().await.pop_front();
            match next {
                Some(kind) => Err(std::io::Error::from(kind)),
                None => AcceptSource::accept(&self.real).await,
            }
        }
    }

    /// Integration-shaped: drives the real `accept_loop` (not just the
    /// pure classifier) through one connection-level error (immediate
    /// retry) and one "other" error (1s backoff, hence this test's own
    /// generous bound) before a real client connects -- and asserts the
    /// server is still up and answers it. Proves the Critical finding's
    /// fix: neither error ends the loop.
    #[tokio::test]
    async fn the_accept_loop_keeps_serving_after_a_connection_error_and_an_other_error() {
        let real = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral loopback listener");
        let addr = real.local_addr().expect("bound listener has a local addr");
        let source = ScriptedThenReal {
            scripted: tokio::sync::Mutex::new(std::collections::VecDeque::from([
                std::io::ErrorKind::ConnectionReset,
                std::io::ErrorKind::Other,
            ])),
            real,
        };
        let router = Router::new().route("/ping", axum::routing::get(|| async { "pong" }));
        let (_trigger, shutdown) = Shutdown::channel();
        tokio::spawn(async move {
            let _ = accept_loop(source, router, Duration::from_secs(30), shutdown, None).await;
        });

        let resp = tokio::time::timeout(
            Duration::from_secs(10),
            reqwest::Client::new()
                .get(format!("http://{addr}/ping"))
                .send(),
        )
        .await
        .expect("server did not answer within the bound -- looks like the loop died")
        .expect("send request");
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert_eq!(resp.text().await.expect("body"), "pong");
    }

    /// Graceful shutdown: after the signal the loop stops accepting (a new
    /// connection is refused), an in-flight slow request still completes with
    /// its full body, and only then does `serve_with_header_timeout` return.
    #[tokio::test]
    async fn shutdown_stops_accepting_and_drains_the_in_flight_request() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let started = std::sync::Arc::new(tokio::sync::Notify::new());
        let s2 = started.clone();
        let router = Router::new().route(
            "/slow",
            axum::routing::get(move || {
                let s2 = s2.clone();
                async move {
                    s2.notify_one();
                    tokio::time::sleep(Duration::from_millis(600)).await;
                    "finished"
                }
            }),
        );
        let (trigger, shutdown) = Shutdown::channel();
        let server = tokio::spawn(serve_with_header_timeout(
            listener,
            router,
            Duration::from_secs(30),
            shutdown,
        ));
        let client = reqwest::Client::new();
        let url = format!("http://{addr}/slow");
        let inflight = tokio::spawn({
            let client = client.clone();
            async move { client.get(url).send().await?.text().await }
        });
        started.notified().await;
        trigger.fire();
        // Stopped accepting: the listener is dropped once the loop exits.
        let mut refused = false;
        for _ in 0..50 {
            if tokio::net::TcpStream::connect(addr).await.is_err() {
                refused = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(refused, "listener must stop accepting after shutdown");
        assert!(
            !server.is_finished(),
            "must not return while a request is in flight"
        );
        assert_eq!(inflight.await.unwrap().unwrap(), "finished");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("serve returns once drained")
            .unwrap()
            .unwrap();
    }
}
