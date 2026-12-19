//! The harness seam: a `DataPlane` starts a plane from `Fixtures`, and the cases observe it through `Observe`.

use std::any::Any;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use crate::fixtures::Fixtures;

/// Bound of every wait in the crate: a case never hangs.
pub const WAIT: Duration = Duration::from_secs(5);

/// One denied or failed attempt as the plane reported it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EgressEvent {
    pub entry: String,
    pub dest: String,
    pub reason: String,
    pub workload: Option<String>,
    pub principal: Option<String>,
    pub turn: Option<String>,
    pub count: u32,
}

/// What a case may see of a plane besides the wire.
pub trait Observe: Send + Sync {
    /// Lines of the `kubeclaw-broker: audit ` and `kubeclaw-broker: tunnel_audit ` families containing
    /// ` entry=<entry> `, in order.
    fn audit_lines(&self, entry: &str) -> Vec<String>;
    fn events(&self, entry: &str) -> Vec<EgressEvent>;
    fn metrics(&self) -> String;
    fn log_text(&self) -> String;
    /// An address a plane serves besides the workload listener (`"stats"` on the Envoy plane).
    fn aux_addr(&self, _name: &str) -> Option<SocketAddr> {
        None
    }
    /// The protobuf bytes of every access-log entry the decision service received since the plane started (the Envoy
    /// plane; the Rust plane has no such wire). Scanned, never printed.
    fn wire_entries(&self) -> Vec<Vec<u8>> {
        Vec::new()
    }
    /// How many cap permits the decision service holds now (the Envoy plane; `None` elsewhere).
    fn open_permits(&self) -> Option<usize> {
        None
    }
    /// The data plane's own statistics as `name: value` lines (the Envoy plane's admin `/stats`; `None` elsewhere).
    fn data_plane_stats(&self) -> Option<String> {
        None
    }
    /// Acts on the running data plane's process (the Envoy plane); false when the plane cannot.
    fn signal_data_plane(&self, _signal: DataPlaneSignal) -> bool {
        false
    }
}

/// What a case may do to the process that moves the bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataPlaneSignal {
    /// An abrupt death: no closing access-log entries, the access-log stream breaks.
    Kill,
    /// Frozen with its sockets open: no flushes, no stream error.
    Freeze,
    Thaw,
}

/// A running plane. Dropping it tears the plane down.
pub struct PlaneHandle {
    pub workload: SocketAddr,
    pub obs: Arc<dyn Observe>,
    _guard: Box<dyn Any + Send + Sync>,
}

impl PlaneHandle {
    pub fn new(
        workload: SocketAddr,
        obs: Arc<dyn Observe>,
        guard: impl Any + Send + Sync + 'static,
    ) -> PlaneHandle {
        PlaneHandle {
            workload,
            obs,
            _guard: Box::new(guard),
        }
    }
}

/// An egress data plane under test.
#[async_trait::async_trait]
pub trait DataPlane: Send + Sync {
    fn name(&self) -> &'static str;
    async fn start(&self, fx: Fixtures) -> anyhow::Result<PlaneHandle>;
    /// `start` with the data plane's memory budget cut to `bytes` (the Envoy plane's overload manager).
    async fn start_with_heap(&self, _fx: Fixtures, _bytes: u64) -> anyhow::Result<PlaneHandle> {
        anyhow::bail!("{}: a memory budget cannot be set", self.name())
    }
    /// Restarts the decision service of the running start on the same ports and state (the Envoy plane).
    async fn restart_decision(&self) -> anyhow::Result<()> {
        anyhow::bail!("{}: the decision service cannot be restarted", self.name())
    }
    /// Stops the decision service of the running start and leaves it stopped (the Envoy plane).
    async fn stop_decision(&self) -> anyhow::Result<()> {
        anyhow::bail!("{}: the decision service cannot be stopped", self.name())
    }
}

/// Process-wide guard: the broker's metrics gauges and log sinks are process-global, so every test that starts a plane
/// holds this for its whole run.
pub async fn serial() -> tokio::sync::MutexGuard<'static, ()> {
    static SERIAL: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    SERIAL
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await
}

async fn poll<T>(mut check: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        if let Some(v) = check() {
            return Some(v);
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Polls (50 ms, up to `WAIT`) until at least `at_least` events for `entry` exist; returns what is there at the end.
pub async fn wait_events(obs: &dyn Observe, entry: &str, at_least: usize) -> Vec<EgressEvent> {
    match poll(|| Some(obs.events(entry)).filter(|e| e.len() >= at_least)).await {
        Some(events) => events,
        None => obs.events(entry),
    }
}

/// Polls until an audit line of `entry` contains `needle`; returns that line.
pub async fn wait_audit(obs: &dyn Observe, entry: &str, needle: &str) -> Option<String> {
    poll(|| {
        obs.audit_lines(entry)
            .into_iter()
            .find(|l| l.contains(needle))
    })
    .await
}

/// Polls until an event of `entry` satisfies `pred`; returns it. The reporter may deliver in several batches, so a case
/// waits for the event it means, never for a count.
pub async fn wait_event_matching(
    obs: &dyn Observe,
    entry: &str,
    pred: impl Fn(&EgressEvent) -> bool,
) -> Option<EgressEvent> {
    poll(|| obs.events(entry).into_iter().find(|e| pred(e))).await
}
