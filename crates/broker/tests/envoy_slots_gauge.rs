//! `kubeclaw_broker_tunnels_active` follows Envoy-plane slots (N3 task 4). Own test binary: the gauge is
//! process-global, so no other test may touch it concurrently.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kubeclaw_broker::connect::TunnelConcurrency;
use kubeclaw_broker::decision::{CapKind, Route};
use kubeclaw_broker::envoy::slots::{SlotBook, SlotInfo};

fn active() -> f64 {
    kubeclaw_broker::metrics::render_all()
        .lines()
        .find(|l| l.starts_with("kubeclaw_broker_tunnels_active "))
        .and_then(|l| l.rsplit(' ').next())
        .and_then(|v| v.parse().ok())
        .expect("gauge line")
}

fn info(n: u8, kind: CapKind, route: Route) -> SlotInfo {
    SlotInfo {
        id: [n; 16],
        entry: "e".into(),
        kind: Some(kind),
        key: "e".into(),
        route,
        principal: "p".into(),
        workload: "w".into(),
        turn: None,
        scope_root: String::new(),
        audit: Default::default(),
    }
}

#[test]
fn gauge_counts_connect_slots_not_websockets_and_falls_on_release_and_expiry() {
    let now = Arc::new(Mutex::new(Instant::now()));
    let c = now.clone();
    let book = SlotBook::new(move || *c.lock().unwrap(), Duration::from_secs(6));
    let cc = Arc::new(TunnelConcurrency::default());
    let base = active();
    let tunnel = info(1, CapKind::Tunnel, Route::Tunnel);
    let ws = info(2, CapKind::WebSocket, Route::WebSocket);
    book.adopt(&tunnel, &cc, 1);
    book.adopt(&ws, &cc, 1);
    assert_eq!(active(), base + 1.0);
    book.release(&tunnel.id);
    assert_eq!(active(), base);
    book.adopt(&info(3, CapKind::Tunnel, Route::Tunnel), &cc, 1);
    assert_eq!(active(), base + 1.0);
    *now.lock().unwrap() += Duration::from_secs(6);
    assert_eq!(book.expire(), 2);
    assert_eq!(active(), base);
}
