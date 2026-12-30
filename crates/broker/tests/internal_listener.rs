//! The SHIPPED binary: both listeners come up, the default `file` backend answers 409
//! `backend_read_only` on the internal write path, the internal route does not exist on 8443,
//! SIGTERM drains both listeners and exits 0, and a port clash fails startup instead of leaving
//! the write path silently missing.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use kubeclaw_broker::envoy::testkit::{reserve_port, ReservedPort};
use kubeclaw_broker::token::secret_admin_op_hash;
use kubeclaw_broker::{InternalSecretWrite, KeyRing, INTERNAL_TOKEN_HEADER};

struct Broker {
    child: Child,
    main_addr: String,
    internal_addr: String,
    ring: KeyRing,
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

fn ensure_crypto_provider() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

fn prepare(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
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

fn start_broker() -> Broker {
    let dir = tempfile::tempdir().unwrap();
    let (catalog, keyring) = prepare(dir.path());
    let ring = KeyRing::load(&keyring).expect("loading the generated keyring");
    let ports = [reserve_port(), reserve_port()];
    let main_addr = ports[0].addr().to_string();
    let internal_addr = ports[1].addr().to_string();
    let child = Command::new(env!("CARGO_BIN_EXE_kubeclaw-broker"))
        .env("KUBECLAW_CATALOG_PATH", &catalog)
        .env("KUBECLAW_KEYRING_PATH", &keyring)
        .env("KUBECLAW_SECRETS_DIR", dir.path())
        .env("KUBECLAW_BROKER_BIND", &main_addr)
        .env("KUBECLAW_BROKER_HEALTH_BIND", "127.0.0.1:0")
        .env("KUBECLAW_INTERNAL_LISTEN", &internal_addr)
        .env_remove("KUBECLAW_SECRET_BACKEND")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn kubeclaw-broker");
    let mut b = Broker {
        child,
        main_addr,
        internal_addr,
        ring,
        _ports: ports,
        _dir: dir,
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(mut s) = TcpStream::connect(&b.main_addr) {
            let _ = s.write_all(b"GET /keys HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
            let mut out = String::new();
            let _ = s.read_to_string(&mut out);
            if out.starts_with("HTTP/1.1 200") && TcpStream::connect(&b.internal_addr).is_ok() {
                return b;
            }
        }
        if let Some(st) = b.child.try_wait().unwrap() {
            panic!("broker exited during startup: {st}");
        }
        assert!(Instant::now() < deadline, "broker never started serving");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn write() -> InternalSecretWrite {
    InternalSecretWrite {
        owner: None,
        key: "acme".to_string(),
        value: Some(zeroize::Zeroizing::new("sk-1".to_string())),
        binding: None,
    }
}

fn token(ring: &KeyRing, method: &str, w: &InternalSecretWrite) -> String {
    ring.mint_secret_admin(&secret_admin_op_hash(
        method,
        w.owner,
        &w.key,
        w.binding.as_ref(),
        w.value.as_ref().map(|v| v.as_str()),
    ))
    .unwrap()
}

#[tokio::test]
async fn the_default_file_backend_answers_backend_read_only_on_the_internal_listener() {
    ensure_crypto_provider();
    let b = start_broker();
    let w = write();
    let resp = reqwest::Client::new()
        .put(format!("http://{}/internal/secrets", b.internal_addr))
        .header(INTERNAL_TOKEN_HEADER, token(&b.ring, "PUT", &w))
        .json(&w)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 409);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["code"], "backend_read_only");
}

#[tokio::test]
async fn the_internal_route_does_not_exist_on_the_main_listener_and_vice_versa() {
    ensure_crypto_provider();
    let b = start_broker();
    let w = write();
    let client = reqwest::Client::new();
    let resp = client
        .put(format!("http://{}/internal/secrets", b.main_addr))
        .header(INTERNAL_TOKEN_HEADER, token(&b.ring, "PUT", &w))
        .json(&w)
        .send()
        .await
        .unwrap();
    assert!(
        matches!(resp.status().as_u16(), 401 | 403 | 404),
        "8443 must not serve the write route, got {}",
        resp.status()
    );
    // 8444 serves nothing but the write route: no JWKS, no proxy.
    let resp = client
        .get(format!("http://{}/keys", b.internal_addr))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
}

#[test]
fn sigterm_drains_both_listeners_and_exits_zero() {
    let mut b = start_broker();
    assert_eq!(unsafe { libc::kill(b.child.id() as i32, libc::SIGTERM) }, 0);
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(st) = b.child.try_wait().unwrap() {
            break st;
        }
        assert!(
            Instant::now() < deadline,
            "broker did not exit after SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success(), "expected exit 0, got {status}");
}

#[test]
fn a_taken_internal_port_fails_startup_with_exit_one() {
    let dir = tempfile::tempdir().unwrap();
    let (catalog, keyring) = prepare(dir.path());
    let reserved = reserve_port();
    let clash = reserved.addr().to_string();
    let out = Command::new(env!("CARGO_BIN_EXE_kubeclaw-broker"))
        .env("KUBECLAW_CATALOG_PATH", &catalog)
        .env("KUBECLAW_KEYRING_PATH", &keyring)
        .env("KUBECLAW_SECRETS_DIR", dir.path())
        // Same address for both: whichever binds second fails.
        .env("KUBECLAW_BROKER_BIND", &clash)
        .env("KUBECLAW_BROKER_HEALTH_BIND", "127.0.0.1:0")
        .env("KUBECLAW_INTERNAL_LISTEN", &clash)
        .output()
        .expect("run kubeclaw-broker");
    assert_eq!(
        out.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}
