//! Integration: the real `kubeclaw-broker` binary drains and exits 0 on
//! SIGTERM. As PID 1 in its container the broker gets no default signal
//! action, so without a handler the kubelet waits out the whole grace period.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use kubeclaw_broker::envoy::testkit::{reserve_port, ReservedPort};

struct Broker {
    child: Child,
    addr: String,
    /// A coordinator token for the `v` verify entry: a `/verify/v` request that carries it is read, not refused on its
    /// headers, so it is in flight while its body is incomplete.
    token: String,
    /// The ports the broker was given, held until it is killed (after `drop`).
    _ports: [ReservedPort; 2],
    _dir: tempfile::TempDir,
}

/// Never orphan a broker when an assertion fails mid-test.
impl Drop for Broker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_broker() -> Broker {
    start_broker_with(&[])
}

fn start_broker_with(extra_env: &[(&str, &str)]) -> Broker {
    let dir = tempfile::tempdir().unwrap();
    let catalog = dir.path().join("catalog.json");
    std::fs::write(
        &catalog,
        r#"{"entries":[{"id":"v","algorithm":"hmac_sha256","credential_ref":{"kind":"Secret","name":"s","key":"k"}}]}"#,
    )
    .unwrap();
    let keyring = dir.path().join("keyring.json");
    let init = Command::new(env!("CARGO_BIN_EXE_kubeclaw-broker"))
        .arg("init-keyring")
        .arg(&keyring)
        .output()
        .unwrap();
    assert!(init.status.success(), "init-keyring failed");
    let token = kubeclaw_broker::KeyRing::load(&keyring)
        .unwrap()
        .mint(
            "coordinator",
            "coordinator",
            &[kubeclaw_broker::CredentialId("v".into())],
            Duration::from_secs(600),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    let ports = [reserve_port(), reserve_port()];
    let addr = ports[0].addr().to_string();
    let child = Command::new(env!("CARGO_BIN_EXE_kubeclaw-broker"))
        .env("KUBECLAW_CATALOG_PATH", &catalog)
        .env("KUBECLAW_KEYRING_PATH", &keyring)
        .env("KUBECLAW_SECRETS_DIR", dir.path())
        .env("KUBECLAW_BROKER_BIND", &addr)
        .env("KUBECLAW_BROKER_HEALTH_BIND", "127.0.0.1:0")
        .env("KUBECLAW_INTERNAL_LISTEN", ports[1].addr().to_string())
        .envs(extra_env.iter().copied())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn kubeclaw-broker");
    let mut b = Broker {
        child,
        addr,
        token,
        _ports: ports,
        _dir: dir,
    };
    // Serving once /keys answers.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(mut s) = TcpStream::connect(&b.addr) {
            let _ = s.write_all(b"GET /keys HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
            let mut out = String::new();
            let _ = s.read_to_string(&mut out);
            if out.starts_with("HTTP/1.1 200") {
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

fn sigterm(child: &Child) {
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
}

fn wait_exit(child: &mut Child, within: Duration) -> std::process::ExitStatus {
    let deadline = Instant::now() + within;
    loop {
        if let Some(st) = child.try_wait().unwrap() {
            return st;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("broker did not exit within {within:?} of SIGTERM");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn sigterm_makes_an_idle_broker_exit_zero_promptly() {
    let mut b = start_broker();
    sigterm(&b.child);
    let st = wait_exit(&mut b.child, Duration::from_secs(5));
    assert!(st.success(), "expected exit 0, got {st}");
}

/// A request whose body is still arriving when SIGTERM lands must be
/// answered, and only then does the broker exit; new connections are refused
/// in the meantime.
#[test]
fn sigterm_lets_an_in_flight_request_finish_before_exit() {
    let mut b = start_broker();
    let mut s = TcpStream::connect(&b.addr).unwrap();
    // `/verify/v` with a coordinator token reads its JSON body before doing anything else, so this
    // request is genuinely in flight until the body is complete.
    send_partial_verify(&mut s, &b.token);
    // No production hook shows the server has begun the request, so give it a
    // generous margin (>= 1 s) to accept and parse the headers. If it had not
    // yet, the connection would be closed on shutdown and the response
    // assertion below fails -- a flaky failure, never a false pass.
    std::thread::sleep(Duration::from_millis(1000));
    sigterm(&b.child);
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        b.child.try_wait().unwrap().is_none(),
        "broker exited with a request still in flight"
    );
    assert!(
        TcpStream::connect(&b.addr).is_err(),
        "listener must stop accepting once draining"
    );
    s.write_all(b"}").unwrap();
    let mut resp = String::new();
    s.read_to_string(&mut resp).unwrap();
    assert!(resp.starts_with("HTTP/1.1 "), "no response: {resp:?}");
    let st = wait_exit(&mut b.child, Duration::from_secs(5));
    assert!(st.success(), "expected exit 0, got {st}");
}

fn send_partial_verify(s: &mut TcpStream, token: &str) {
    s.write_all(
        format!(
            "POST /verify/v HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\n\
             x-kubeclaw-token: {token}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{"
        )
        .as_bytes(),
    )
    .unwrap();
}

fn open_in_flight(b: &Broker) -> TcpStream {
    let mut s = TcpStream::connect(&b.addr).unwrap();
    send_partial_verify(&mut s, &b.token);
    // See the margin comment in the in-flight test above.
    std::thread::sleep(Duration::from_millis(1000));
    s
}

/// A second SIGTERM during the drain force-exits at once with status 130,
/// even with a request still held in flight.
#[test]
fn a_second_sigterm_during_the_drain_force_exits_130() {
    let mut b = start_broker();
    let _held = open_in_flight(&b);
    sigterm(&b.child);
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        b.child.try_wait().unwrap().is_none(),
        "should still be draining"
    );
    sigterm(&b.child);
    let st = wait_exit(&mut b.child, Duration::from_secs(5));
    assert_eq!(st.code(), Some(130), "expected exit 130, got {st}");
}

/// Hitting the drain deadline is a normal outcome, not an error: a request
/// that never completes is severed when the deadline passes and the broker
/// exits 0. The deadline is shortened to 2 s via the test-only override.
#[test]
fn the_drain_deadline_expiring_exits_zero() {
    let mut b = start_broker_with(&[("KUBECLAW_DRAIN_DEADLINE_SECS", "2")]);
    let _held = open_in_flight(&b);
    let t0 = Instant::now();
    sigterm(&b.child);
    let st = wait_exit(&mut b.child, Duration::from_secs(8));
    assert!(st.success(), "deadline expiry must exit 0, got {st}");
    assert!(
        t0.elapsed() >= Duration::from_secs(2),
        "exited before the drain deadline ({:?}) despite an in-flight request",
        t0.elapsed()
    );
}
