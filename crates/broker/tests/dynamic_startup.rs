//! Integration: the real `kubeclaw-broker` binary's startup checks for dynamic
//! services (spec §4.4): the reserved catalog id, KUBECLAW_INTERNAL_RANGES being
//! required once a policy or a non-file backend is configured, a malformed or
//! overlapping boundary policy, and the effective-state log line.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use kubeclaw_broker::envoy::testkit::{reserve_port, ReservedPort};

const POLICY_OK: &str = r#"{"host_patterns":["*.acme.test"],"ports":[443],"max_services_per_user":20,"allow_private_cidrs":[]}"#;

struct Env {
    dir: tempfile::TempDir,
    catalog: std::path::PathBuf,
    keyring: std::path::PathBuf,
    port: ReservedPort,
}

fn env_with_catalog(catalog_json: &str) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let catalog = dir.path().join("catalog.json");
    std::fs::write(&catalog, catalog_json).unwrap();
    let keyring = dir.path().join("keyring.json");
    let init = Command::new(env!("CARGO_BIN_EXE_kubeclaw-broker"))
        .arg("init-keyring")
        .arg(&keyring)
        .output()
        .unwrap();
    assert!(init.status.success());
    Env {
        dir,
        catalog,
        keyring,
        port: reserve_port(),
    }
}

fn base_command(e: &Env, bind: &str) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_kubeclaw-broker"));
    c.env("KUBECLAW_CATALOG_PATH", &e.catalog)
        .env("KUBECLAW_KEYRING_PATH", &e.keyring)
        .env("KUBECLAW_SECRETS_DIR", e.dir.path())
        .env("KUBECLAW_BROKER_BIND", bind)
        .env("KUBECLAW_BROKER_HEALTH_BIND", "127.0.0.1:0")
        .env("KUBECLAW_INTERNAL_LISTEN", "127.0.0.1:0")
        .env_remove("KUBECLAW_INTERNAL_RANGES")
        .env_remove("KUBECLAW_SECRET_BACKEND")
        .env_remove("KUBECLAW_SERVICE_POLICY_PATH")
        .env_remove("KUBECLAW_DYNAMIC_CA_BUNDLE")
        .env_remove("KUBERNETES_SERVICE_HOST");
    c
}

impl Env {
    /// The broker's main listener address, reserved for the life of this value (every run of one `Env` is sequential).
    fn addr(&self) -> String {
        self.port.addr().to_string()
    }
}

