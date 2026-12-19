//! Envoy in docker with the broker's decision module behind it (spec 6, N3): the same cases the Rust plane passes.
//!
//! One start builds the shared `AppState`, serves ext_authz, the access log and the control router on free loopback
//! ports (`kubeclaw_broker::envoy::serve::run`), renders the production `envoy.yaml` with those ports and starts the
//! pinned image. The decision service runs in this process, so audit lines, egress events and metrics are read the way
//! the Rust plane reads them; the container's log is added to `log_text`.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kubeclaw_broker::envoy::config::EnvoyBinds;
use kubeclaw_broker::envoy::serve;
use kubeclaw_broker::envoy::testkit::{
    free_port, render, EnvoyContainer, Mounts, Overrides, Ports, ENVOY_YAML,
};
use kubeclaw_broker::proxy::AppState;
use kubeclaw_broker::shutdown::{Shutdown, Trigger};

use super::state::{build_state, init_process, ProcessObs};
use crate::fixtures::Fixtures;
use crate::plane::{DataPlane, EgressEvent, Observe, PlaneHandle};

/// How long a start waits for Envoy `/ready` and the decision service's gRPC port.
const READY_WAIT: Duration = Duration::from_secs(60);
/// How long a stopping decision service may take to release its ports.
const STOP_WAIT: Duration = Duration::from_secs(10);

/// The decision service of one running plane.
struct Services {
    state: Arc<AppState>,
    binds: EnvoyBinds,
    trigger: Trigger,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Services {
    fn spawn(state: Arc<AppState>, binds: EnvoyBinds) -> Services {
        let (trigger, shutdown): (Trigger, Shutdown) = Shutdown::channel();
        let task = tokio::spawn(serve::run(state.clone(), shutdown, binds));
        Services {
            state,
            binds,
            trigger,
            task,
        }
    }

    /// Fires shutdown and waits (bounded) for the listeners to go away.
    async fn stop(self) -> (Arc<AppState>, EnvoyBinds) {
        self.trigger.fire();
        let mut task = self.task;
        if tokio::time::timeout(STOP_WAIT, &mut task).await.is_err() {
            task.abort();
            let _ = task.await;
        }
        (self.state, self.binds)
    }
}

/// The decision service of one start, shared between its `Guard` and the plane's registry.
type Shared = Arc<Mutex<Option<Services>>>;

/// Dropping it removes the container, then stops the decision service of THIS start. It exists before the container
/// does, so a failed start releases the service too.
struct Guard {
    // Field order is drop order: the container goes first.
    container: Option<Arc<EnvoyContainer>>,
    services: Shared,
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.container.take();
        if let Some(s) = self.services.lock().unwrap().take() {
            s.trigger.fire();
            s.task.abort();
        }
    }
}

struct EnvoyObs {
    process: ProcessObs,
    container: Arc<EnvoyContainer>,
}

impl Observe for EnvoyObs {
    fn audit_lines(&self, entry: &str) -> Vec<String> {
        self.process.audit_lines(entry)
    }
    fn events(&self, entry: &str) -> Vec<EgressEvent> {
        self.process.events(entry)
    }
    fn metrics(&self) -> String {
        self.process.metrics()
    }
    fn log_text(&self) -> String {
        format!("{}\n{}", self.process.log_text(), self.container.logs())
    }
}

/// The Envoy data plane. `with_heap` and `restart_decision` serve the resilience tests (Task 11).
///
/// Every start owns its decision service (in its `Guard`), so concurrent starts on one plane are independent. The plane
/// keeps weak references to its starts for `restart_decision`, which acts on the most recent live one: Task 11 cases
/// start one plane instance at a time.
pub struct EnvoyPlane {
    heap: Option<u64>,
    starts: Mutex<Vec<std::sync::Weak<Mutex<Option<Services>>>>>,
}

impl EnvoyPlane {
    pub fn new() -> EnvoyPlane {
        EnvoyPlane {
            heap: None,
            starts: Mutex::new(Vec::new()),
        }
    }

    /// Renders `max_heap_size_bytes` as `bytes` instead of the production 1280 MiB.
    pub fn with_heap(mut self, bytes: u64) -> EnvoyPlane {
        self.heap = Some(bytes);
        self
    }

    /// Stops the decision service of the most recent live start and starts it again on the same ports with the same
    /// state.
    pub async fn restart_decision(&self) -> anyhow::Result<()> {
        let shared = {
            let mut starts = self.starts.lock().unwrap();
            starts.retain(|w| w.strong_count() > 0);
            starts.iter().rev().find_map(|w| w.upgrade())
        }
        .ok_or_else(|| anyhow::anyhow!("no running Envoy plane"))?;
        let old = shared
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| anyhow::anyhow!("the Envoy plane's decision service is stopped"))?;
        let (state, binds) = old.stop().await;
        *shared.lock().unwrap() = Some(Services::spawn(state, binds));
        wait_port(binds.authz, READY_WAIT).await
    }
}

