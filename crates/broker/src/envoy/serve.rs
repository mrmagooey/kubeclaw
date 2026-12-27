//! The broker's Envoy-mode listeners (spec 5.9): ext_authz, access-log and `grpc.health.v1` on loopback, the control
//! router on loopback, and a health-only listener. The Rust plane's 8443 is NOT bound; Envoy owns it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use axum::routing::get;
use axum::Router;
use tonic::{Request, Response, Status, Streaming};

use super::api::envoy::service::accesslog::v3::{
    access_log_service_server::{AccessLogService, AccessLogServiceServer},
    StreamAccessLogsMessage, StreamAccessLogsResponse,
};
use super::api::envoy::service::auth::v3::authorization_server::AuthorizationServer;
use super::authz::AuthzService;
use super::config::EnvoyBinds;
use super::{als::AlsService, slots::SlotBook};
use crate::catalog::CatalogEntry;
use crate::proxy::{build_control_router, AppState};
use crate::shutdown::Shutdown;

pub use super::roots::write_roots;

/// A slot Envoy never logs frees its cap after three access-log flush intervals (spec 5.6).
pub const SLOT_TTL: Duration = Duration::from_secs(6);
/// How often expired slots are swept.
pub const EXPIRY_TICK: Duration = Duration::from_secs(1);
/// After shutdown fires, how long the gRPC server waits for Envoy's long-lived streams before it stops serving.
pub const GRPC_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// The gRPC service names reported SERVING (besides the empty overall name).
pub const AUTHZ_SERVICE: &str = "envoy.service.auth.v3.Authorization";
pub const ALS_SERVICE: &str = "envoy.service.accesslog.v3.AccessLogService";

/// Delegates the access-log service to the shared instance (the expiry sweeper holds the other `Arc`).
struct SharedAls(Arc<AlsService>);

#[tonic::async_trait]
impl AccessLogService for SharedAls {
    async fn stream_access_logs(
        &self,
        request: Request<Streaming<StreamAccessLogsMessage>>,
    ) -> Result<Response<StreamAccessLogsResponse>, Status> {
        self.0.stream_access_logs(request).await
    }
}

/// One WARN line per catalog entry whose credential position needs the request body: the Envoy plane denies it
/// (`unsupported_position`, spec 5.4). It never aborts startup.
pub fn body_position_warnings(entries: &[CatalogEntry]) -> Vec<String> {
    entries
        .iter()
        .filter(|e| crate::decision::stamp::needs_body(&e.position))
        .map(|e| {
            format!(
                "kubeclaw-broker: WARN entry '{}' uses a body credential position, denied on the Envoy data plane (unsupported_position)",
                e.id
            )
        })
        .collect()
}

/// Prints [`body_position_warnings`] to stderr.
pub fn warn_body_positions(entries: &[CatalogEntry]) {
    for line in body_position_warnings(entries) {
        eprintln!("{line}");
    }
}

/// The health-only listener's router: `GET /healthz` and nothing else. It answers 200 `ok` once `ready` is set (the
/// gRPC listener accepts and reports SERVING) and 503 `not ready` before, so the pod is not Ready while Envoy's
/// ext_authz cluster would still fail its health check.
pub fn health_router(ready: Arc<AtomicBool>) -> Router {
    Router::new().route(
        "/healthz",
        get(move || {
            let ready = ready.clone();
            async move {
                if ready.load(Ordering::Acquire) {
                    (StatusCode::OK, "ok")
                } else {
                    (StatusCode::SERVICE_UNAVAILABLE, "not ready")
                }
            }
        }),
    )
}

async fn bind(name: &str, addr: std::net::SocketAddr) -> anyhow::Result<tokio::net::TcpListener> {
    tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| anyhow::anyhow!("binding the {name} listener on {addr}: {e}"))
}

