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

/// Serves `router` on `listener`, configuring hyper's HTTP/1
/// `header_read_timeout` directly -- guards against a client that
/// trickles the request line/headers themselves (slowloris), which
/// `request_timeout_layer` above never sees: that timer only starts once
/// hyper has already assembled a complete `Request` to hand to the
/// service. `axum::serve` doesn't expose this knob (its own doc comment:
/// "intentionally simple... use hyper or hyper-util if you need
/// configuration"), so this reimplements axum::serve's own accept loop
/// with the one extra call.
pub async fn serve_with_header_timeout(
    listener: tokio::net::TcpListener,
    router: Router,
    header_read_timeout: Duration,
) -> std::io::Result<()> {
    loop {
        let (stream, _remote_addr) = listener.accept().await?;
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
