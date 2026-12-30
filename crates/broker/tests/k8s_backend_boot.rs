//! The SHIPPED binary with `KUBECLAW_SECRET_BACKEND=kubernetes` builds its kube client (rustls
//! TLS stack included) in a process where nothing installed a crypto provider, and still
//! boots and serves. Green unit tests do not prove this: a provider ambiguity only panics when
//! a `ClientConfig` is built inside the real binary (see PROJECT-STATE, "workspace tests mask
//! startup panics"). A cluster that cannot be configured must exit 1 with a message, never panic
//! (exit 101).

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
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

fn prepare(dir: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let catalog = dir.join("catalog.json");
    std::fs::write(&catalog, r#"{"entries":[]}"#).unwrap();
    let keyring = dir.join("keyring.json");
    let init = Command::new(env!("CARGO_BIN_EXE_kubeclaw-broker"))
        .arg("init-keyring")
        .arg(&keyring)
        .output()
        .unwrap();
    assert!(init.status.success(), "init-keyring failed");
    (catalog, keyring)
}

/// A broker command listening on `ports[0]` (the main listener) and `ports[1]` (the internal one).
fn command(dir: &Path, ports: &[ReservedPort; 2]) -> Command {
    let (catalog, keyring) = prepare(dir);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kubeclaw-broker"));
    cmd.env("KUBECLAW_CATALOG_PATH", &catalog)
        .env("KUBECLAW_KEYRING_PATH", &keyring)
        .env("KUBECLAW_SECRETS_DIR", dir)
        .env("KUBECLAW_BROKER_BIND", ports[0].addr().to_string())
        .env("KUBECLAW_BROKER_HEALTH_BIND", "127.0.0.1:0")
        // Required at startup once the backend is not `file` (spec §4.4); any valid CIDR list.
        .env("KUBECLAW_INTERNAL_RANGES", "10.244.0.0/16,10.96.0.0/12")
        // Task 4 adds a second listener; keep parallel test binaries off the fixed 8444.
        .env("KUBECLAW_INTERNAL_LISTEN", ports[1].addr().to_string())
        .env("KUBECLAW_SECRET_BACKEND", "kubernetes")
        .env("HOME", dir)
        .env_remove("KUBERNETES_SERVICE_HOST")
        .env_remove("KUBERNETES_SERVICE_PORT");
    cmd
}

fn write_kubeconfig(dir: &Path, server: &str) -> std::path::PathBuf {
    let path = dir.join("kubeconfig");
    std::fs::write(
        &path,
        format!(
            "apiVersion: v1\nkind: Config\nclusters:\n- name: c\n  cluster:\n    server: {server}\n\
             contexts:\n- name: x\n  context:\n    cluster: c\n    user: u\ncurrent-context: x\n\
             users:\n- name: u\n  user:\n    token: not-a-real-token\n"
        ),
    )
    .unwrap();
    path
}

#[test]
fn the_binary_boots_and_serves_with_a_kubernetes_client_and_no_installed_provider() {
    let dir = tempfile::tempdir().unwrap();
    let ports = [reserve_port(), reserve_port()];
    // An apiserver nobody listens on: building the client must not call it.
    let kubeconfig = write_kubeconfig(dir.path(), "http://127.0.0.1:1");
    let child = command(dir.path(), &ports)
        .env("KUBECONFIG", &kubeconfig)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn kubeclaw-broker");
    let mut b = Broker {
        child,
        addr: ports[0].addr().to_string(),
        _ports: ports,
        _dir: dir,
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(mut s) = TcpStream::connect(&b.addr) {
            let _ = s.write_all(b"GET /keys HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
            let mut out = String::new();
            let _ = s.read_to_string(&mut out);
            if out.starts_with("HTTP/1.1 200") {
                return;
            }
        }
        if let Some(st) = b.child.try_wait().unwrap() {
            panic!("broker exited during startup: {st} (101 means a panic, e.g. rustls provider ambiguity)");
        }
        assert!(Instant::now() < deadline, "broker never started serving");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn an_unconfigurable_cluster_exits_one_with_a_message_never_a_panic() {
    let dir = tempfile::tempdir().unwrap();
    let ports = [reserve_port(), reserve_port()];
    let out = command(dir.path(), &ports)
        .env("KUBECONFIG", dir.path().join("does-not-exist"))
        .output()
        .expect("run kubeclaw-broker");
    assert_eq!(
        out.status.code(),
        Some(1),
        "expected a clean error exit (1), got {:?}; stderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("Kubernetes client"), "stderr was: {stderr}");
}
