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
use kubeclaw_broker::shutdown::{Shutdown, Trigger};
use tokio::task::JoinHandle;

use super::serve::HEADER_READ_TIMEOUT;
use crate::readiness::Readiness;
use crate::CoordinatorConfig;

/// The bound health-only listener and its serving task.
pub struct EarlyHealth {
    addr: SocketAddr,
    current: Arc<RwLock<Router>>,
    /// The serving task; `None` once handed off. Dropping an `EarlyHealth` that was never handed off aborts it, so a startup error
    /// leaves no detached listener on the probe port.
    task: Option<JoinHandle<()>>,
    /// What the listener stops on. Before the handoff the forwarder fires it with the process signal (a signal during startup closes
    /// the listener); [`EarlyHealth::handoff`] re-points the forwarder at the derived `stop`, so the listener serves through the drain
    /// (HA-D22). Held here and by the forwarder, so the channel never reads as "trigger dropped".
    local: Arc<Trigger>,
    forward: Option<JoinHandle<()>>,
}

impl Drop for EarlyHealth {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        if let Some(forward) = self.forward.take() {
            forward.abort();
        }
    }
}

/// Fires `local` once `from` has fired.
fn forward_shutdown(from: Shutdown, local: Arc<Trigger>) -> JoinHandle<()> {
    tokio::spawn(async move {
        from.wait().await;
        local.fire();
    })
}

/// What every path but `/healthz` and `/readyz` answers until the handoff.
fn starting_fallback() -> Router {
    Router::new()
        .fallback(|| async { (StatusCode::SERVICE_UNAVAILABLE, "starting").into_response() })
}