/// Serves gRPC from the already-bound `listener` until `shutdown`, then gives open streams [`GRPC_SHUTDOWN_GRACE`].
/// Sets `ready` once every service reports SERVING; the listener is bound, so a check made at once is queued, not
/// refused.
async fn serve_grpc(
    state: Arc<AppState>,
    listener: tokio::net::TcpListener,
    shutdown: Shutdown,
    ready: Arc<AtomicBool>,
) -> anyhow::Result<()> {
    let addr = listener.local_addr()?;
    let incoming = tonic::transport::server::TcpIncoming::from_listener(listener, true, None)
        .map_err(|e| anyhow::anyhow!("the gRPC listener on {addr}: {e}"))?;
    let book = Arc::new(SlotBook::new(Instant::now, SLOT_TTL));
    let als = Arc::new(AlsService::new(state.clone(), book.clone()));
    let expiry = als.spawn_expiry(EXPIRY_TICK);
    let (mut reporter, health) = tonic_health::server::health_reporter();
    for name in [AUTHZ_SERVICE, ALS_SERVICE] {
        reporter
            .set_service_status(name, tonic_health::ServingStatus::Serving)
            .await;
    }
    let server = tonic::transport::Server::builder()
        .add_service(health)
        .add_service(AuthorizationServer::new(AuthzService::new(state, book)))
        .add_service(AccessLogServiceServer::new(SharedAls(als)))
        .serve_with_incoming_shutdown(incoming, shutdown.clone().wait());
    ready.store(true, Ordering::Release);
    let grace = async {
        shutdown.wait().await;
        tokio::time::sleep(GRPC_SHUTDOWN_GRACE).await;
    };
    let res = tokio::select! {
        r = server => r.map_err(|e| anyhow::anyhow!("the gRPC listener on {addr}: {e}")),
        _ = grace => Ok(()),
    };
    expiry.abort();
    res
}

pub async fn serve_http(
    listener: tokio::net::TcpListener,
    router: Router,
    shutdown: Shutdown,
) -> anyhow::Result<()> {
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown.wait())
        .await
        .map_err(Into::into)
}

/// Serves the Envoy data plane's broker side until `shutdown`: gRPC (ext_authz, access log, health) on `binds.authz`,
/// the control router on `binds.router`, `GET /healthz` on `binds.health`. Binds every listener first, so a clash is a
/// startup error. Any listener ending with an error ends the others.
pub async fn run(
    state: Arc<AppState>,
    shutdown: Shutdown,
    binds: EnvoyBinds,
) -> anyhow::Result<()> {
    let router = bind("control router", binds.router).await?;
    let health = bind("health", binds.health).await?;
    let authz = bind("authz", binds.authz).await?;
    let ready = Arc::new(AtomicBool::new(false));
    println!(
        "kubeclaw-broker: envoy data plane; authz on {}, router on {}, health on {}",
        binds.authz, binds.router, binds.health
    );
    let control = build_control_router(state.clone());
    tokio::try_join!(
        serve_grpc(state, authz, shutdown.clone(), ready.clone()),
        serve_http(router, control, shutdown.clone()),
        serve_http(health, health_router(ready), shutdown),
    )
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt;

    async fn healthz(ready: bool) -> (StatusCode, String) {
        let flag = Arc::new(AtomicBool::new(false));
        let app = health_router(flag.clone());
        flag.store(ready, Ordering::Release);
        let req = axum::http::Request::get("/healthz")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn healthz_is_503_until_the_ready_flag_is_set() {
        assert_eq!(
            healthz(false).await,
            (StatusCode::SERVICE_UNAVAILABLE, "not ready".into())
        );
        assert_eq!(healthz(true).await, (StatusCode::OK, "ok".into()));
    }

    fn entries() -> Vec<CatalogEntry> {
        let cred = serde_json::json!({"kind": "Secret", "name": "s", "key": "k"});
        let mk = |id: &str, position: serde_json::Value| {
            serde_json::json!({
                "id": id, "host": "api.test", "port": 443, "position": position,
                "base_url_envs": {}, "credential_ref": cred,
            })
        };
        let catalog = crate::catalog::Catalog::from_json(&serde_json::json!({"entries": [
            mk("by-body", serde_json::json!({"type": "body", "field": "token"})),
            mk("by-basic", serde_json::json!({"type": "basic", "username_field": "u"})),
            mk("by-header", serde_json::json!("header")),
        ]}))
        .unwrap();
        catalog.entries
    }

    #[test]
    fn one_warn_per_body_position_entry_and_not_for_a_header_entry() {
        let lines = body_position_warnings(&entries());
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(
            lines[0],
            "kubeclaw-broker: WARN entry 'by-body' uses a body credential position, denied on the Envoy data plane (unsupported_position)"
        );
        assert!(lines[1].contains("'by-basic'"), "{}", lines[1]);
        assert!(lines.iter().all(|l| !l.contains("by-header")));
    }
}
