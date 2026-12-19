//! Dropping a `PlaneHandle` ends the pipes the broker spawned after a CONNECT upgrade.

use conformance_egress::client::connect_via;
use conformance_egress::fixtures::{local_ip, tunnel_entry, Fixtures};
use conformance_egress::{serial, DataPlane, RustPlane, WAIT};
use tokio::io::AsyncReadExt;

#[tokio::test(flavor = "multi_thread")]
async fn dropping_the_handle_closes_the_upstream_side_of_a_tunnel() {
    let _serial = serial().await;
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, mut rx) = tokio::sync::oneshot::channel::<bool>();
    tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 16];
        // EOF (0) or a reset both mean the broker let go of the upstream socket.
        let closed = matches!(s.read(&mut buf).await, Ok(0) | Err(_));
        let _ = tx.send(closed);
    });
    let mut fx = Fixtures::new();
    fx.entries
        .push(tunnel_entry("tun-teardown", &local_ip().to_string(), port));
    let ip = std::net::IpAddr::V4(local_ip());
    fx.resolver.set(&ip.to_string(), &[ip]);
    let token = fx.tunnel_token("job-1", "user:alice", &["tun-teardown"]);
    let handle = RustPlane::new().start(fx).await.expect("plane starts");
    let authority = format!("{}:{port}", local_ip());
    let reply = connect_via(handle.workload, &authority, &[("x-kubeclaw-token", &token)])
        .await
        .expect("connect");
    assert_eq!(reply.status, 200);
    // Positive control: while the plane lives the upstream is not closed.
    assert!(rx.try_recv().is_err(), "upstream closed before teardown");
    drop(handle);
    let closed = tokio::time::timeout(WAIT, rx)
        .await
        .expect("upstream saw no EOF within WAIT")
        .unwrap();
    assert!(closed);
    drop(reply);
}
