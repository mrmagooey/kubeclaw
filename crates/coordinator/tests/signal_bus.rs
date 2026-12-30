//! The signal bus against a real Postgres (HA R6): delivery on commit, reconnect with one resync per subscriber, the poll under an
//! outage. Process-global metrics and loop names are serialised by `SERIAL` and asserted as deltas.

use std::time::{Duration, Instant};

use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_coordinator::signal_bus::{
    CancelTopic, QueueTopic, RegistryTopic, SignalBus, Subscription, Topic, Wake,
};
use kubeclaw_store::signal::{self, Channel, APPLICATION_NAME};
use kubeclaw_test_support::ports::reserve_port;
use sqlx::PgPool;

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const POLL: Duration = Duration::from_millis(500);

async fn until<F, Fut>(what: &str, mut f: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = Instant::now() + Duration::from_secs(30);
    while !f().await {
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn scrape() -> String {
    kubeclaw_coordinator::metrics::render_all()
}

fn series(name: &str) -> f64 {
    scrape()
        .lines()
        .find_map(|l| l.strip_prefix(name).and_then(|r| r.strip_prefix(' ')))
        .unwrap_or_else(|| panic!("no series {name}"))
        .parse()
        .unwrap()
}

fn reconnects() -> f64 {
    series("kubeclaw_signal_bus_reconnects_total")
}

async fn backends(pool: &PgPool) -> Vec<i32> {
    sqlx::query_scalar(
        "SELECT pid FROM pg_stat_activity WHERE application_name = $1 AND pid <> pg_backend_pid()",
    )
    .bind(APPLICATION_NAME)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Waits for the next wake that is not a poll tick.
async fn next_wake<T: Topic>(s: &mut Subscription<T>) -> Wake<T::Payload> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match s.wait(POLL).await {
            Wake::Poll => assert!(Instant::now() < deadline, "no wake"),
            w => return w,
        }
    }
}

async fn start(
    url: &str,
) -> (
    std::sync::Arc<SignalBus>,
    kubeclaw_broker::shutdown::Trigger,
) {
    let (trigger, shutdown) = Shutdown::channel();
    let bus = SignalBus::new();
    bus.spawn(url.to_string(), shutdown);
    (bus, trigger)
}

#[tokio::test]
async fn a_notify_in_a_committed_transaction_reaches_a_subscriber() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = PgPool::connect(&url).await.unwrap();
    let (bus, _trigger) = start(&url).await;
    let mut sub = bus.subscribe::<QueueTopic>();
    // The first connect is the subscription's first wake: a notify before it would be lost, so the consumer re-reads.
    assert_eq!(next_wake(&mut sub).await, Wake::Resync);
    assert!(bus.connected());
    let mut tx = pool.begin().await.unwrap();
    signal::notify(&mut tx, Channel::Queue, "hash-1")
        .await
        .unwrap();
    assert_eq!(
        sub.wait(POLL).await,
        Wake::Poll,
        "nothing is delivered before the commit"
    );
    tx.commit().await.unwrap();
    assert_eq!(
        next_wake(&mut sub).await,
        Wake::Signal("hash-1".to_string())
    );
}

#[tokio::test]
async fn the_first_connect_is_not_counted_as_a_reconnect() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let before = reconnects();
    let (bus, _trigger) = start(&url).await;
    until("connected", || async { bus.connected() }).await;
    assert_eq!(series("kubeclaw_signal_bus_connected"), 1.0);
    assert_eq!(reconnects(), before);
}

#[tokio::test]
async fn a_killed_listener_connection_is_reopened_and_every_subscriber_resyncs_once() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = PgPool::connect(&url).await.unwrap();
    let before = reconnects();
    let (bus, _trigger) = start(&url).await;
    let mut registry = bus.subscribe::<RegistryTopic>();
    let mut cancel = bus.subscribe::<CancelTopic>();
    let mut queue = bus.subscribe::<QueueTopic>();
    // the first connect's epoch
    assert_eq!(next_wake(&mut registry).await, Wake::Resync);
    assert_eq!(next_wake(&mut cancel).await, Wake::Resync);
    assert_eq!(next_wake(&mut queue).await, Wake::Resync);
    let pids = backends(&pool).await;
    assert_eq!(pids.len(), 1, "one dedicated LISTEN backend: {pids:?}");
    sqlx::query("SELECT pg_terminate_backend($1)")
        .bind(pids[0])
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(next_wake(&mut registry).await, Wake::Resync);
    assert_eq!(next_wake(&mut cancel).await, Wake::Resync);
    assert_eq!(next_wake(&mut queue).await, Wake::Resync);
    until("connected again", || async {
        bus.connected() && series("kubeclaw_signal_bus_connected") == 1.0
    })
    .await;
    assert_eq!(reconnects(), before + 1.0);
    // exactly one each: the next wake is the poll
    assert_eq!(registry.wait(POLL).await, Wake::Poll);
    assert_eq!(cancel.wait(POLL).await, Wake::Poll);
    // and signals flow again
    let mut conn = pool.acquire().await.unwrap();
    signal::notify(&mut conn, Channel::Registry, "9")
        .await
        .unwrap();
    assert_eq!(next_wake(&mut registry).await, Wake::Signal(9));
}

