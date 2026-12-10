//! The health-only listener (HA-D26). The blob port is the probe port: while the coordinator migrates and builds its wiring, a
//! listener bound to `blob_bind` answers `/healthz` (the loop registry, so a loop that ended still turns it 503) and `/readyz`
//! (503 `starting: <phase>`) and 503s everything else. `serve_blob` then hands the SAME listener over to the real blob router
//! ([`EarlyHealth::handoff`]), so the port never closes and a probe never sees a gap.
//!
//! A bind failure is not an error here: [`EarlyHealth::bind`] logs and returns `None`, and `serve_blob` binds (and fails) exactly as it
//! did before this listener existed.

use std::net::SocketAddr;
use std::sync::{Arc, RwLock};

use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Router;
use kubeclaw_broker::shutdown::Shutdown;
use tokio::task::JoinHandle;

use super::serve::HEADER_READ_TIMEOUT;
use crate::readiness::Readiness;
use crate::CoordinatorConfig;

/// The bound health-only listener and its serving task.
pub struct EarlyHealth {
    addr: SocketAddr,
    current: Arc<RwLock<Router>>,
    task: JoinHandle<()>,
}

/// What every path but `/healthz` and `/readyz` answers until the handoff.
fn starting_fallback() -> Router {
    Router::new()
        .fallback(|| async { (StatusCode::SERVICE_UNAVAILABLE, "starting").into_response() })
}

/// The router served before the handoff: health, readiness, and 503 `starting` for the rest.
fn early_router(readiness: Readiness) -> Router {
    crate::net::healthz_router(crate::supervise::LoopHealth::global())
        .merge(crate::net::readyz_router(readiness))
        .merge(starting_fallback())
}

impl EarlyHealth {
    /// Binds `config.blob_bind` and serves the early router through `tls` when set. `None` (with a WARN) when the bind fails.
    pub async fn bind(
        config: &CoordinatorConfig,
        tls: Option<tokio_rustls::TlsAcceptor>,
        readiness: Readiness,
        shutdown: Shutdown,
    ) -> Option<EarlyHealth> {
        Self::bind_addr(config.blob_bind, tls, readiness, shutdown).await
    }

    /// [`bind`](Self::bind) on an explicit address (the unit tests bind a free port).
    async fn bind_addr(
        bind: SocketAddr,
        tls: Option<tokio_rustls::TlsAcceptor>,
        readiness: Readiness,
        shutdown: Shutdown,
    ) -> Option<EarlyHealth> {
        let listener = match tokio::net::TcpListener::bind(bind).await {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!(%bind, error = %e, "the early health listener could not bind; the blob listener binds later as before");
                return None;
            }
        };
        let addr = listener.local_addr().ok()?;
        let current = Arc::new(RwLock::new(early_router(readiness)));
        let swappable = {
            let current = current.clone();
            Router::new().fallback(move |req: Request| {
                let mut inner = current.read().unwrap_or_else(|e| e.into_inner()).clone();
                async move {
                    match tower_service::Service::<Request>::call(&mut inner, req).await {
                        Ok(resp) => resp,
                        Err(never) => match never {},
                    }
                }
            })
        };
        tracing::info!(%addr, "early health listener serving /healthz and /readyz");
        let task = tokio::spawn(async move {
            if let Err(e) =
                crate::net::serve_maybe_tls(listener, swappable, HEADER_READ_TIMEOUT, shutdown, tls)
                    .await
            {
                tracing::error!(error = %e, "blob upload server exited");
            }
        });
        Some(EarlyHealth {
            addr,
            current,
            task,
        })
    }

    /// The bound address (the real blob address: the same listener serves it from the handoff on).
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Swaps the served router to `app` and returns the serving task: the listener never closes, so there is no gap.
    pub fn handoff(self, app: Router) -> JoinHandle<()> {
        *self.current.write().unwrap_or_else(|e| e.into_inner()) = app;
        self.task
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn addr_of(bind: &str) -> SocketAddr {
        bind.parse().unwrap()
    }

    async fn get(client: &reqwest::Client, addr: SocketAddr, path: &str) -> (u16, String) {
        let r = client
            .get(format!("http://{addr}{path}"))
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    }

    #[tokio::test]
    async fn the_early_router_answers_healthz_200_readyz_503_and_404s_nothing_else_with_503_starting(
    ) {
        let readiness = Readiness::new(Duration::from_secs(3));
        readiness.set_phase("migrating");
        let (_t, shutdown) = Shutdown::channel();
        let early = EarlyHealth::bind_addr(addr_of("127.0.0.1:0"), None, readiness, shutdown)
            .await
            .expect("binds");
        let client = reqwest::Client::new();
        assert_eq!(
            get(&client, early.addr(), "/healthz").await,
            (200, "ok".into())
        );
        assert_eq!(
            get(&client, early.addr(), "/readyz").await,
            (503, "starting: migrating".into())
        );
        assert_eq!(
            get(&client, early.addr(), "/v1/anything").await,
            (503, "starting".into())
        );
    }

    #[tokio::test]
    async fn handoff_serves_the_new_router_on_the_same_address() {
        let readiness = Readiness::new(Duration::from_secs(3));
        let (_t, shutdown) = Shutdown::channel();
        let early = EarlyHealth::bind_addr(addr_of("127.0.0.1:0"), None, readiness, shutdown)
            .await
            .expect("binds");
        let addr = early.addr();
        // One client, one keep-alive connection across the swap.
        let client = reqwest::Client::builder()
            .pool_max_idle_per_host(1)
            .build()
            .unwrap();
        assert_eq!(get(&client, addr, "/x").await.0, 503);
        let app = Router::new().route("/x", axum::routing::get(|| async { "new" }));
        let task = early.handoff(app);
        assert!(!task.is_finished(), "the serving task keeps running");
        assert_eq!(get(&client, addr, "/x").await, (200, "new".into()));
        let fresh = reqwest::Client::new();
        assert_eq!(get(&fresh, addr, "/x").await, (200, "new".into()));
    }

    #[tokio::test]
    async fn a_failed_bind_returns_none_and_does_not_panic() {
        let taken = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bind = taken.local_addr().unwrap().to_string();
        let (_t, shutdown) = Shutdown::channel();
        let early = EarlyHealth::bind_addr(
            addr_of(&bind),
            None,
            Readiness::new(Duration::from_secs(3)),
            shutdown,
        )
        .await;
        assert!(early.is_none());
    }
}
