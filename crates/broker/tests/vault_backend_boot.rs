//! The SHIPPED binary with `KUBECLAW_SECRET_BACKEND=vault`: boots and serves even when Vault is
//! down (login is lazy; a down Vault is a per-request 503, not a crash loop), builds its rustls
//! HTTP client with no installed crypto provider, and exits 1 (never panics) on bad config.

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

/// A broker command listening on `ports[0]` (the main listener) and `ports[1]` (the internal one).
fn command(dir: &Path, ports: &[ReservedPort; 2]) -> Command {
    let catalog = dir.join("catalog.json");
    std::fs::write(&catalog, r#"{"entries":[]}"#).unwrap();
    let keyring = dir.join("keyring.json");
    if !keyring.exists() {
        let init = Command::new(env!("CARGO_BIN_EXE_kubeclaw-broker"))
            .arg("init-keyring")
            .arg(&keyring)
            .output()
            .unwrap();
        assert!(init.status.success(), "init-keyring failed");
    }
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kubeclaw-broker"));
    cmd.env("KUBECLAW_CATALOG_PATH", &catalog)
        .env("KUBECLAW_KEYRING_PATH", &keyring)
        .env("KUBECLAW_SECRETS_DIR", dir)
        .env("KUBECLAW_BROKER_BIND", ports[0].addr().to_string())
        .env("KUBECLAW_BROKER_HEALTH_BIND", "127.0.0.1:0")
        .env("KUBECLAW_INTERNAL_RANGES", "10.244.0.0/16,10.96.0.0/12")
        // Task 4 adds a second listener; keep parallel test binaries off the fixed 8444.
        .env("KUBECLAW_INTERNAL_LISTEN", ports[1].addr().to_string())
        .env("KUBECLAW_SECRET_BACKEND", "vault")
        .env_remove("KUBECLAW_VAULT_ADDR")
        .env_remove("KUBECLAW_VAULT_ROLE")
        .env_remove("KUBECLAW_VAULT_TOKEN_FILE");
    cmd
}

#[test]
fn the_binary_boots_and_serves_while_vault_is_down() {
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("vault-token");
    std::fs::write(&token, "t0k\n").unwrap();
    let ports = [reserve_port(), reserve_port()];
    let child = command(dir.path(), &ports)
        // Nothing listens on port 1: the broker must not need Vault to boot.
        .env("KUBECLAW_VAULT_ADDR", "http://127.0.0.1:1")
        .env("KUBECLAW_VAULT_TOKEN_FILE", &token)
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
fn bad_vault_config_exits_one_and_names_the_variable() {
    let dir = tempfile::tempdir().unwrap();
    let ports = [reserve_port(), reserve_port()];
    // No KUBECLAW_VAULT_ADDR at all.
    let out = command(dir.path(), &ports)
        .output()
        .expect("run kubeclaw-broker");
    assert_eq!(
        out.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("KUBECLAW_VAULT_ADDR"));

    // Plain http to a public name is refused at startup.
    let ports = [reserve_port(), reserve_port()];
    let out = command(dir.path(), &ports)
        .env("KUBECLAW_VAULT_ADDR", "http://vault.example.com:8200")
        .env("KUBECLAW_VAULT_ROLE", "kc-broker")
        .output()
        .expect("run kubeclaw-broker");
    assert_eq!(
        out.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("plain http"));
}