/// The router served before the handoff: health, readiness, and 503 `starting` for the rest.
fn early_router(readiness: Readiness, health: crate::supervise::LoopHealth) -> Router {
    crate::net::healthz_router(health)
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
        Self::bind_addr(
            config.blob_bind,
            tls,
            readiness,
            crate::supervise::LoopHealth::global(),
            shutdown,
        )
        .await
    }

    /// [`bind`](Self::bind) on an explicit address (the unit tests bind a free port).
    async fn bind_addr(
        bind: SocketAddr,
        tls: Option<tokio_rustls::TlsAcceptor>,
        readiness: Readiness,
        health: crate::supervise::LoopHealth,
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
        let (local_trigger, local) = Shutdown::channel();
        let local_trigger = Arc::new(local_trigger);
        let forward = forward_shutdown(shutdown, local_trigger.clone());
        let current = Arc::new(RwLock::new(early_router(readiness, health)));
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
                crate::net::serve_maybe_tls(listener, swappable, HEADER_READ_TIMEOUT, local, tls)
                    .await
            {
                tracing::error!(error = %e, "blob upload server exited");
            }
        });
        Some(EarlyHealth {
            addr,
            current,
            task: Some(task),
            local: local_trigger,
            forward: Some(forward),
        })
    }

    /// The bound address (the real blob address: the same listener serves it from the handoff on).
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Swaps the served router to `app` and returns the serving task: the listener never closes, so there is no gap. From here on the
    /// listener closes with `stop` (the derived signal that fires after the drain), not with the process signal.
    pub fn handoff(mut self, app: Router, stop: Shutdown) -> JoinHandle<()> {
        *self.current.write().unwrap_or_else(|e| e.into_inner()) = app;
        if let Some(old) = self.forward.take() {
            old.abort();
        }
        // The old forwarder may have fired already (a signal between bind and handoff): then the listener is closing, as before. That
        // pre-handoff window (a signal between the release gate and `start_blob`) closes the early listener at once, so `/readyz` is
        // unreachable for the rest of that short startup and its exit; accepted (HA R11 T4/T5, parked).
        drop(forward_shutdown(stop, self.local.clone())); // detached: ends when `stop` fires
        self.task
            .take()
            .expect("the serving task is present until the handoff")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervise::LoopHealth;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn addr_of(bind: &str) -> SocketAddr {
        bind.parse().unwrap()
    }

    /// The tests pass their own loop set: the process-global one is shared with every other lib test.
    async fn bind_free(readiness: Readiness, health: LoopHealth) -> EarlyHealth {
        let (t, shutdown) = Shutdown::channel();
        std::mem::forget(t); // keeps the signal from firing for the life of the test process
        EarlyHealth::bind_addr(addr_of("127.0.0.1:0"), None, readiness, health, shutdown)
            .await
            .expect("binds")
    }

    async fn get(client: &reqwest::Client, addr: SocketAddr, path: &str) -> (u16, String) {
        let r = client
            .get(format!("http://{addr}{path}"))
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    }

    /// One HTTP/1.1 request on an open connection; returns (status, body). Reads exactly one `Content-Length` response.
    async fn raw_get(conn: &mut tokio::net::TcpStream, path: &str) -> (u16, String) {
        conn.write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            let n = conn.read(&mut chunk).await.unwrap();
            assert!(n > 0, "the connection closed before a full response");
            buf.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&buf).to_string();
            if let Some((head, body)) = text.split_once("\r\n\r\n") {
                let len: usize = head
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse().unwrap())
                    })
                    .expect("a content-length");
                if body.len() >= len {
                    let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
                    return (status, body.to_string());
                }
            }
        }
    }

    #[tokio::test]
    async fn the_early_router_answers_healthz_200_readyz_503_and_503_starting_to_every_other_path()
    {
        let readiness = Readiness::new(Duration::from_secs(3));
        readiness.set_phase("migrating");
        let early = bind_free(readiness, LoopHealth::fixed(vec![])).await;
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
    async fn a_loop_that_ended_during_migrations_turns_healthz_503() {
        let early = bind_free(
            Readiness::new(Duration::from_secs(3)),
            LoopHealth::fixed(vec!["x"]),
        )
        .await;
        let (status, body) = get(&reqwest::Client::new(), early.addr(), "/healthz").await;
        assert_eq!(status, 503);
        assert!(
            body.contains("loop_ended") && body.contains("\"x\""),
            "{body}"
        );
    }

    #[tokio::test]
    async fn handoff_serves_the_new_router_on_the_same_connection_and_address() {
        let early = bind_free(
            Readiness::new(Duration::from_secs(3)),
            LoopHealth::fixed(vec![]),
        )
        .await;
        let addr = early.addr();
        // Two requests on ONE keep-alive connection, with the swap between them: no reconnect, so no gap.
        let mut conn = tokio::net::TcpStream::connect(addr).await.unwrap();
        assert_eq!(raw_get(&mut conn, "/x").await, (503, "starting".into()));
        let app = Router::new().route("/x", axum::routing::get(|| async { "new" }));
        let (_stop_trigger, stop) = Shutdown::channel();
        let task = early.handoff(app, stop);
        assert!(!task.is_finished(), "the serving task keeps running");
        assert_eq!(raw_get(&mut conn, "/x").await, (200, "new".into()));
        let fresh = reqwest::Client::new();
        assert_eq!(get(&fresh, addr, "/x").await, (200, "new".into()));
    }

    /// HA-D22: before the handoff the process signal closes the listener; after it only `stop` does.
    #[tokio::test]
    async fn after_the_handoff_the_listener_follows_stop_not_the_process_signal() {
        let (signal, shutdown) = Shutdown::channel();
        let early = EarlyHealth::bind_addr(
            addr_of("127.0.0.1:0"),
            None,
            Readiness::new(Duration::from_secs(3)),
            LoopHealth::fixed(vec![]),
            shutdown,
        )
        .await
        .unwrap();
        let addr = early.addr();
        let (stop_trigger, stop) = Shutdown::channel();
        let app = Router::new().route("/x", axum::routing::get(|| async { "new" }));
        let task = early.handoff(app, stop);
        signal.fire();
        // A deterministic settle: with the clock paused this sleep ends only once every other task is idle, so a listener that
        // followed the signal would have finished by then. No connection is open yet, so no server timer is advanced.
        tokio::time::pause();
        tokio::time::sleep(Duration::from_secs(1)).await;
        tokio::time::resume();
        let client = reqwest::Client::new();
        assert_eq!(get(&client, addr, "/x").await, (200, "new".into()));
        assert!(
            !task.is_finished(),
            "the process signal alone must not stop the listener"
        );
        stop_trigger.fire();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the listener closes with stop")
            .unwrap();
    }

    #[tokio::test]
    async fn dropping_an_early_listener_that_was_not_handed_off_closes_the_port() {
        let early = bind_free(
            Readiness::new(Duration::from_secs(3)),
            LoopHealth::fixed(vec![]),
        )
        .await;
        let addr = early.addr();
        drop(early);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::net::TcpStream::connect(addr).await.is_ok() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the port stayed open"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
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
            LoopHealth::fixed(vec![]),
            shutdown,
        )
        .await;
        assert!(early.is_none());
    }
}