/// A TCP forwarder to the real database; aborting the returned set kills the listener and every stream through it.
async fn forward(port: u16, to: String) -> tokio::task::JoinSet<()> {
    let l = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .unwrap();
    let mut set = tokio::task::JoinSet::new();
    set.spawn(async move {
        let mut streams = tokio::task::JoinSet::new();
        loop {
            let Ok((mut a, _)) = l.accept().await else {
                return;
            };
            let to = to.clone();
            streams.spawn(async move {
                if let Ok(mut b) = tokio::net::TcpStream::connect(to).await {
                    let _ = tokio::io::copy_bidirectional(&mut a, &mut b).await;
                }
            });
        }
    });
    set
}

#[tokio::test]
async fn a_database_outage_leaves_the_poll_working() {
    let _s = SERIAL.lock().await;
    let (real_url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let real: sqlx::postgres::PgConnectOptions = real_url.parse().unwrap();
    let real_addr = format!("{}:{}", real.get_host(), real.get_port());
    // A port that refuses connections now and is served later; held for the whole test so nothing else can take it.
    let reserved = reserve_port();
    let port = reserved.port;
    let url = real_url.replace(&real_addr, &format!("127.0.0.1:{port}"));
    let failed = |s: &str| {
        s.lines()
            .find_map(|l| {
                l.strip_prefix("kubeclaw_loop_passes_total{loop=\"signal_bus\",result=\"failed\"} ")
            })
            .map_or(0.0, |v| v.parse::<f64>().unwrap())
    };
    let failed_before = failed(&scrape());
    let (bus, _trigger) = start(&url).await;
    let mut sub = bus.subscribe::<QueueTopic>();
    until("a failed pass", || async {
        failed(&scrape()) > failed_before
    })
    .await;
    assert!(!bus.connected());
    assert_eq!(series("kubeclaw_signal_bus_connected"), 0.0);
    let started = tokio::time::Instant::now();
    assert_eq!(sub.wait(POLL).await, Wake::Poll);
    assert!(started.elapsed() >= POLL);
    let _proxy = forward(port, real_addr).await;
    until("connected after the address is valid", || async {
        bus.connected()
    })
    .await;
    assert_eq!(next_wake(&mut sub).await, Wake::Resync);
}

#[tokio::test]
async fn a_cut_established_connection_degrades_to_the_poll_and_recovers_with_a_resync() {
    let _s = SERIAL.lock().await;
    let (real_url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let real: sqlx::postgres::PgConnectOptions = real_url.parse().unwrap();
    let real_addr = format!("{}:{}", real.get_host(), real.get_port());
    // Held for the whole test: the forwarder binds it twice, and nothing else may take it in between.
    let reserved = reserve_port();
    let port = reserved.port;
    let url = real_url.replace(&real_addr, &format!("127.0.0.1:{port}"));
    let mut proxy = forward(port, real_addr.clone()).await;
    let before = reconnects();
    let (bus, _trigger) = start(&url).await;
    let mut sub = bus.subscribe::<QueueTopic>();
    assert_eq!(next_wake(&mut sub).await, Wake::Resync);
    assert!(bus.connected());
    // Cut the link: the listener's stream dies with the forwarder (abort drops the accept task, which aborts its streams).
    proxy.abort_all();
    while proxy.join_next().await.is_some() {}
    until("disconnected", || async { !bus.connected() }).await;
    assert_eq!(series("kubeclaw_signal_bus_connected"), 0.0);
    assert_eq!(sub.wait(POLL).await, Wake::Poll);
    let _proxy = forward(port, real_addr).await;
    assert_eq!(next_wake(&mut sub).await, Wake::Resync);
    until("connected again", || async { bus.connected() }).await;
    assert_eq!(reconnects(), before + 1.0);
}

// ---- the LISTEN round-trip probe (HA R11, Task 13) ----

use kubeclaw_coordinator::signal_bus::{ping_payload, wait_for_ping, Probe};
use uuid::Uuid;

fn probe_failures() -> f64 {
    series("kubeclaw_signal_bus_probe_failures_total")
}

fn roundtrip() -> f64 {
    series("kubeclaw_signal_bus_probe_roundtrip_seconds")
}

fn fast_probe(pool: &PgPool) -> Probe {
    let mut probe = Probe::new(pool.clone(), Uuid::new_v4());
    probe.every = Duration::from_millis(100);
    probe.deadline = Duration::from_secs(5);
    probe
}

#[test]
fn ping_is_in_channel_all_and_its_payload_fits() {
    assert!(Channel::ALL.contains(&Channel::Ping));
    assert_eq!(Channel::ALL.len(), 9);
    assert_eq!(Channel::Ping.name(), "kc_ping");
    assert_eq!(Channel::parse("kc_ping"), Some(Channel::Ping));
    let payload = ping_payload(Uuid::new_v4(), u64::MAX);
    assert!(payload.len() <= signal::MAX_PAYLOAD, "{payload}");
}

#[tokio::test]
async fn a_probe_roundtrip_sets_the_gauge() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = PgPool::connect(&url).await.unwrap();
    let before = roundtrip();
    let failures = probe_failures();
    let (trigger, shutdown) = Shutdown::channel();
    let bus = SignalBus::new();
    bus.spawn(url.clone(), shutdown.clone());
    bus.spawn_probe(fast_probe(&pool), shutdown);
    until("a round trip is measured", || async {
        roundtrip() != before && roundtrip() > 0.0
    })
    .await;
    assert_eq!(probe_failures(), failures);
    drop(trigger);
}

#[tokio::test]
async fn a_listener_that_stops_receiving_is_rebuilt_by_the_probe() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = PgPool::connect(&url).await.unwrap();
    let (trigger, shutdown) = Shutdown::channel();
    let bus = SignalBus::new();
    let mut queue = bus.subscribe::<QueueTopic>();
    bus.spawn(url.clone(), shutdown.clone());
    assert_eq!(next_wake(&mut queue).await, Wake::Resync);
    let mut probe = fast_probe(&pool);
    // Held back until the listener has been silenced: the probe runs only afterwards, so the first one must miss.
    probe.deadline = Duration::from_millis(300);
    let failures = probe_failures();
    let reconnected = reconnects();
    bus.unlisten_all().await;
    bus.spawn_probe(probe, shutdown);
    until("the miss is counted", || async {
        probe_failures() > failures
    })
    .await;
    // The rebuild resyncs every subscriber and listens again: a notify now arrives.
    assert_eq!(next_wake(&mut queue).await, Wake::Resync);
    assert!(reconnects() > reconnected);
    let mut conn = pool.acquire().await.unwrap();
    signal::notify(&mut conn, Channel::Queue, "after-rebuild")
        .await
        .unwrap();
    assert_eq!(
        next_wake(&mut queue).await,
        Wake::Signal("after-rebuild".to_string())
    );
    drop(trigger);
}

