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

/// Counts the first request head of a connection and says when it passes the contract's head limit.
///
/// The harness enforces the limit itself because hyper's is not a fixed number: it refuses a head only when a read finds at least
/// `max_buf_size` bytes buffered and the head still incomplete, and one read may bring in whatever the socket holds (up to the
/// buffer's spare capacity). So the largest head hyper accepts varies by tens of kilobytes or more with how the kernel and the
/// scheduler chunk the bytes (measured at 506 793, 507 555 and 507 904 on one build, and 425 633 on a hosted runner). Hyper's own
/// limit is set far above this one (`HYPER_MAX_BUF`) so that it never decides.
#[derive(Default)]
struct HeadLimit {
    /// Bytes seen so far on the connection while the first head is incomplete.
    seen: usize,
    /// How many bytes of the CR LF CR LF terminator the last bytes matched.
    matched: usize,
    /// The first head ended within the limit; nothing more is counted.
    done: bool,
}

impl HeadLimit {
    /// Feeds newly read bytes; `true` when the head is longer than `limit` bytes (the blank line included).
    fn exceeds(&mut self, bytes: &[u8], limit: usize) -> bool {
        if self.done {
            return false;
        }
        for &b in bytes {
            self.seen += 1;
            self.matched = match (self.matched, b) {
                (0 | 2, b'\r') => self.matched + 1,
                (1 | 3, b'\n') => self.matched + 1,
                (_, b'\r') => 1,
                _ => 0,
            };
            if self.matched == 4 {
                self.done = true;
                return false;
            }
            // The terminator would have to end beyond `limit` bytes.
            if self.seen >= limit {
                return true;
            }
        }
        false
    }
}

/// Far above `REQUEST_HEAD_LIMIT_BYTES`, so hyper's own head limit never decides (see [`HeadLimit`]).
const HYPER_MAX_BUF: usize = 4 * 1024 * 1024;

struct Killable {
    inner: tokio::net::TcpStream,
    kill: Arc<Kill>,
    head: HeadLimit,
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
        let before = buf.filled().len();
        let this = &mut *self;
        let polled = Pin::new(&mut this.inner).poll_read(cx, buf);
        if let std::task::Poll::Ready(Ok(())) = &polled {
            if this.head.exceeds(
                &buf.filled()[before..],
                crate::contract::REQUEST_HEAD_LIMIT_BYTES,
            ) {
                return std::task::Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "request head over the contract limit",
                )));
            }
        }
        polled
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
                let io = Killable { inner: tcp, kill: kill.clone(), head: HeadLimit::default() };
                conns.spawn(async move {
                    let hyper_svc = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                        let mut svc = svc.clone();
                        async move { svc.call(req.map(axum::body::Body::new)).await }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .max_buf_size(HYPER_MAX_BUF)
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

#[cfg(test)]
mod head_limit_tests {
    use super::HeadLimit;

    fn head(len: usize) -> Vec<u8> {
        let mut v = b"GET / HTTP/1.1\r\nx-pad: ".to_vec();
        v.extend(std::iter::repeat_n(b'a', len - v.len() - 4));
        v.extend_from_slice(b"\r\n\r\n");
        assert_eq!(v.len(), len);
        v
    }

    #[test]
    fn a_head_of_exactly_the_limit_is_accepted_and_one_more_byte_is_not() {
        for chunk in [1, 7, 4096, 100_000] {
            let mut ok = HeadLimit::default();
            assert!(
                head(1000).chunks(chunk).all(|c| !ok.exceeds(c, 1000)),
                "chunk {chunk}"
            );
            let mut over = HeadLimit::default();
            assert!(
                head(1001).chunks(chunk).any(|c| over.exceeds(c, 1000)),
                "chunk {chunk}"
            );
        }
    }

    #[test]
    fn only_the_first_head_of_a_connection_is_counted() {
        let mut h = HeadLimit::default();
        assert!(!h.exceeds(&head(100), 1000));
        assert!(!h.exceeds(&vec![b'a'; 5000], 1000));
    }
}
