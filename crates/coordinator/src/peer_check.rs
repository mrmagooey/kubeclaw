//! The peer self-check (HA R10, plan decision 12): a replica cannot know at startup whether a peer exists, so a loop looks every 60 s.
//! It TCP-connects to the gateway and admin ports of the alive peer with the lowest id (the address the replica row records) and sets
//! `kubeclaw_peer_reachable{port}` to 1 or 0. A NetworkPolicy mistake shows here before it shows as `turn_ended` on a share of calls.
//!
//! Active mode only (`server/loops.rs` starts it). It only reads and connects: a failure logs and sets the gauge, it never stops the
//! process.
//!
//! TODO(R11, active-mode gate): the check is a bare TCP connect, so with listener TLS on the admin port it reports `admin` reachable
//! while every forwarded activity call (plain `http://`, see `admin::activity_forward`) is refused. R11 must give the admin forward a
//! peer trust design and make this check speak the same protocol.

use std::sync::Mutex;
use std::time::Duration;

use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_metrics::GaugeVec;
use kubeclaw_store::coordinator_instance::{alive_peers, OwnerRow};
use sqlx::PgPool;
use tokio::net::TcpStream;
use uuid::Uuid;

use crate::supervise::PassResult;

/// The period of the check.
pub const CHECK_EVERY: Duration = Duration::from_secs(60);
/// The bound of one TCP connect.
pub const CONNECT: Duration = Duration::from_secs(2);

static PEER_REACHABLE: GaugeVec = GaugeVec::new(
    "kubeclaw_peer_reachable",
    "Whether this coordinator could open a TCP connection to the listeners of the alive peer coordinator with the lowest id at its last check (1 yes, 0 no), by port: gateway or admin. Absent while no peer is alive.",
    &["port"],
);

const PORTS: [&str; 2] = ["gateway", "admin"];

/// Appends the `kubeclaw_peer_reachable` family (HELP and TYPE always; samples only while a peer is alive).
pub fn render(out: &mut String) {
    PEER_REACHABLE.render(out);
}

/// What the last pass saw: the peer and, per port in [`PORTS`] order, whether it was reachable.
type Seen = Option<(Uuid, [bool; 2])>;

/// One replica's self-check.
pub struct PeerCheck {
    pool: PgPool,
    me: Uuid,
    shutdown: Shutdown,
    seen: Mutex<Seen>,
}

impl PeerCheck {
    pub fn new(pool: PgPool, me: Uuid, shutdown: Shutdown) -> Self {
        Self {
            pool,
            me,
            shutdown,
            seen: Mutex::new(None),
        }
    }

    /// One check. Returns how many of the peer's ports could not be reached (0 when there is no peer, or the peer list could not be read:
    /// the gauges then keep their last value).
    pub async fn pass(&self) -> usize {
        let peers = match alive_peers(&self.pool, self.me).await {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(error = %e, "peer self-check could not list the alive replicas");
                return 0;
            }
        };
        let Some(peer) = peers.into_iter().next() else {
            self.clear();
            return 0;
        };
        let reached = [
            connects(&peer.pod_ip, peer.gateway_port).await,
            connects(&peer.pod_ip, peer.admin_port).await,
        ];
        self.record(&peer, reached);
        reached.iter().filter(|r| !**r).count()
    }

    fn clear(&self) {
        for port in PORTS {
            PEER_REACHABLE.remove(&[port]);
        }
        *self.seen.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// Sets the gauges and logs the changes: a warn naming the peer and port on a change to 0, an info on recovery. A newly chosen
    /// peer is a change from "unknown", so an unreachable first sight warns and a reachable one is silent.
    fn record(&self, peer: &OwnerRow, reached: [bool; 2]) {
        let mut seen = self.seen.lock().unwrap_or_else(|p| p.into_inner());
        let before = match *seen {
            Some((id, was)) if id == peer.instance => Some(was),
            _ => None,
        };
        for (i, port) in PORTS.iter().enumerate() {
            PEER_REACHABLE.set(&[port], if reached[i] { 1.0 } else { 0.0 });
            let number = if i == 0 {
                peer.gateway_port
            } else {
                peer.admin_port
            };
            match (before.map(|b| b[i]), reached[i]) {
                (Some(true) | None, false) => tracing::warn!(
                    peer = %peer.instance, ip = %peer.pod_ip, port = number, listener = port,
                    "peer coordinator is not reachable (check the NetworkPolicy between coordinator pods)"
                ),
                (Some(false), true) => tracing::info!(
                    peer = %peer.instance, ip = %peer.pod_ip, port = number, listener = port,
                    "peer coordinator is reachable again"
                ),
                _ => {}
            }
        }
        *seen = Some((peer.instance, reached));
    }

    /// Starts the supervised `peer_check` loop: a pass now, then one every [`CHECK_EVERY`], until the shutdown.
    pub fn spawn(self: std::sync::Arc<Self>) {
        crate::supervise::spawn_loop("peer_check", move |handle| async move {
            let mut stop = Box::pin(self.shutdown.clone().wait());
            loop {
                // The loop's pass result says it ran; an unreachable peer is the gauge's business, not a loop failure.
                self.pass().await;
                handle.pass(PassResult::Ok);
                tokio::select! {
                    _ = tokio::time::sleep(CHECK_EVERY) => {}
                    _ = &mut stop => {
                        handle.finish();
                        break;
                    }
                }
            }
        });
    }
}

/// Whether a TCP connection to `ip:port` opens within [`CONNECT`].
async fn connects(ip: &str, port: i32) -> bool {
    let Ok(port) = u16::try_from(port) else {
        return false;
    };
    matches!(
        tokio::time::timeout(CONNECT, TcpStream::connect((ip, port))).await,
        Ok(Ok(_))
    )
}