/// Virtual time, no database: only the matching `<instance>:<seq>` counts as the answer.
#[tokio::test(start_paused = true)]
async fn another_replicas_ping_is_ignored() {
    let me = Uuid::new_v4();
    let other = Uuid::new_v4();
    let bus = SignalBus::new();
    let mut rx = bus.ping_receiver();
    bus.publish(Channel::Ping, &ping_payload(other, 1));
    bus.publish(Channel::Ping, &ping_payload(me, 2));
    assert!(
        !wait_for_ping(&mut rx, me, 1, Duration::from_secs(10)).await,
        "a foreign ping and a stale sequence of mine are no answer"
    );
    bus.publish(Channel::Ping, &ping_payload(me, 3));
    assert!(wait_for_ping(&mut rx, me, 3, Duration::from_secs(10)).await);
}

/// A probe that cannot send (the only pool connection is held) is a send failure, not a deaf listener: no miss, no rebuild.
#[tokio::test]
async fn a_probe_that_cannot_send_does_not_rebuild_the_listener() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_millis(200))
        .connect(&url)
        .await
        .unwrap();
    let held = pool.acquire().await.unwrap();
    let (trigger, shutdown) = Shutdown::channel();
    let bus = SignalBus::new();
    let mut queue = bus.subscribe::<QueueTopic>();
    bus.spawn(url.clone(), shutdown.clone());
    assert_eq!(next_wake(&mut queue).await, Wake::Resync);
    let (failures, reconnected) = (probe_failures(), reconnects());
    let send_failures = series("kubeclaw_signal_bus_probe_send_failures_total");
    let mut probe = fast_probe(&pool);
    // One probe only: the next would be an hour away.
    probe.every = Duration::from_secs(3600);
    probe.deadline = Duration::from_secs(5);
    bus.spawn_probe(probe, shutdown);
    until("the send failure is counted", || async {
        series("kubeclaw_signal_bus_probe_send_failures_total") > send_failures
    })
    .await;
    assert_eq!(
        series("kubeclaw_signal_bus_probe_send_failures_total"),
        send_failures + 1.0
    );
    assert_eq!(probe_failures(), failures);
    assert_eq!(reconnects(), reconnected);
    assert_eq!(queue.wait(POLL).await, Wake::Poll, "no resync was issued");
    drop(held);
    drop(trigger);
}
