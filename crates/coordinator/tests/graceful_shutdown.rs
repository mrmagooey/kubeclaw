//! Integration: the real `kubeclaw-coordinator` binary drains and exits 0 on
//! SIGTERM. As PID 1 in its container the coordinator gets no default signal
//! action, so without a handler every rolling update waits out the grace
//! period. Needs Postgres (shared fixture) but no cluster: the Kubernetes
//! client is built from a fake kubeconfig and never dialled.

mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use kubeclaw_test_support::ports::{reserve_port, ReservedPort};

struct Coordinator {
    child: Child,
    admin: String,
    ports: Vec<String>,
    stderr_path: std::path::PathBuf,
    /// The addresses in `ports`, reserved until the process is killed (after `drop`).
    _reserved: [ReservedPort; 5],
    _dir: tempfile::TempDir,
    _db: kubeclaw_test_support::Guard,
}

/// Never orphan a coordinator when an assertion fails mid-test.
impl Drop for Coordinator {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const FAKE_KUBECONFIG: &str = r#"apiVersion: v1
kind: Config
clusters:
- name: c
  cluster: {server: "http://127.0.0.1:1"}
contexts:
- name: x
  context: {cluster: c, user: u}
current-context: x
users:
- name: u
  user: {token: t}
"#;

async fn start() -> Coordinator {
    let (db_url, guard) = kubeclaw_test_support::fresh_db_url().await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = dir.path().join("catalog.json");
    std::fs::write(&catalog, r#"{"entries":[]}"#).unwrap();
    let keyring = dir.path().join("keyring.json");
    std::fs::write(
        &keyring,
        kubeclaw_broker::KeyRing::generate("k1").to_json().unwrap(),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&keyring, std::fs::Permissions::from_mode(0o400)).unwrap();
    }
    let kubeconfig = dir.path().join("kubeconfig");
    std::fs::write(&kubeconfig, FAKE_KUBECONFIG).unwrap();
    let reserved: [ReservedPort; 5] = std::array::from_fn(|_| reserve_port());
    let [grpc, blob, admin, gateway, metrics] = reserved.each_ref().map(|r| r.addr().to_string());
    // stderr goes to a file so a startup failure is diagnosable.
    let stderr_path = dir.path().join("coordinator.stderr");
    let stderr_file = std::fs::File::create(&stderr_path).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_kubeclaw-coordinator"))
        .env("KUBECLAW_DATABASE_URL", &db_url)
        .env("KUBECLAW_NAMESPACE", "ns")
        .env("KUBECLAW_CATALOG_PATH", &catalog)
        .env("KUBECLAW_KEYRING_PATH", &keyring)
        .env(
            "KUBECLAW_BROKER_ANTHROPIC_BASE_URL",
            "http://127.0.0.1:1/anthropic",
        )
        .env("KUBECLAW_RESTRICTED_DNS_IP", "10.0.0.1")
        .env("KUBECLAW_WORKSPACE_INIT_IMAGE", "img")
        .env("KUBECLAW_IDENTITY_TOKEN_MAX_BYTES", "6144")
        .env("KUBECLAW_GRPC_BIND", &grpc)
        .env("KUBECLAW_BLOB_BIND", &blob)
        .env("KUBECLAW_ADMIN_BIND", &admin)
        .env("KUBECLAW_GATEWAY_BIND", &gateway)
        .env("KUBECLAW_METRICS_BIND", &metrics)
        .env("KUBECONFIG", &kubeconfig)
        .env_remove("KUBERNETES_SERVICE_HOST")
        .stdout(Stdio::null())
        .stderr(stderr_file)
        .spawn()
        .expect("spawn kubeclaw-coordinator");
    let mut c = Coordinator {
        child,
        admin: admin.clone(),
        ports: vec![grpc, blob, admin, gateway, metrics],
        stderr_path,
        _reserved: reserved,
        _dir: dir,
        _db: guard,
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    while !c.ports.iter().all(|p| TcpStream::connect(p).is_ok()) {
        if let Some(st) = c.child.try_wait().unwrap() {
            let log = std::fs::read_to_string(&c.stderr_path).unwrap_or_default();
            let tail: Vec<&str> = log.lines().rev().take(15).collect();
            panic!(
                "coordinator exited during startup: {st}\nstderr tail:\n{}",
                tail.into_iter().rev().collect::<Vec<_>>().join("\n")
            );
        }
        assert!(
            Instant::now() < deadline,
            "coordinator never started serving"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    c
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
            panic!("coordinator did not exit within {within:?} of SIGTERM");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn sigterm_makes_an_idle_coordinator_exit_zero_promptly() {
    let mut c = start().await;
    sigterm(&c.child);
    let st = wait_exit(&mut c.child, Duration::from_secs(5));
    assert!(st.success(), "expected exit 0, got {st}");
}

/// A request still arriving on the admin listener when SIGTERM lands is
/// answered before exit; the listeners stop accepting meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn sigterm_lets_an_in_flight_admin_request_finish_before_exit() {
    let mut c = start().await;
    let mut s = TcpStream::connect(&c.admin).unwrap();
    // `/v1/session` extracts its JSON body first: genuinely in flight
    // until the body completes.
    s.write_all(
        b"POST /v1/session HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\n\
          Content-Length: 2\r\nConnection: close\r\n\r\n{",
    )
    .unwrap();
    // No production hook shows the server has begun the request, so give it a
    // generous margin (>= 1 s); if it had not, the connection would be closed
    // on shutdown and the response assertion fails (flaky, never a false pass).
    std::thread::sleep(Duration::from_millis(1000));
    sigterm(&c.child);
    std::thread::sleep(Duration::from_millis(800));
    assert!(
        c.child.try_wait().unwrap().is_none(),
        "coordinator exited with a request still in flight"
    );
    assert!(
        TcpStream::connect(&c.admin).is_err(),
        "admin listener must stop accepting once draining"
    );
    // The opt-in metrics listener stops with the others (it is the last entry of `ports`).
    let metrics = c.ports.last().unwrap().clone();
    assert!(
        TcpStream::connect(&metrics).is_err(),
        "metrics listener must stop accepting once draining"
    );
    s.write_all(b"}").unwrap();
    let mut resp = String::new();
    s.read_to_string(&mut resp).unwrap();
    assert!(resp.starts_with("HTTP/1.1 "), "no response: {resp:?}");
    let st = wait_exit(&mut c.child, Duration::from_secs(5));
    assert!(st.success(), "expected exit 0, got {st}");
}

/// A SIGTERM delivered while the coordinator is still starting up (here:
/// blocked connecting to a Postgres that accepts the TCP connection and then
/// never answers) exits 0 promptly instead of being ignored.
#[test]
fn sigterm_during_startup_exits_zero_promptly() {
    let fake_pg = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = fake_pg.local_addr().unwrap().port();
    let dir = tempfile::tempdir().unwrap();
    struct Kill(Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    // Guard built straight after spawn so no early panic leaks the child.
    let mut k = Kill(
        Command::new(env!("CARGO_BIN_EXE_kubeclaw-coordinator"))
            .env(
                "KUBECLAW_DATABASE_URL",
                format!("postgres://u:p@127.0.0.1:{port}/db"),
            )
            .env("KUBECLAW_NAMESPACE", "ns")
            .env("KUBECLAW_CATALOG_PATH", dir.path().join("c.json"))
            .env("KUBECLAW_KEYRING_PATH", dir.path().join("k.json"))
            .env(
                "KUBECLAW_BROKER_ANTHROPIC_BASE_URL",
                "http://127.0.0.1:1/anthropic",
            )
            .env("KUBECLAW_RESTRICTED_DNS_IP", "10.0.0.1")
            .env("KUBECLAW_WORKSPACE_INIT_IMAGE", "img")
            .env("KUBECLAW_IDENTITY_TOKEN_MAX_BYTES", "6144")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn kubeclaw-coordinator"),
    );
    // The coordinator reaching the DB connect (our listener sees the TCP
    // connection) proves it is past the handler install and mid-startup.
    fake_pg.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let _conn = loop {
        match fake_pg.accept() {
            Ok(c) => break c,
            Err(_) => {
                assert!(
                    k.0.try_wait().unwrap().is_none(),
                    "exited before connecting"
                );
                assert!(Instant::now() < deadline, "never reached the DB connect");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    };
    sigterm(&k.0);
    let st = wait_exit(&mut k.0, Duration::from_secs(5));
    assert!(st.success(), "expected exit 0, got {st}");
}

/// One blocking `GET /metrics` against the coordinator's opt-in metrics listener.
fn scrape(addr: &str) -> String {
    let mut s = TcpStream::connect(addr).unwrap();
    s.write_all(b"GET /metrics HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").unwrap();
    let mut resp = String::new();
    s.read_to_string(&mut resp).unwrap();
    resp
}

/// Spec V2/V3: `/readyz` on the blob listener is 200 once the coordinator serves, and `/metrics` carries the pool gauges with the
/// default max of 10.
#[tokio::test(flavor = "multi_thread")]
async fn readyz_is_200_and_pool_gauges_are_exposed() {
    let mut c = start().await;
    let blob = c.ports[1].clone();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let url = format!("http://{blob}/readyz");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let r = client.get(&url).send().await.unwrap();
        if r.status() == 200 {
            assert_eq!(r.text().await.unwrap(), "ok");
            break;
        }
        assert_eq!(r.status(), 503);
        assert!(Instant::now() < deadline, "/readyz never became 200");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let body = scrape(c.ports.last().unwrap());
    assert!(body.contains("\nkubeclaw_db_pool_max_connections 10\n"), "{body}");
    // Runtime visibility V6: the turn families are present from the start and the idle queue gauges read zero.
    assert!(body.contains("# TYPE kubeclaw_turn_seconds histogram\n"), "{body}");
    assert!(body.contains("\nkubeclaw_turn_queue_depth 0\n"), "{body}");
    assert!(body.contains("\nkubeclaw_turns_in_flight 0\n"), "{body}");
    // Runtime visibility V7: the outbox sampler's first pass lands shortly after start; an idle database has an empty lifecycle outbox.
    let deadline = Instant::now() + Duration::from_secs(20);
    let body = loop {
        let body = scrape(c.ports.last().unwrap());
        if body.contains("\nkubeclaw_outbox_backlog{outbox=\"lifecycle\"} 0\n") {
            break body;
        }
        assert!(Instant::now() < deadline, "no outbox gauge: {body}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert!(body.contains("# TYPE kubeclaw_outbox_backlog gauge\n"), "{body}");
    assert!(body.contains("# TYPE kubeclaw_retention_deleted_total counter\n"), "{body}");
    assert!(body.contains("\nkubeclaw_outbox_gave_up{outbox=\"lifecycle\"} 0\n"), "{body}");
    assert!(!body.contains("kubeclaw_outbox_gave_up{outbox=\"hook_notice\"}"), "{body}");
    for o in ["channel_outbound", "channel_frame", "lifecycle", "task_event"] {
        assert!(body.contains(&format!("\nkubeclaw_outbox_gave_up_total{{outbox=\"{o}\"}} 0\n")), "{o}: {body}");
    }
    sigterm(&c.child);
    let st = wait_exit(&mut c.child, Duration::from_secs(5));
    assert!(st.success(), "expected exit 0, got {st}");
}

/// Spec V5: every always-on background loop is registered and running once the coordinator serves, and a clean shutdown is not
/// reported as a dead loop.
#[tokio::test(flavor = "multi_thread")]
async fn every_always_on_background_loop_is_running_on_metrics() {
    use kubeclaw_coordinator::supervise::{CONDITIONAL_LOOP_NAMES, LOOP_NAMES};
    let mut c = start().await;
    let metrics = c.ports.last().unwrap().clone();
    let body = scrape(&metrics);
    for name in LOOP_NAMES {
        assert!(body.contains(&format!("\nkubeclaw_loop_running{{loop=\"{name}\"}} 1\n")), "{name} not running: {body}");
        assert!(body.contains(&format!("\nkubeclaw_loop_passes_total{{loop=\"{name}\",result=\"ok\"}} ")), "{name} passes: {body}");
        assert!(body.contains(&format!("\nkubeclaw_loop_last_success_timestamp_seconds{{loop=\"{name}\"}} ")), "{name} last success: {body}");
    }
    // Nothing else is registered: a loop added without a list entry is caught here (the conditional ones may or may not be on).
    let running: Vec<&str> = body
        .lines()
        .filter_map(|l| l.strip_prefix("kubeclaw_loop_running{loop=\""))
        .filter_map(|l| l.split('"').next())
        .collect();
    for name in &running {
        assert!(LOOP_NAMES.contains(name) || CONDITIONAL_LOOP_NAMES.contains(name), "unlisted loop {name}");
    }
    sigterm(&c.child);
    let st = wait_exit(&mut c.child, Duration::from_secs(5));
    assert!(st.success(), "expected exit 0, got {st}");
    let log = std::fs::read_to_string(&c.stderr_path).unwrap_or_default();
    assert!(!log.contains("ended outside shutdown"), "a loop was reported dead on a clean shutdown:\n{log}");
}

/// HA R11 Task 5 (HA-D22): a second signal during an active replica's drain exits 130 at once, without waiting out the window. The
/// turn is held in a gated model stub that never answers, so the 60 s drain window is what the second signal cuts short.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_signal_during_the_drain_force_exits_130() {
    use common::binary::{http_get, Coordinator as Bin};
    use common::llm_stub::LlmStub;
    use common::process::{
        connect, insert_instance_and_user, send_inbound, until, START,
    };
    use kubeclaw_test_support::fixtures::grant_role;

    const CHAN: &str = "chan-d";
    let (url, guard) = kubeclaw_test_support::fresh_db_url().await;
    let pool = sqlx::PgPool::connect(&url).await.unwrap();
    let user = insert_instance_and_user(&pool, CHAN).await;
    grant_role(&pool, "user", &user.to_string(), "llm:messages").await;
    grant_role(&pool, "channel_instance", CHAN, "llm:messages").await;
    let stub = LlmStub::gated().await;
    let base = stub.base_url();
    let mut c = Bin::launch_active_with(
        &url,
        &[
            ("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", base.as_str()),
            ("KUBECLAW_COORDINATOR_DRAIN_SECONDS", "60"),
        ],
    );
    c.wait_ready(START);
    let adapter = connect(&c.grpc, CHAN).await;
    send_inbound(&adapter, "conv-d", "k-1").await;
    stub.wait_calls(1).await;

    c.sigterm();
    // The probe listener stays up through the drain (it follows the derived `stop`, not the process signal): `/readyz` says draining.
    let blob = c.blob.clone();
    until("readyz answers 503 draining", || {
        let early = c.exited().map(|st| format!("exited during the drain: {st}\n{}", c.log()));
        assert!(early.is_none(), "{early:?}");
        std::future::ready(
            matches!(http_get(&blob, "/readyz"), Some((503, b)) if b == "draining").then_some(()),
        )
    })
    .await;
    assert!(
        matches!(http_get(&c.blob, "/healthz"), Some((200, _))),
        "the blob listener answers during the drain\n{}",
        c.log()
    );
    assert!(
        matches!(http_get(&c.gateway, "/healthz"), Some((200, _))),
        "the gateway keeps answering during the drain\n{}",
        c.log()
    );
    assert!(c.exited().is_none(), "the drain waits for the held turn");

    c.sigterm();
    let st = c.wait_exit(Duration::from_secs(10));
    assert_eq!(st.code(), Some(130), "{st}\n{}", c.log());
    assert!(
        http_get(&c.blob, "/healthz").is_none(),
        "the blob listener is closed once the process is gone"
    );
    drop((adapter, stub, guard));
}
