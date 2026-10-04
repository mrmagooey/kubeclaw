//! Graceful-shutdown plumbing shared by the broker and coordinator binaries.
//!
//! Both run as PID 1 in their containers, where Linux does not apply a
//! signal's default action: without an installed handler SIGTERM is a no-op
//! and the kubelet waits out `terminationGracePeriodSeconds` before SIGKILL.
//! The binaries install a handler at the very top of `main`, stop accepting
//! on every listener, let in-flight HTTP request/response exchanges finish,
//! and exit 0 -- bounded by [`DRAIN_DEADLINE`] (below the default 30 s grace
//! period).
//!
//! What is drained: in-flight HTTP exchanges on the listeners. What is NOT
//! drained, and is severed when the process exits: upgraded connections
//! (CONNECT tunnels, WebSocket upgrades -- detached copy tasks), gRPC
//! `Session` streams (after a short grace, see the coordinator), and
//! streaming responses still open when the deadline passes. All are
//! long-lived by design; waiting for them would burn the deadline on every
//! rollout.
//!
//! A second SIGTERM/SIGINT during the drain force-exits with status 130.

use std::future::Future;
use std::time::Duration;

use tokio::sync::watch;

/// Longest the process keeps draining after the signal. Must stay below
/// Kubernetes' default 30 s `terminationGracePeriodSeconds`. Reaching it is a
/// NORMAL outcome (callers log a warning and exit 0): the cap truncates
/// streams (SSE LLM responses, /mcp, passthrough bodies) still open at 20 s,
/// by design.
pub const DRAIN_DEADLINE: Duration = Duration::from_secs(20);

/// The drain deadline in effect: [`DRAIN_DEADLINE`] unless the TEST-ONLY env
/// var `KUBECLAW_DRAIN_DEADLINE_SECS` shortens it (read here and nowhere
/// else). The value is clamped to at most [`DRAIN_DEADLINE`] so a mis-set
/// value can never exceed the Kubernetes grace period; unset, zero or
/// unparseable values fall back to the default 20 s.
pub fn drain_deadline() -> Duration {
    parse_drain_deadline(
        std::env::var("KUBECLAW_DRAIN_DEADLINE_SECS")
            .ok()
            .as_deref(),
    )
}

fn parse_drain_deadline(raw: Option<&str>) -> Duration {
    match raw.and_then(|v| v.trim().parse::<u64>().ok()) {
        Some(secs) if secs > 0 => Duration::from_secs(secs).min(DRAIN_DEADLINE),
        _ => DRAIN_DEADLINE,
    }
}

/// Fires every [`Shutdown`] cloned from it.
pub struct Trigger(watch::Sender<bool>);

impl Trigger {
    pub fn fire(&self) {
        self.0.send_replace(true);
    }
}

/// A cloneable "shutdown has been requested" handle.
#[derive(Clone)]
pub struct Shutdown(watch::Receiver<bool>);

impl Shutdown {
    pub fn channel() -> (Trigger, Shutdown) {
        let (tx, rx) = watch::channel(false);
        (Trigger(tx), Shutdown(rx))
    }

    pub fn is_triggered(&self) -> bool {
        *self.0.borrow()
    }

    /// Resolves once shutdown is requested (immediately if it already was).
    /// Also resolves if the [`Trigger`] was dropped, so a waiter can never
    /// hang on a dead trigger.
    pub async fn wait(mut self) {
        let _ = self.0.wait_for(|fired| *fired).await;
    }
}

/// Installs the SIGTERM/SIGINT handler (registered before this returns, so a
/// signal arriving right after cannot be lost) and returns the handle that
/// resolves once one arrives (callers log the transition). A second signal
/// after the first force-exits the process with status 130.
pub fn install_signal_handler() -> std::io::Result<Shutdown> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    let (trigger, shutdown) = Shutdown::channel();
    tokio::spawn(async move {
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
        }
        trigger.fire();
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
        }
        eprintln!("second shutdown signal received; exiting immediately");
        std::process::exit(130);
    });
    Ok(shutdown)
}

/// The drain deadline expired before `fut` finished.
#[derive(Debug, PartialEq, Eq)]
pub struct DeadlineExceeded;

impl std::fmt::Display for DeadlineExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "graceful shutdown did not complete before the deadline")
    }
}

impl std::error::Error for DeadlineExceeded {}

/// Runs `fut` (the serve future(s), which must themselves begin draining when
/// `shutdown` fires) and returns its output. If `deadline` elapses after
/// `shutdown` fires without `fut` finishing, gives up with
/// [`DeadlineExceeded`]. Before the signal there is no time limit.
pub async fn with_deadline<F: Future>(
    fut: F,
    shutdown: Shutdown,
    deadline: Duration,
) -> Result<F::Output, DeadlineExceeded> {
    tokio::select! {
        out = fut => Ok(out),
        _ = async {
            shutdown.wait().await;
            tokio::time::sleep(deadline).await;
        } => Err(DeadlineExceeded),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drain_deadline_override_parses_and_clamps() {
        let d = |v| parse_drain_deadline(v);
        assert_eq!(d(None), DRAIN_DEADLINE);
        assert_eq!(d(Some("2")), Duration::from_secs(2));
        assert_eq!(d(Some(" 7 ")), Duration::from_secs(7));
        assert_eq!(d(Some("20")), DRAIN_DEADLINE);
        assert_eq!(d(Some("999")), DRAIN_DEADLINE);
        assert_eq!(d(Some("0")), DRAIN_DEADLINE);
        assert_eq!(d(Some("-3")), DRAIN_DEADLINE);
        assert_eq!(d(Some("abc")), DRAIN_DEADLINE);
        assert_eq!(d(Some("")), DRAIN_DEADLINE);
    }

    #[tokio::test(start_paused = true)]
    async fn returns_promptly_when_the_server_drains_after_the_signal() {
        let (trigger, shutdown) = Shutdown::channel();
        let sd = shutdown.clone();
        // A "server" that finishes 1 s after shutdown is requested.
        let serve = async move {
            sd.wait().await;
            tokio::time::sleep(Duration::from_secs(1)).await;
            7
        };
        let start = tokio::time::Instant::now();
        let t = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(100)).await;
            trigger.fire();
        });
        let out = with_deadline(serve, shutdown, DRAIN_DEADLINE).await;
        assert_eq!(out, Ok(7));
        assert_eq!(start.elapsed(), Duration::from_secs(101));
        t.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn deadline_fires_when_a_request_never_completes() {
        let (trigger, shutdown) = Shutdown::channel();
        let start = tokio::time::Instant::now();
        trigger.fire();
        let out = with_deadline(std::future::pending::<()>(), shutdown, DRAIN_DEADLINE).await;
        assert_eq!(out, Err(DeadlineExceeded));
        assert_eq!(start.elapsed(), DRAIN_DEADLINE);
    }

    #[tokio::test(start_paused = true)]
    async fn no_deadline_applies_before_the_signal() {
        let (_trigger, shutdown) = Shutdown::channel();
        let serve = async {
            tokio::time::sleep(Duration::from_secs(3600)).await;
            1
        };
        assert_eq!(with_deadline(serve, shutdown, DRAIN_DEADLINE).await, Ok(1));
    }

    #[tokio::test]
    async fn wait_resolves_immediately_if_already_fired() {
        let (trigger, shutdown) = Shutdown::channel();
        trigger.fire();
        assert!(shutdown.is_triggered());
        tokio::time::timeout(Duration::from_secs(1), shutdown.wait())
            .await
            .expect("an already-fired shutdown must resolve at once");
    }
}
