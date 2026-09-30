//! Shared HTTP-listener plumbing for the coordinator's admin (:9002) and
//! blob-upload (:9001) axum servers -- NOT the gRPC `ChannelService`
//! (:9000), which gets HTTP2 keepalive instead of a whole-request timeout
//! (see `kubeclaw-coordinator.rs`'s `GRPC_HTTP2_KEEPALIVE_INTERVAL` doc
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
struct RouterService(Router);

impl tower_service::Service<axum::http::Request<hyper::body::Incoming>> for RouterService {
    type Response = Response;
    type Error = std::convert::Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Response, std::convert::Infallible>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        tower_service::Service::<Request>::poll_ready(&mut self.0, cx)
    }

    fn call(&mut self, req: axum::http::Request<hyper::body::Incoming>) -> Self::Future {
        let req = req.map(axum::body::Body::new);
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
pub async fn serve_with_header_timeout(
    listener: tokio::net::TcpListener,
    router: Router,
    header_read_timeout: Duration,
) -> std::io::Result<()> {
    accept_loop(listener, router, header_read_timeout).await
}

async fn accept_loop<A: AcceptSource>(
    source: A,
    router: Router,
    header_read_timeout: Duration,
) -> std::io::Result<()> {
    loop {
        let Some((stream, _remote_addr)) = tcp_accept(&source).await else {
            continue;
        };
        let io = hyper_util::rt::TokioIo::new(stream);
        let router = router.clone();
        tokio::spawn(async move {
            let hyper_service =
                hyper_util::service::TowerToHyperService::new(RouterService(router));
            let mut builder =
                hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new());
            builder
                .http1()
                .timer(hyper_util::rt::TokioTimer::new())
                .header_read_timeout(header_read_timeout);
            // A connection-level error here (client disconnected mid
            // request, reset, etc.) isn't worth logging per-connection --
            // axum::serve's own accept loop makes the same call.
            let _ = builder
                .serve_connection_with_upgrades(io, hyper_service)
                .await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        tokio::spawn(async move {
            let _ = accept_loop(source, router, Duration::from_secs(30)).await;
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
}
