//! Integration: the Rust data plane's own health listener (`KUBECLAW_BROKER_HEALTH_BIND`). The kubelet's probes target it,
//! so a proxy port at its connection cap can never fail one.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kubeclaw_broker::envoy::testkit::{reserve_port, ReservedPort};

struct Broker {
    child: Child,
    addr: String,
    health: String,
    /// The ports the broker was given, held until it is killed (after `drop`).
    _ports: [ReservedPort; 3],
    _dir: tempfile::TempDir,
}

impl Drop for Broker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One `GET path` with `Connection: close`; the whole response, or `None` when the connection fails.
fn get(addr: &str, path: &str) -> Option<String> {
    let mut s = TcpStream::connect(addr).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    s.write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").as_bytes())
        .ok()?;
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    Some(out)
}

fn spawn(dir: &tempfile::TempDir, addr: &str, health: &str, internal: &str) -> Child {
    let catalog = dir.path().join("catalog.json");
    std::fs::write(&catalog, r#"{"entries":[]}"#).unwrap();
    let keyring = dir.path().join("keyring.json");
    if !keyring.exists() {
        let init = Command::new(env!("CARGO_BIN_EXE_kubeclaw-broker"))
            .arg("init-keyring")
            .arg(&keyring)
            .output()
            .unwrap();
        assert!(init.status.success(), "init-keyring failed");
    }
    Command::new(env!("CARGO_BIN_EXE_kubeclaw-broker"))
        .env("KUBECLAW_CATALOG_PATH", &catalog)
        .env("KUBECLAW_KEYRING_PATH", &keyring)
        .env("KUBECLAW_SECRETS_DIR", dir.path())
        .env("KUBECLAW_BROKER_BIND", addr)
        .env("KUBECLAW_BROKER_HEALTH_BIND", health)
        .env("KUBECLAW_INTERNAL_LISTEN", internal)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn kubeclaw-broker")
}

fn start_broker() -> Broker {
    let dir = tempfile::tempdir().unwrap();
    let ports = [reserve_port(), reserve_port(), reserve_port()];
    let [addr, health, internal] = ports.each_ref().map(|r| r.addr().to_string());
    let child = spawn(&dir, &addr, &health, &internal);
    let mut b = Broker {
        child,
        addr,
        health,
        _ports: ports,
        _dir: dir,
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if get(&b.addr, "/keys").is_some_and(|r| r.starts_with("HTTP/1.1 200")) {
            return b;
        }
        if let Some(st) = b.child.try_wait().unwrap() {
            panic!("broker exited during startup: {st}");
        }
        assert!(Instant::now() < deadline, "broker never started serving");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn the_rust_plane_serves_healthz_on_its_own_port() {
    let b = start_broker();
    let r = get(&b.health, "/healthz").expect("the health port answers");
    assert!(r.starts_with("HTTP/1.1 200"), "{r}");
    assert!(r.ends_with("ok"), "{r}");
    // Nothing but /healthz is served there.
    let other = get(&b.health, "/keys").unwrap();
    assert!(other.starts_with("HTTP/1.1 404"), "{other}");
    // The proxy port keeps its own /healthz (the Envoy loopback router and tests use it).
    let r = get(&b.addr, "/healthz").unwrap();
    assert!(r.starts_with("HTTP/1.1 200"), "{r}");
}

#[test]
fn a_clash_on_the_health_port_is_a_startup_error_naming_the_variable() {
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let health = taken.local_addr().unwrap().to_string();
    let dir = tempfile::tempdir().unwrap();
    let (addr, internal) = (reserve_port(), reserve_port());
    let mut child = spawn(
        &dir,
        &addr.addr().to_string(),
        &health,
        &internal.addr().to_string(),
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("a clash on the health port did not end the broker");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut err = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    assert!(!status.success(), "exit {status}");
    assert!(err.contains("KUBECLAW_BROKER_HEALTH_BIND"), "{err}");
}

#[test]
fn an_unparsable_health_bind_is_a_startup_error_naming_the_variable() {
    let dir = tempfile::tempdir().unwrap();
    let (addr, internal) = (reserve_port(), reserve_port());
    let mut child = spawn(
        &dir,
        &addr.addr().to_string(),
        "not-an-address",
        &internal.addr().to_string(),
    );
    let st = child.wait().unwrap();
    let mut err = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    assert!(!st.success(), "exit {st}");
    assert!(err.contains("KUBECLAW_BROKER_HEALTH_BIND"), "{err}");
}

/// Drives the accept loop at a cap of two with both slots held, and a health router on its own listener: the probe
/// answers, the third proxy connection does not.
#[tokio::test]
async fn the_health_port_answers_while_the_proxy_port_is_at_its_cap() {
    use kubeclaw_broker::catalog::Catalog;
    let internal: Vec<ipnet::Ipv4Net> = vec![];
    let catalog = Catalog { entries: vec![] }
        .into_servable(&internal, None)
        .unwrap();
    let limits = kubeclaw_broker::Limits {
        conn_cap: 2,
        ..kubeclaw_broker::Limits::default()
    };
    let proxy: SocketAddr = kubeclaw_broker::connect::spawn_test_broker_limited(
        catalog,
        kubeclaw_broker::token::KeyRing::generate("k1"),
        &limits,
    )
    .await;
    let health_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let health = health_listener.local_addr().unwrap();
    let app = kubeclaw_broker::envoy::serve::health_router(Arc::new(AtomicBool::new(true)));
    tokio::spawn(async move {
        let _ = axum::serve(health_listener, app).await;
    });
    // Two connections that stay open fill the proxy port's slots.
    let _held: Vec<_> = {
        let mut v = Vec::new();
        for _ in 0..2 {
            v.push(tokio::net::TcpStream::connect(proxy).await.unwrap());
        }
        v
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    // The proxy port is full: a request on a further connection is not answered.
    let third = tokio::task::spawn_blocking(move || {
        let mut s = TcpStream::connect(proxy).unwrap();
        s.set_read_timeout(Some(Duration::from_millis(800)))
            .unwrap();
        let _ = s.write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
        let mut buf = [0u8; 64];
        s.read(&mut buf).is_err_and(|e| {
            matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            )
        })
    })
    .await
    .unwrap();
    assert!(third, "the proxy port is at its cap and answers nothing");
    let r = tokio::task::spawn_blocking(move || get(&health.to_string(), "/healthz"))
        .await
        .unwrap()
        .expect("the health port answers");
    assert!(r.starts_with("HTTP/1.1 200"), "{r}");
}

#[test]
fn the_health_listener_stops_on_sigterm_with_the_rest() {
    let mut b = start_broker();
    assert!(get(&b.health, "/healthz")
        .unwrap()
        .starts_with("HTTP/1.1 200"));
    assert_eq!(unsafe { libc::kill(b.child.id() as i32, libc::SIGTERM) }, 0);
    let deadline = Instant::now() + Duration::from_secs(10);
    let st = loop {
        if let Some(st) = b.child.try_wait().unwrap() {
            break st;
        }
        assert!(
            Instant::now() < deadline,
            "the broker did not exit after SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(st.success(), "expected exit 0, got {st}");
    assert!(
        TcpStream::connect(&b.health).is_err(),
        "the health port is closed"
    );
}