/// Runs the binary and returns (success, stderr). Only for cases where the broker must refuse to start: if it is
/// still running after 30 s it is killed and reported as a failure to refuse (never an unbounded wait).
fn run_expecting_exit(mut c: Command) -> (bool, String) {
    let mut child = c
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(st) = child.try_wait().unwrap() {
            let mut stderr = String::new();
            child
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut stderr)
                .unwrap();
            return (st.success(), stderr);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the broker kept running instead of refusing to start");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Starts the binary, waits until `/keys` answers, kills it and returns its stdout.
fn run_expecting_serving(mut c: Command, addr: &str) -> String {
    let mut child = c
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(mut s) = TcpStream::connect(addr) {
            let _ = s.write_all(b"GET /keys HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
            let mut out = String::new();
            let _ = s.read_to_string(&mut out);
            if out.starts_with("HTTP/1.1 200") {
                break;
            }
        }
        if let Some(st) = child.try_wait().unwrap() {
            panic!("broker exited during startup: {st}");
        }
        assert!(Instant::now() < deadline, "broker never started serving");
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let mut stdout = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    let _ = child.wait();
    stdout
}

fn write(p: &Path, s: &str) {
    std::fs::write(p, s).unwrap();
}

#[test]
fn a_catalog_entry_with_the_reserved_id_s_stops_the_broker() {
    let e = env_with_catalog(
        r#"{"entries":[{"id":"s","host":"example.com","port":443,"position":"header","base_url_envs":{}}]}"#,
    );
    let (ok, stderr) = run_expecting_exit(base_command(&e, &e.addr()));
    assert!(!ok);
    assert!(stderr.contains("reserved for dynamic services"), "{stderr}");
}

#[test]
fn a_present_policy_without_internal_ranges_stops_the_broker() {
    let e = env_with_catalog(r#"{"entries":[]}"#);
    let policy = e.dir.path().join("policy.json");
    write(&policy, POLICY_OK);
    let mut c = base_command(&e, &e.addr());
    c.env("KUBECLAW_SERVICE_POLICY_PATH", &policy);
    let (ok, stderr) = run_expecting_exit(c);
    assert!(!ok);
    assert!(
        stderr.contains("KUBECLAW_INTERNAL_RANGES is required"),
        "{stderr}"
    );
}

#[test]
fn a_malformed_policy_stops_the_broker_instead_of_disabling_the_boundary() {
    let e = env_with_catalog(r#"{"entries":[]}"#);
    let policy = e.dir.path().join("policy.json");
    write(&policy, "{ nope");
    let mut c = base_command(&e, &e.addr());
    c.env("KUBECLAW_SERVICE_POLICY_PATH", &policy)
        .env("KUBECLAW_INTERNAL_RANGES", "10.244.0.0/16,10.96.0.0/12");
    let (ok, _) = run_expecting_exit(c);
    assert!(!ok);
}

#[test]
fn allow_private_cidrs_overlapping_an_internal_range_stops_the_broker() {
    let e = env_with_catalog(r#"{"entries":[]}"#);
    let policy = e.dir.path().join("policy.json");
    write(
        &policy,
        r#"{"host_patterns":["*.acme.test"],"ports":[443],"max_services_per_user":20,"allow_private_cidrs":["10.96.0.0/16"]}"#,
    );
    let mut c = base_command(&e, &e.addr());
    c.env("KUBECLAW_SERVICE_POLICY_PATH", &policy)
        .env("KUBECLAW_INTERNAL_RANGES", "10.244.0.0/16,10.96.0.0/12");
    let (ok, stderr) = run_expecting_exit(c);
    assert!(!ok);
    assert!(stderr.contains("allow_private_cidrs"), "{stderr}");
}

#[test]
fn an_unreadable_dynamic_ca_bundle_stops_the_broker() {
    let e = env_with_catalog(r#"{"entries":[]}"#);
    let mut c = base_command(&e, &e.addr());
    c.env(
        "KUBECLAW_DYNAMIC_CA_BUNDLE",
        e.dir.path().join("missing.pem"),
    );
    let (ok, stderr) = run_expecting_exit(c);
    assert!(!ok);
    assert!(stderr.contains("KUBECLAW_DYNAMIC_CA_BUNDLE"), "{stderr}");
}

#[test]
fn a_file_backend_without_a_policy_serves_and_logs_user_services_disabled() {
    let e = env_with_catalog(r#"{"entries":[]}"#);
    let addr = e.addr();
    let stdout = run_expecting_serving(base_command(&e, &addr), &addr);
    assert!(stdout.contains("user-owned services DISABLED"), "{stdout}");
}

#[test]
fn a_valid_policy_with_internal_ranges_serves_and_logs_user_services_enabled() {
    let e = env_with_catalog(r#"{"entries":[]}"#);
    let policy = e.dir.path().join("policy.json");
    write(
        &policy,
        r#"{"host_patterns":["*.acme.test"],"ports":[443],"max_services_per_user":20,"allow_private_cidrs":["192.168.58.7/32"]}"#,
    );
    let addr = e.addr();
    let mut c = base_command(&e, &addr);
    c.env("KUBECLAW_SERVICE_POLICY_PATH", &policy)
        .env("KUBECLAW_INTERNAL_RANGES", "10.244.0.0/16,10.96.0.0/12");
    let stdout = run_expecting_serving(c, &addr);
    assert!(stdout.contains("user-owned services ENABLED"), "{stdout}");
    assert!(stdout.contains("192.168.58.7/32"), "{stdout}");
}

#[test]
fn a_policy_file_that_does_not_exist_means_user_services_are_disabled() {
    let e = env_with_catalog(r#"{"entries":[]}"#);
    let addr = e.addr();
    let mut c = base_command(&e, &addr);
    // Optional ConfigMap not created: the path simply does not exist. Internal
    // ranges are not required (no policy, file backend).
    c.env(
        "KUBECLAW_SERVICE_POLICY_PATH",
        e.dir.path().join("absent.json"),
    );
    let stdout = run_expecting_serving(c, &addr);
    assert!(stdout.contains("user-owned services DISABLED"), "{stdout}");
}
