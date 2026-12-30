//! The real `kubeclaw-broker` binary and `KUBECLAW_BROKER_METRICS_BIND`: off by default, on when set, a startup error when
//! invalid.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use kubeclaw_broker::envoy::testkit::{reserve_port, ReservedPort};

struct Broker {
    child: Child,
    addr: String,
    /// The ports the broker was given, held until it is killed (after `drop`).
    _ports: [ReservedPort; 2],
    _dir: tempfile::TempDir,
}

impl Drop for Broker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn(metrics_bind: Option<&str>) -> Broker {
    let dir = tempfile::tempdir().unwrap();
    let catalog = dir.path().join("catalog.json");
    std::fs::write(&catalog, r#"{"entries":[]}"#).unwrap();
    let keyring = dir.path().join("keyring.json");
    let init = Command::new(env!("CARGO_BIN_EXE_kubeclaw-broker")).arg("init-keyring").arg(&keyring).output().unwrap();
    assert!(init.status.success());
    let ports = [reserve_port(), reserve_port()];
    let addr = ports[0].addr().to_string();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kubeclaw-broker"));
    cmd.env("KUBECLAW_CATALOG_PATH", &catalog)
        .env("KUBECLAW_KEYRING_PATH", &keyring)
        .env("KUBECLAW_SECRETS_DIR", dir.path())
        .env("KUBECLAW_BROKER_BIND", &addr)
        .env("KUBECLAW_BROKER_HEALTH_BIND", "127.0.0.1:0")
        .env("KUBECLAW_INTERNAL_LISTEN", ports[1].addr().to_string())
        .env_remove("KUBECLAW_BROKER_METRICS_BIND")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(v) = metrics_bind {
        cmd.env("KUBECLAW_BROKER_METRICS_BIND", v);
    }
    Broker { child: cmd.spawn().unwrap(), addr, _ports: ports, _dir: dir }
}

fn http(addr: &str, request: &str) -> Option<String> {
    let mut s = TcpStream::connect(addr).ok()?;
    s.write_all(request.as_bytes()).ok()?;
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    Some(out)
}

fn wait_serving(b: &mut Broker) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if http(&b.addr, "GET /keys HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").is_some_and(|o| o.starts_with("HTTP/1.1 200")) {
            return;
        }
        assert!(b.child.try_wait().unwrap().is_none(), "broker exited during startup");
        assert!(Instant::now() < deadline, "broker never started serving");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn the_metrics_listener_serves_when_the_variable_is_set() {
    let reserved = reserve_port();
    let bind = reserved.addr().to_string();
    let mut b = spawn(Some(&bind));
    wait_serving(&mut b);
    let deadline = Instant::now() + Duration::from_secs(10);
    let get = loop {
        if let Some(o) = http(&bind, "GET /metrics HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n") {
            break o;
        }
        assert!(Instant::now() < deadline, "metrics listener never answered");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(get.starts_with("HTTP/1.1 200"), "{get}");
    assert!(get.contains("# TYPE kubeclaw_broker_requests_total counter"), "{get}");
    let post = http(&bind, "POST /metrics HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
    assert!(post.starts_with("HTTP/1.1 405"), "{post}");
    let health = http(&bind, "GET /healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").unwrap();
    assert!(health.starts_with("HTTP/1.1 404"), "{health}");
    // The workload listener does not serve /metrics.
    let main = http(&b.addr, "GET /metrics HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").unwrap();
    assert!(!main.contains("kubeclaw_broker_requests_total"), "{main}");
}

#[test]
fn no_listener_without_the_variable_and_none_when_empty() {
    for v in [None, Some("")] {
        let mut b = spawn(v);
        wait_serving(&mut b);
        // Terminate and read what it logged: no metrics listener line.
        let _ = b.child.kill();
        let mut log = String::new();
        b.child.stdout.take().unwrap().read_to_string(&mut log).unwrap();
        b.child.stderr.take().unwrap().read_to_string(&mut log).unwrap();
        assert!(log.contains("kubeclaw-broker listening on"), "{v:?}: {log}");
        assert!(!log.contains("metrics"), "{v:?}: {log}");
    }
}

#[test]
fn an_invalid_value_fails_startup_naming_the_variable() {
    let mut b = spawn(Some("not-an-address"));
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(st) = b.child.try_wait().unwrap() {
            break st;
        }
        assert!(Instant::now() < deadline, "broker did not exit");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(!status.success());
    let mut err = String::new();
    b.child.stderr.take().unwrap().read_to_string(&mut err).unwrap();
    assert!(err.contains("KUBECLAW_BROKER_METRICS_BIND"), "{err}");
}