impl Default for EnvoyPlane {
    fn default() -> Self {
        Self::new()
    }
}

/// Polls until a TCP connection to `addr` succeeds.
async fn wait_port(addr: SocketAddr, within: Duration) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        if tokio::net::TcpStream::connect(addr).await.is_ok() {
            return Ok(());
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "nothing listens on {addr}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// `GET /ready` on Envoy's health listener; true on a 200.
async fn ready_ok(addr: SocketAddr) -> bool {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let attempt = async {
        let mut s = tokio::net::TcpStream::connect(addr).await.ok()?;
        s.write_all(b"GET /ready HTTP/1.1\r\nhost: health\r\nconnection: close\r\n\r\n")
            .await
            .ok()?;
        let mut head = Vec::new();
        let mut buf = [0u8; 512];
        while head.len() < 12 {
            let n = s.read(&mut buf).await.ok()?;
            if n == 0 {
                break;
            }
            head.extend_from_slice(&buf[..n]);
        }
        Some(head.starts_with(b"HTTP/1.1 200"))
    };
    matches!(
        tokio::time::timeout(Duration::from_secs(2), attempt).await,
        Ok(Some(true))
    )
}

/// Ready is Envoy `/ready` 200 AND the decision service's gRPC port accepting: the broker's `/healthz` can answer
/// before gRPC listens, so it is not consulted.
async fn wait_ready(
    container: &EnvoyContainer,
    ready: SocketAddr,
    authz: SocketAddr,
) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + READY_WAIT;
    loop {
        let envoy_ready = ready_ok(ready).await;
        let grpc_ready = tokio::net::TcpStream::connect(authz).await.is_ok();
        if envoy_ready && grpc_ready {
            return Ok(());
        }
        if !container.is_running() {
            anyhow::bail!("envoy exited before it was ready:\n{}", container.logs());
        }
        if tokio::time::Instant::now() >= deadline {
            anyhow::bail!(
                "not ready within {READY_WAIT:?}: envoy /ready on {ready} {}, decision gRPC on {authz} {}; container log tail:\n{}",
                if envoy_ready { "ok" } else { "NOT 200" },
                if grpc_ready { "accepting" } else { "NOT accepting" },
                log_tail(&container.logs())
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The last 40 lines of a container log.
fn log_tail(log: &str) -> String {
    let lines: Vec<&str> = log.lines().collect();
    lines[lines.len().saturating_sub(40)..].join("\n")
}

/// A self-signed CA that signs nothing, for cases whose fixtures carry no CA of their own.
fn placeholder_ca() -> String {
    let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).expect("ca params");
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let key = rcgen::KeyPair::generate().expect("ca key");
    params.self_signed(&key).expect("ca cert").pem()
}

fn idle_secs(d: Duration) -> String {
    format!("{:.3}s", d.as_secs_f64().max(0.001))
}

#[async_trait::async_trait]
impl DataPlane for EnvoyPlane {
    fn name(&self) -> &'static str {
        "envoy"
    }

    async fn start(&self, fx: Fixtures) -> anyhow::Result<PlaneHandle> {
        init_process();
        let ports = Ports::new();
        let loopback = |port: u16| SocketAddr::from(([127, 0, 0, 1], port));
        let binds = EnvoyBinds {
            authz: loopback(ports.authz),
            router: loopback(ports.router),
            health: loopback(free_port()),
        };
        // The test plane's roots file is the fixture CA itself; the synthesized-roots path is Task 10's.
        // Envoy refuses an empty roots file, so a case without an upstream CA gets a throwaway one (no upstream uses it).
        let roots = fx.ca_pem.clone().unwrap_or_else(placeholder_ca);
        let idle = idle_secs(fx.idle_timeout);
        let state = build_state(fx)?;

        let mut overrides = Overrides::for_ports(&ports);
        overrides.secs_idle = Some(idle);
        overrides.bytes_heap = self.heap;
        let cfg = render(ENVOY_YAML, &overrides);

        let services: Shared = Arc::new(Mutex::new(Some(Services::spawn(state, binds))));
        {
            let mut starts = self.starts.lock().unwrap();
            starts.retain(|w| w.strong_count() > 0);
            starts.push(Arc::downgrade(&services));
        }
        let mut guard = Guard {
            container: None,
            services,
        };
        let container = Arc::new(EnvoyContainer::start(cfg, Mounts::new(roots))?);
        guard.container = Some(container.clone());
        wait_ready(&container, loopback(ports.health), binds.authz).await?;
        let obs = Arc::new(EnvoyObs {
            process: ProcessObs,
            container,
        });
        Ok(PlaneHandle::new(loopback(ports.http), obs, guard))
    }
}
