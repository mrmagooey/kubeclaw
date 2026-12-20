//! The in-process Rust broker, built by hand the way `crates/broker/tests/public_egress.rs` does.

use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};

use kubeclaw_broker::broker_service;
use kubeclaw_broker::proxy::build_router;

use super::state::{build_state, init_process, ProcessObs};
use crate::fixtures::Fixtures;
use crate::plane::{DataPlane, PlaneHandle};

pub struct RustPlane;

impl RustPlane {
    pub fn new() -> RustPlane {
        RustPlane
    }
}

impl Default for RustPlane {
    fn default() -> Self {
        Self::new()
    }
}

/// Shared teardown switch of one plane. Every accepted socket is wrapped in `Killable`, so once `kill` runs, reads
/// return EOF and writes fail. That ends the pipes the broker itself spawned after a CONNECT or WebSocket upgrade
/// (they own the upgraded IO, which is our wrapper), so they drop their upstream sockets too.
#[derive(Default)]
struct Kill {
    dead: std::sync::atomic::AtomicBool,
    wakers: Mutex<Vec<std::task::Waker>>,
}

impl Kill {
    fn kill(&self) {
        self.dead.store(true, std::sync::atomic::Ordering::SeqCst);
        for w in self.wakers.lock().unwrap().drain(..) {
            w.wake();
        }
    }

    fn is_dead(&self, cx: &std::task::Context<'_>) -> bool {
        if self.dead.load(std::sync::atomic::Ordering::SeqCst) {
            return true;
        }
        let mut wakers = self.wakers.lock().unwrap();
        if !wakers.iter().any(|w| w.will_wake(cx.waker())) {
            wakers.push(cx.waker().clone());
        }
        // Re-check under the lock: `kill` may have run between the load and the push.
        self.dead.load(std::sync::atomic::Ordering::SeqCst)
    }
}

struct Killable {
    inner: tokio::net::TcpStream,
    kill: Arc<Kill>,
}

impl tokio::io::AsyncRead for Killable {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if self.kill.is_dead(cx) {
            return std::task::Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for Killable {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        data: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        if self.kill.is_dead(cx) {
            return std::task::Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()));
        }
        Pin::new(&mut self.inner).poll_write(cx, data)
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Dropping it kills every socket of the plane (see `Kill`) and aborts the accept task, whose `JoinSet` aborts the
/// connection tasks.
struct Guard {
    task: tokio::task::JoinHandle<()>,
    kill: Arc<Kill>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.kill.kill();
        self.task.abort();
    }
}

/// An HTTP/1.1 accept loop that owns its connection tasks (axum's `serve` detaches them).
async fn serve_tracked(
    listener: tokio::net::TcpListener,
    svc: kubeclaw_broker::BrokerService,
    kill: Arc<Kill>,
) {
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use tower::Service;
    let mut conns = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((tcp, _)) = accepted else { continue };
                let svc = svc.clone();
                let io = Killable { inner: tcp, kill: kill.clone() };
                conns.spawn(async move {
                    let hyper_svc = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                        let mut svc = svc.clone();
                        async move { svc.call(req.map(axum::body::Body::new)).await }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(io), hyper_svc)
                        .with_upgrades()
                        .await;
                });
            }
            Some(_) = conns.join_next(), if !conns.is_empty() => {}
        }
    }
}

#[async_trait::async_trait]
impl DataPlane for RustPlane {
    fn name(&self) -> &'static str {
        "rust"
    }

    async fn start(&self, fx: Fixtures) -> anyhow::Result<PlaneHandle> {
        init_process();
        static OBS: OnceLock<Arc<ProcessObs>> = OnceLock::new();
        let obs = OBS.get_or_init(|| Arc::new(ProcessObs)).clone();
        let state = build_state(fx)?;
        let router = build_router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let kill = Arc::new(Kill::default());
        let task = tokio::spawn(serve_tracked(
            listener,
            broker_service(state, router),
            kill.clone(),
        ));
        Ok(PlaneHandle::new(addr, obs, Guard { task, kill }))
    }
}
