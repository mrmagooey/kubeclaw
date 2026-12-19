//! The in-process Rust broker, built by hand the way `crates/broker/tests/public_egress.rs` does.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Once, OnceLock};

use kubeclaw_broker::connect::{Resolver, TunnelConcurrency};
use kubeclaw_broker::egress_report::{self, Event, Outcome, Reporter, Sink};
use kubeclaw_broker::proxy::{build_router, hardened_client_builder_pinned, AppState, LOG_LINES};
use kubeclaw_broker::websocket::client_config_with_roots;
use kubeclaw_broker::{broker_service, Catalog, DynamicEgress, PublicEgress};

use crate::fixtures::Fixtures;
use crate::plane::{DataPlane, EgressEvent, Observe, PlaneHandle};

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

static EVENTS: Mutex<Vec<EgressEvent>> = Mutex::new(Vec::new());

struct RecordingSink;

impl Sink for RecordingSink {
    fn send(&self, batch: Vec<Event>) -> Pin<Box<dyn Future<Output = Outcome> + Send + '_>> {
        Box::pin(async move {
            let mut events = EVENTS.lock().unwrap();
            for e in batch {
                events.push(EgressEvent {
                    entry: e.entry,
                    dest: e.dest,
                    reason: e.reason.to_string(),
                    workload: e.workload,
                    principal: e.principal,
                    turn: e.turn,
                    count: e.count,
                });
            }
            Outcome::Delivered
        })
    }
}

/// Process-wide set-up done once: crypto provider, log sink, and the egress reporter on a thread of its own (it must
/// outlive the per-test runtime that happens to start it first).
fn init_process() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
        LOG_LINES.get_or_init(|| Mutex::new(Vec::new()));
        let reporter = Reporter::new(1024, 256);
        if egress_report::install(reporter.clone()) {
            std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("reporter runtime");
                rt.block_on(reporter.run(RecordingSink, std::future::pending()));
            });
        }
    });
}

fn ca_roots(ca_pem: Option<&str>) -> rustls::RootCertStore {
    use base64::Engine;
    let mut roots = rustls::RootCertStore::empty();
    if let Some(pem) = ca_pem {
        let b64: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
        let der = base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .expect("CA pem is base64");
        roots
            .add(rustls::pki_types::CertificateDer::from(der))
            .expect("CA certificate");
    }
    roots
}

struct RustObs;

impl RustObs {
    fn log_lines() -> Vec<String> {
        LOG_LINES
            .get()
            .map(|l| l.lock().unwrap().clone())
            .unwrap_or_default()
    }
}

impl Observe for RustObs {
    fn audit_lines(&self, entry: &str) -> Vec<String> {
        let needle = format!(" entry={entry} ");
        Self::log_lines()
            .into_iter()
            .filter(|l| {
                (l.starts_with("kubeclaw-broker: audit ")
                    || l.starts_with("kubeclaw-broker: tunnel_audit "))
                    && l.contains(&needle)
            })
            .collect()
    }

    fn events(&self, entry: &str) -> Vec<EgressEvent> {
        EVENTS
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.entry == entry)
            .cloned()
            .collect()
    }

    fn metrics(&self) -> String {
        kubeclaw_broker::metrics::render_all()
    }

    fn log_text(&self) -> String {
        let mut text = Self::log_lines().join("\n");
        for e in EVENTS.lock().unwrap().iter() {
            text.push_str(&format!("\n{e:?}"));
        }
        text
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

fn build_state(fx: Fixtures) -> anyhow::Result<Arc<AppState>> {
    let ranges = fx.internal_ranges.clone();
    let ca = fx.ca_pem.clone();
    let ca_bytes = ca.as_deref().map(str::as_bytes);
    let resolver: Arc<dyn Resolver> = fx.resolver.clone();
    let catalog = Catalog {
        entries: fx.entries,
    };
    // Built from the catalog BEFORE into_servable consumes it, as the shipped binary does.
    let public = PublicEgress::new(&catalog, &ranges, None, ca_bytes, resolver.clone())?;
    let dynamic = DynamicEgress::new(fx.service_policy, &ranges, None, ca_bytes, resolver.clone())?;
    let catalog = catalog.into_servable(&ranges, None)?;
    let (mut http, static_pins) = hardened_client_builder_pinned(&ranges, None);
    if let Some(pem) = &ca {
        http = http.add_root_certificate(reqwest::Certificate::from_pem(pem.as_bytes())?);
    }
    Ok(Arc::new(AppState {
        catalog,
        keyring: fx.keyring,
        secrets: fx.secrets,
        http: http.build()?,
        static_pins,
        internal_ranges: ranges,
        api_server: None,
        resolver,
        tunnel_concurrency: Arc::new(TunnelConcurrency::default()),
        tunnel_idle_timeout: fx.idle_timeout,
        ws_concurrency: Arc::new(TunnelConcurrency::default()),
        public_connect_concurrency: Arc::new(TunnelConcurrency::default()),
        ws_tls_config: client_config_with_roots(ca_roots(ca.as_deref())),
        dynamic: Some(Arc::new(dynamic)),
        public: Some(Arc::new(public)),
    }))
}

#[async_trait::async_trait]
impl DataPlane for RustPlane {
    fn name(&self) -> &'static str {
        "rust"
    }

    async fn start(&self, fx: Fixtures) -> anyhow::Result<PlaneHandle> {
        init_process();
        static OBS: OnceLock<Arc<RustObs>> = OnceLock::new();
        let obs = OBS.get_or_init(|| Arc::new(RustObs)).clone();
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
