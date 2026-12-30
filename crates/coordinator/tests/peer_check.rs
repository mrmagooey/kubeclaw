//! The peer self-check (HA R10 task 7): `kubeclaw_peer_reachable{port}` from a TCP connect to the alive peer with the lowest id.
//! Ports are real listeners; a closed port is one that was bound and dropped. No waiting: `pass()` is called directly.

mod common;

use std::sync::{Arc, Mutex, OnceLock};

use common::binary::Coordinator;
use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_coordinator::peer_check::PeerCheck;
use kubeclaw_coordinator::supervise::{LoopClass, CONDITIONAL_LOOP_NAMES, LOOP_CLASSES};
use kubeclaw_store::coordinator_instance::{self as ci, register, NewInstance};
use sqlx::PgPool;
use tokio::net::TcpListener;
use uuid::Uuid;

/// The gauge is process-global and the log buffer shared: every test takes this.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Clone, Default)]
struct CapturingWriter(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for CapturingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturingWriter {
    type Writer = CapturingWriter;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// A global subscriber (a scoped one loses to call-site interest caching under parallel tests, as in `admin_quota.rs`).
fn log_buf() -> Arc<Mutex<Vec<u8>>> {
    static BUF: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
    BUF.get_or_init(|| {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(CapturingWriter(buf.clone()))
            .with_ansi(false)
            .finish();
        let _ = tracing::subscriber::set_global_default(subscriber);
        buf
    })
    .clone()
}

fn log_text() -> String {
    String::from_utf8_lossy(&log_buf().lock().unwrap()).to_string()
}

/// The sample of `kubeclaw_peer_reachable{port="<port>"}` in the rendered metrics, `None` when absent.
fn gauge(port: &str) -> Option<f64> {
    let mut out = String::new();
    kubeclaw_coordinator::peer_check::render(&mut out);
    let key = format!("kubeclaw_peer_reachable{{port=\"{port}\"}} ");
    out.lines()
        .find_map(|l| l.strip_prefix(&key))
        .map(|v| v.trim().parse().unwrap())
}

/// A listener that stays open, and its port.
async fn open_port() -> (TcpListener, u16) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let p = l.local_addr().unwrap().port();
    (l, p)
}

/// A port nothing listens on, kept that way for the rest of the test process.
async fn closed_port() -> u16 {
    kubeclaw_test_support::ports::closed_port()
}

async fn replica(pool: &PgPool, id: Uuid, gateway: u16, admin: u16) {
    register(
        pool,
        &NewInstance {
            id,
            pod_name: format!("coordinator-{id}"),
            pod_ip: "127.0.0.1".into(),
            gateway_port: i32::from(gateway),
            admin_port: i32::from(admin),
            grpc_port: 9000,
            tls: false,
            binary_version: "0.1.0".into(),
            schema_version: 1,
            mode: "active".into(),
        },
    )
    .await
    .unwrap();
}

/// A fresh database holding `me` and the check built for it. The shutdown trigger is returned so it outlives the test.
async fn world() -> (
    PgPool,
    kubeclaw_test_support::Guard,
    Uuid,
    PeerCheck,
    kubeclaw_broker::shutdown::Trigger,
) {
    log_buf();
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let me = Uuid::new_v4();
    replica(&pool, me, 1, 1).await;
    let (trigger, shutdown) = Shutdown::channel();
    let check = PeerCheck::new(pool.clone(), me, shutdown);
    (pool, g, me, check, trigger)
}

#[tokio::test]
async fn a_reachable_peer_sets_both_gauges_to_one() {
    let _s = SERIAL.lock().await;
    let (pool, _g, _me, check, _t) = world().await;
    let (_gw, gw_port) = open_port().await;
    let (_ad, ad_port) = open_port().await;
    replica(&pool, Uuid::new_v4(), gw_port, ad_port).await;
    assert_eq!(check.pass().await, 0);
    assert_eq!(gauge("gateway"), Some(1.0));
    assert_eq!(gauge("admin"), Some(1.0));
}

#[tokio::test]
async fn a_closed_gateway_port_sets_only_that_gauge_to_zero_and_warns_once() {
    let _s = SERIAL.lock().await;
    let (pool, _g, _me, check, _t) = world().await;
    let (_ad, ad_port) = open_port().await;
    let gw_port = closed_port().await;
    let peer = Uuid::new_v4();
    replica(&pool, peer, gw_port, ad_port).await;
    let needle = format!("peer={peer}");
    let warns = || {
        log_text()
            .lines()
            .filter(|l| {
                l.contains(&needle)
                    && l.contains("not reachable")
                    && l.contains("listener=\"gateway\"")
            })
            .count()
    };
    assert_eq!(check.pass().await, 1);
    assert_eq!(gauge("gateway"), Some(0.0));
    assert_eq!(gauge("admin"), Some(1.0));
    assert_eq!(warns(), 1, "{}", log_text());
    assert_eq!(check.pass().await, 1);
    assert_eq!(warns(), 1, "a repeat is not a change:\n{}", log_text());
    assert!(
        !log_text()
            .lines()
            .any(|l| l.contains(&needle) && l.contains("listener=\"admin\"") && l.contains("WARN")),
        "the reachable port never warns"
    );
}

#[tokio::test]
async fn a_port_that_comes_back_logs_the_recovery_and_sets_the_gauge_to_one() {
    let _s = SERIAL.lock().await;
    let (pool, _g, _me, check, _t) = world().await;
    let (_ad, ad_port) = open_port().await;
    let placeholder = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw_port = placeholder.local_addr().unwrap().port();
    drop(placeholder);
    let peer = Uuid::new_v4();
    replica(&pool, peer, gw_port, ad_port).await;
    assert_eq!(check.pass().await, 1);
    assert_eq!(gauge("gateway"), Some(0.0));
    let _back = TcpListener::bind(("127.0.0.1", gw_port)).await.unwrap();
    assert_eq!(check.pass().await, 0);
    assert_eq!(gauge("gateway"), Some(1.0));
    assert!(
        log_text()
            .lines()
            .any(|l| l.contains(&format!("peer={peer}")) && l.contains("reachable again")),
        "{}",
        log_text()
    );
}

#[tokio::test]
async fn no_alive_peer_clears_the_gauges() {
    let _s = SERIAL.lock().await;
    let (pool, _g, _me, check, _t) = world().await;
    assert_eq!(check.pass().await, 0);
    assert_eq!(
        (gauge("gateway"), gauge("admin")),
        (None, None),
        "no peer, no sample"
    );
    let (_gw, gw_port) = open_port().await;
    let (_ad, ad_port) = open_port().await;
    let peer = Uuid::new_v4();
    replica(&pool, peer, gw_port, ad_port).await;
    check.pass().await;
    assert_eq!(gauge("gateway"), Some(1.0));
    ci::mark_stopped(&pool, peer).await.unwrap();
    assert_eq!(check.pass().await, 0);
    assert_eq!(
        (gauge("gateway"), gauge("admin")),
        (None, None),
        "the peer left: cleared"
    );
}

#[tokio::test]
async fn a_dead_peer_row_is_not_checked() {
    let _s = SERIAL.lock().await;
    let (pool, _g, _me, check, _t) = world().await;
    let (_gw, gw_port) = open_port().await;
    let (_ad, ad_port) = open_port().await;
    // The dead row has the lowest id and closed ports; the live one is reachable. Only the live one counts.
    let mut ids = [Uuid::new_v4(), Uuid::new_v4()];
    ids.sort();
    replica(&pool, ids[0], closed_port().await, closed_port().await).await;
    replica(&pool, ids[1], gw_port, ad_port).await;
    ci::mark_stopped(&pool, ids[0]).await.unwrap();
    assert_eq!(check.pass().await, 0);
    assert_eq!((gauge("gateway"), gauge("admin")), (Some(1.0), Some(1.0)));
}

#[tokio::test]
async fn the_lowest_id_is_the_one_checked() {
    let _s = SERIAL.lock().await;
    let (pool, _g, _me, check, _t) = world().await;
    let (_gw, gw_port) = open_port().await;
    let (_ad, ad_port) = open_port().await;
    let mut ids = [Uuid::new_v4(), Uuid::new_v4()];
    ids.sort();
    replica(&pool, ids[0], gw_port, ad_port).await;
    replica(&pool, ids[1], closed_port().await, closed_port().await).await;
    assert_eq!(check.pass().await, 0, "the higher id is not looked at");
    assert_eq!((gauge("gateway"), gauge("admin")), (Some(1.0), Some(1.0)));
}

#[tokio::test]
async fn the_check_never_stops_the_process_on_failure() {
    let _s = SERIAL.lock().await;
    let (pool, _g, _me, check, _t) = world().await;
    replica(
        &pool,
        Uuid::new_v4(),
        closed_port().await,
        closed_port().await,
    )
    .await;
    assert_eq!(check.pass().await, 2, "both unreachable: counted, returned");
    assert_eq!(check.pass().await, 2, "and again: no panic, no exit");
    // A database that cannot be read is a logged pass too, not a panic.
    pool.close().await;
    assert_eq!(check.pass().await, 0);
}

#[test]
fn loop_classes_pin_peer_check() {
    let class = LOOP_CLASSES
        .iter()
        .find(|(n, _)| *n == "peer_check")
        .map(|(_, c)| *c);
    assert_eq!(class, Some(LoopClass::PerReplica));
    assert!(CONDITIONAL_LOOP_NAMES.contains(&"peer_check"));
}

#[test]
fn peer_series_exist_with_help_and_type_lines() {
    let mut out = String::new();
    kubeclaw_coordinator::peer_check::render(&mut out);
    assert!(out.contains("# HELP kubeclaw_peer_reachable "), "{out}");
    assert!(
        out.contains("# TYPE kubeclaw_peer_reachable gauge\n"),
        "{out}"
    );
    // The whole endpoint carries it too.
    let mut all = String::new();
    kubeclaw_coordinator::gateway::metrics::render(&mut all);
    assert!(
        all.contains("# TYPE kubeclaw_peer_reachable gauge\n"),
        "{all}"
    );
}

const RUNNING: &str = "kubeclaw_loop_running{loop=\"peer_check\"}";
const START: std::time::Duration = std::time::Duration::from_secs(60);

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn single_mode_never_starts_the_peer_check() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let mut single = Coordinator::launch(&url, &[]);
    single.wait_ready(START);
    // The metrics endpoint must answer, or the absence below proves nothing.
    let deadline = std::time::Instant::now() + START;
    while single
        .metric("kubeclaw_loop_running{loop=\"retention\"}")
        .is_none()
    {
        assert!(
            std::time::Instant::now() < deadline,
            "metrics never came up\n{}",
            single.log()
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(
        single.metric(RUNNING).is_none(),
        "single mode ran the peer check\n{}",
        single.log()
    );
    // Switching modes is a full stop (HA-D6): the active replica waits while a single-mode one is alive.
    single.sigterm();
    single.wait_exit(START);
    let mut active =
        Coordinator::launch_active_with(&url, &[("KUBECLAW_COORDINATOR_LEADER_POLL_MS", "500")]);
    active.wait_ready(START);
    let deadline = std::time::Instant::now() + START;
    while active.metric(RUNNING) != Some(1.0) {
        assert!(
            std::time::Instant::now() < deadline,
            "active mode never ran it\n{}",
            active.log()
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}
