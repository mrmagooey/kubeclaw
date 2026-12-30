//! Integration: the real `kubeclaw-broker` binary's startup checks for `public` catalog entries (spec 4.6, 7.2): a public
//! entry with `KUBECLAW_INTERNAL_RANGES` unset refuses to start, a hostname `KUBERNETES_SERVICE_HOST` fails closed for a
//! public-only catalog, an overlapping `allow_private_cidrs` refuses to start, the accepted-entry line and the `any_public`
//! WARN appear. This is the only end-to-end proof of the fail-closed gate: the e2e catalog already holds a Range entry, so
//! the e2e `broker_refuses_to_start_without_declared_internal_ranges` cannot tell the two apart.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use kubeclaw_broker::envoy::testkit::{reserve_port, ReservedPort};

const HOSTS: &str = r#"{"entries":[{"id":"web-public","public":{"hosts":["*.example.org"]}}]}"#;
const ANY: &str = r#"{"entries":[{"id":"web-public","public":{"any_public":true}}]}"#;
const RANGES: &str = "10.244.0.0/16,10.96.0.0/12";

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
    Env { dir, catalog, keyring, port: reserve_port() }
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

/// Runs the binary expecting it to refuse to start; returns (success, stderr). Killed after 30 s and reported as a panic.
fn run_expecting_exit(mut c: Command) -> (bool, String) {
    let mut child = c.stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(st) = child.try_wait().unwrap() {
            let mut stderr = String::new();
            child.stderr.take().unwrap().read_to_string(&mut stderr).unwrap();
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

/// Starts the binary, waits until `/keys` answers, kills it and returns (stdout, stderr).
fn run_expecting_serving(mut c: Command, addr: &str) -> (String, String) {
    let mut child = c.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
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
    let (mut stdout, mut stderr) = (String::new(), String::new());
    child.stdout.take().unwrap().read_to_string(&mut stdout).unwrap();
    child.stderr.take().unwrap().read_to_string(&mut stderr).unwrap();
    let _ = child.wait();
    (stdout, stderr)
}

#[test]
fn a_public_entry_without_internal_ranges_stops_the_broker() {
    let e = env_with_catalog(HOSTS);
    let (ok, stderr) = run_expecting_exit(base_command(&e, &e.addr()));
    assert!(!ok);
    assert!(
        stderr.contains("Range, public or tcp entry but KUBECLAW_INTERNAL_RANGES is unset"),
        "{stderr}"
    );
}

#[test]
fn the_same_public_entry_with_internal_ranges_boots_and_is_announced() {
    let e = env_with_catalog(HOSTS);
    let addr = e.addr();
    let mut c = base_command(&e, &addr);
    c.env("KUBECLAW_INTERNAL_RANGES", RANGES);
    let (stdout, stderr) = run_expecting_serving(c, &addr);
    assert!(
        stdout.contains("kubeclaw-broker: accepted public entry 'web-public' hosts=[\"*.example.org\"] any_public=false ports=[443] allow_private_cidrs=[]"),
        "{stdout}"
    );
    assert!(
        !stderr.contains("WARN public entry"),
        "a hosts entry does not warn: {stderr}"
    );
}

#[test]
fn an_any_public_entry_warns_at_startup() {
    let e = env_with_catalog(ANY);
    let addr = e.addr();
    let mut c = base_command(&e, &addr);
    c.env("KUBECLAW_INTERNAL_RANGES", RANGES);
    let (stdout, stderr) = run_expecting_serving(c, &addr);
    assert!(
        stderr.contains("kubeclaw-broker: WARN public entry 'web-public' has any_public=true"),
        "{stderr}"
    );
    assert!(stderr.contains("prefer hosts"), "{stderr}");
    assert!(
        stdout.contains("accepted public entry 'web-public' hosts=[] any_public=true ports=[443]"),
        "{stdout}"
    );
}

#[test]
fn an_allow_private_list_overlapping_the_internal_ranges_stops_the_broker() {
    let e = env_with_catalog(
        r#"{"entries":[{"id":"web-public","public":{"hosts":["a.example.org"],"allow_private_cidrs":["10.96.0.0/16"]}}]}"#,
    );
    let mut c = base_command(&e, &e.addr());
    c.env("KUBECLAW_INTERNAL_RANGES", RANGES);
    let (ok, stderr) = run_expecting_exit(c);
    assert!(!ok);
    assert!(
        stderr.contains("entry 'web-public'") && stderr.contains("overlaps"),
        "{stderr}"
    );
}

#[test]
fn a_hostname_api_server_stops_a_public_only_catalog_and_not_an_empty_one() {
    let public = env_with_catalog(HOSTS);
    let mut c = base_command(&public, &public.addr());
    c.env("KUBECLAW_INTERNAL_RANGES", RANGES)
        .env("KUBERNETES_SERVICE_HOST", "kubernetes.default.svc");
    let (ok, stderr) = run_expecting_exit(c);
    assert!(!ok);
    assert!(stderr.contains("kubernetes.default.svc"), "{stderr}");
    // Control: the same environment does not stop a catalog with nothing to protect.
    let empty = env_with_catalog(r#"{"entries":[]}"#);
    let addr = empty.addr();
    let mut c = base_command(&empty, &addr);
    c.env("KUBECLAW_INTERNAL_RANGES", RANGES)
        .env("KUBERNETES_SERVICE_HOST", "kubernetes.default.svc");
    let _ = run_expecting_serving(c, &addr);
}

#[test]
fn a_bad_pod_binding_or_grace_setting_refuses_to_start_and_the_default_says_what_it_chose() {
    let e = env_with_catalog(r#"{"entries":[]}"#);
    for (var, value) in [
        ("KUBECLAW_BROKER_POD_BINDING", "Enforce"),
        ("KUBECLAW_BROKER_POD_BINDING", "yes"),
        ("KUBECLAW_BROKER_JOB_REGISTRY_GRACE_SECONDS", "901"),
        ("KUBECLAW_BROKER_JOB_REGISTRY_GRACE_SECONDS", "ten"),
    ] {
        let mut c = base_command(&e, &e.addr());
        c.env(var, value);
        let (ok, stderr) = run_expecting_exit(c);
        assert!(!ok, "{var}={value}");
        assert!(stderr.contains(var), "{var}={value}: {stderr}");
    }
    // The default (audit, no gateway entry) starts and says so, once each.
    let addr = e.addr();
    let mut c = base_command(&e, &addr);
    c.env_remove("KUBECLAW_BROKER_POD_BINDING")
        .env_remove("KUBECLAW_BROKER_JOB_REGISTRY_GRACE_SECONDS");
    let (_, stderr) = run_expecting_serving(c, &addr);
    assert!(
        stderr.contains("kubeclaw-broker: no job registry URL: the catalog has no kubeclaw-gateway entry; job tokens are refused until it has one"),
        "{stderr}"
    );
    assert!(stderr.contains("kubeclaw-broker: pod binding is audit: an unscoped job token presented from another pod is accepted"), "{stderr}");
}
