//! `KUBECLAW_JOB_RUNNER=none` (forgejo #10) and `KUBECLAW_BROKER_ANTHROPIC_BASE_URL` validation (forgejo #27), driven
//! through the REAL binary. Needs Postgres (shared fixture) but no cluster and no kubeconfig: the binary builds no
//! Kubernetes client in `none` mode. The LLM upstream is the reference fake-llm served in-process.
//!
//! Hard dependencies that remain even in `none` mode (none stubbed here): Postgres, a catalog JSON file and a keyring
//! file on disk, and an Anthropic-shaped upstream at `KUBECLAW_BROKER_ANTHROPIC_BASE_URL`.

use std::net::TcpStream;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use kubeclaw_coordinator::channel::auth::CRED_HEADER;
use kubeclaw_proto::channel::channel_service_client::ChannelServiceClient;
use kubeclaw_proto::channel::{
    channel_msg, coordinator_msg, ChannelMsg, Features, Inbound, Register,
};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::metadata::MetadataValue;
use tonic::Request;

use kubeclaw_test_support::ports::{reserve_port, ReservedPort};

/// The test database relaxes nothing: the image reference needs a digest.
const IMAGE: &str =
    "tool-echo@sha256:0000000000000000000000000000000000000000000000000000000000000000";

struct Coordinator {
    child: Child,
    grpc: String,
    gateway: String,
    stderr_path: std::path::PathBuf,
    /// The four bind addresses, reserved until the process is killed (after `drop`).
    _ports: [ReservedPort; 4],
    _dir: tempfile::TempDir,
}

impl Drop for Coordinator {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The coordinator with the minimum environment for `none` mode: no namespace, DNS IP, init image or kubeconfig, and an
/// empty HOME so no `~/.kube/config` can be found either.
fn spawn_none(db_url: &str, llm_addr: &str, url_suffix: &str) -> Coordinator {
    spawn_none_with(db_url, llm_addr, url_suffix, &[])
}

fn spawn_none_with(db_url: &str, llm_addr: &str, url_suffix: &str, extra_env: &[(&str, &str)]) -> Coordinator {
    let mut c = launch_none(db_url, llm_addr, url_suffix, extra_env);
    let deadline = Instant::now() + Duration::from_secs(60);
    while TcpStream::connect(&c.grpc).is_err() {
        if let Some(st) = c.child.try_wait().unwrap() {
            let log = std::fs::read_to_string(&c.stderr_path).unwrap_or_default();
            panic!("coordinator exited during startup: {st}\n{log}");
        }
        assert!(
            Instant::now() < deadline,
            "coordinator never started serving"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    c
}

/// Starts the coordinator like [`spawn_none_with`] but does not wait for it: for the tests that expect it to refuse to start.
fn launch_none(db_url: &str, llm_addr: &str, url_suffix: &str, extra_env: &[(&str, &str)]) -> Coordinator {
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
    let ports: [ReservedPort; 4] = std::array::from_fn(|_| reserve_port());
    let [grpc, blob, admin, gateway] = ports.each_ref().map(|r| r.addr().to_string());
    let stderr_path = dir.path().join("coordinator.stderr");
    let stderr_file = std::fs::File::create(&stderr_path).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_kubeclaw-coordinator"))
        .env_clear()
        .env("HOME", dir.path())
        .env("KUBECLAW_JOB_RUNNER", "none")
        .env("KUBECLAW_DATABASE_URL", db_url)
        .env("KUBECLAW_CATALOG_PATH", &catalog)
        .env("KUBECLAW_KEYRING_PATH", &keyring)
        .env(
            "KUBECLAW_BROKER_ANTHROPIC_BASE_URL",
            format!("http://{llm_addr}/anthropic{url_suffix}"),
        )
        .env("KUBECLAW_GRPC_BIND", &grpc)
        .env("KUBECLAW_BLOB_BIND", &blob)
        .env("KUBECLAW_ADMIN_BIND", &admin)
        .env("KUBECLAW_GATEWAY_BIND", &gateway)
        .envs(extra_env.iter().copied())
        .stdout(stderr_file.try_clone().unwrap())
        .stderr(stderr_file)
        .spawn()
        .expect("spawn kubeclaw-coordinator");
    Coordinator {
        child,
        grpc,
        gateway,
        stderr_path,
        _ports: ports,
        _dir: dir,
    }
}

fn seed(db_url: &str) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_kubeclaw-coordinator"))
        .env("KUBECLAW_ALLOW_SEED_FIXTURE", "1")
        .args([
            "seed-e2e-fixture",
            "--database-url",
            db_url,
            "--channel-instance-id",
            "none-chan",
            "--channel-type",
            "http",
            "--principal-username",
            "none-user",
            "--register-tool",
            &format!("echo_tool:{IMAGE}:"),
            "--grant-tool",
            "echo_tool",
        ])
        .output()
        .expect("spawn seed-e2e-fixture");
    assert!(
        out.status.success(),
        "seed failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("CHANNEL_CREDENTIAL="))
        .expect("seed prints CHANNEL_CREDENTIAL")
        .to_string()
}

async fn serve_fake_llm() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        axum::serve(listener, fake_llm::app()).await.unwrap();
    });
    addr
}

/// One turn over a real gRPC channel session: sends `text`, returns the terminal `OutboundEnd`.
async fn turn(
    grpc: &str,
    credential: &str,
    key: &str,
    text: &str,
) -> kubeclaw_proto::channel::OutboundEnd {
    let mut client = ChannelServiceClient::connect(format!("http://{grpc}"))
        .await
        .unwrap();
    let (tx, rx) = mpsc::channel(4);
    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Register(Register {
            instance_id: "none-chan".into(),
            channel_type: "http".into(),
            version: "0.0.0".into(),
            features: Some(Features::default()),
        })),
    })
    .await
    .unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from(credential).unwrap());
    let mut stream = client.session(req).await.unwrap().into_inner();
    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(Inbound {
            conversation_ref: "conv-none".into(),
            native_identity: "e2e-user".into(),
            text: text.into(),
            idempotency_key: key.into(),
            ..Default::default()
        })),
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let msg = stream
                .message()
                .await
                .expect("stream must not error")
                .expect("stream ended before OutboundEnd");
            if let Some(coordinator_msg::Payload::OutboundEnd(e)) = msg.payload {
                return e;
            }
        }
    })
    .await
    .expect("OutboundEnd within 30s")
}

#[tokio::test(flavor = "multi_thread")]
async fn job_runner_none_serves_a_turn_with_no_kubeconfig_and_a_tool_call_is_a_clear_tool_error() {
    let (db_url, _guard) = kubeclaw_test_support::fresh_db_url().await;
    let llm = serve_fake_llm().await;
    let credential = seed(&db_url);
    let url = db_url.clone();
    let coordinator = tokio::task::spawn_blocking(move || spawn_none(&url, &llm, "/"))
        .await
        .unwrap();
    let log = || std::fs::read_to_string(&coordinator.stderr_path).unwrap_or_default();

    // A plain turn completes against the fake LLM, reached through `<base>/anthropic/v1/messages`.
    let end = turn(&coordinator.grpc, &credential, "k-plain", "hello").await;
    assert!(
        end.error.is_none(),
        "plain turn failed: {:?}\n{}",
        end.error,
        log()
    );
    assert_eq!(end.text, "echo: hello");

    // A scripted tool call is refused as a TOOL error: the turn itself still completes with no error, and the
    // tool_result stored for the model carries the reason.
    let end = turn(
        &coordinator.grpc,
        &credential,
        "k-tool",
        "CALL_TOOL:echo_tool:{}",
    )
    .await;
    assert!(
        end.error.is_none(),
        "tool call ended the turn: {:?}\n{}",
        end.error,
        log()
    );
    let pool = sqlx::PgPool::connect(&db_url).await.unwrap();
    let stored: Vec<String> = sqlx::query_scalar("SELECT content::text FROM message")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert!(
        stored
            .iter()
            .any(|c| c.contains("tool execution is disabled: KUBECLAW_JOB_RUNNER=none")),
        "no stored tool_result carries the refusal: {stored:?}"
    );
    assert!(
        log().contains("KUBECLAW_JOB_RUNNER=none"),
        "startup must warn that tools are disabled"
    );
}

/// Startup errors: nothing here reaches the database (config is read first).
fn run_with(env: &[(&str, &str)]) -> (bool, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kubeclaw-coordinator"));
    cmd.env_clear()
        .env("KUBECLAW_DATABASE_URL", "postgres://u:p@127.0.0.1:1/k")
        .env("KUBECLAW_CATALOG_PATH", "/nonexistent/catalog.json")
        .env("KUBECLAW_KEYRING_PATH", "/nonexistent/keyring.json")
        .env(
            "KUBECLAW_BROKER_ANTHROPIC_BASE_URL",
            "http://broker.invalid/anthropic",
        );
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn kubeclaw-coordinator");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn bad_job_runner_and_bad_base_url_stop_startup_naming_the_fix() {
    let (ok, err) = run_with(&[("KUBECLAW_JOB_RUNNER", "fake")]);
    assert!(
        !ok && err.contains("kubernetes") && err.contains("none"),
        "{err}"
    );
    let (ok, err) = run_with(&[
        ("KUBECLAW_JOB_RUNNER", "none"),
        ("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", "http://broker:8443"),
    ]);
    assert!(
        !ok && err.contains("/anthropic") && err.contains("http://broker:8443/anthropic"),
        "{err}"
    );
    // Positive control: the same env with a valid URL gets PAST config and dies at the database connect.
    let (ok, err) = run_with(&[("KUBECLAW_JOB_RUNNER", "none")]);
    assert!(
        !ok && !err.contains("KUBECLAW_JOB_RUNNER") && !err.contains("/anthropic"),
        "{err}"
    );
    // kubernetes (the default) still requires the namespace.
    let (ok, err) = run_with(&[]);
    assert!(!ok && err.contains("KUBECLAW_NAMESPACE"), "{err}");
}

/// `KUBECLAW_METRICS_BIND`: an invalid value stops startup naming the variable (config is read before the database).
#[test]
fn an_invalid_metrics_bind_stops_startup_naming_the_variable() {
    let (ok, err) = run_with(&[("KUBECLAW_JOB_RUNNER", "none"), ("KUBECLAW_METRICS_BIND", "not-an-address")]);
    assert!(!ok && err.contains("KUBECLAW_METRICS_BIND"), "{err}");
    // Positive controls: empty means unset, and a valid value gets past config to the database connect.
    for v in ["", "127.0.0.1:0", "[::]:0"] {
        let (ok, err) = run_with(&[("KUBECLAW_JOB_RUNNER", "none"), ("KUBECLAW_METRICS_BIND", v)]);
        assert!(!ok && !err.contains("KUBECLAW_METRICS_BIND"), "{v:?}: {err}");
    }
}

fn http_status(addr: &str, request: &str) -> String {
    use std::io::{Read, Write};
    let mut s = TcpStream::connect(addr).unwrap();
    s.write_all(request.as_bytes()).unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    out.lines().next().unwrap_or_default().to_string()
}

/// Metrics bind unset: nothing listens (the port a configured listener would use stays closed); configured: it serves
/// `GET /metrics` and the coordinator starts; the port in use: startup is fatal naming the listener.
#[tokio::test(flavor = "multi_thread")]
async fn the_metrics_listener_is_off_by_default_serves_when_configured_and_a_failed_bind_is_fatal() {
    let (db_url, _guard) = kubeclaw_test_support::fresh_db_url().await;
    let llm = serve_fake_llm().await;

    // Unset: the coordinator starts and logs no metrics-listening line.
    let (url, l) = (db_url.clone(), llm.clone());
    let off = tokio::task::spawn_blocking(move || spawn_none(&url, &l, "/")).await.unwrap();
    let log = std::fs::read_to_string(&off.stderr_path).unwrap_or_default();
    assert!(!log.contains("metrics listening"), "no metrics listener when unset: {log}");
    drop(off);

    // Configured: serves.
    let metrics_port = reserve_port();
    let metrics = metrics_port.addr().to_string();
    let (url, l, m) = (db_url.clone(), llm.clone(), metrics.clone());
    let on = tokio::task::spawn_blocking(move || spawn_none_with(&url, &l, "/", &[("KUBECLAW_METRICS_BIND", &m)]))
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while TcpStream::connect(&metrics).is_err() {
        assert!(Instant::now() < deadline, "metrics listener never came up");
        std::thread::sleep(Duration::from_millis(50));
    }
    let line = http_status(&metrics, "GET /metrics HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    assert!(line.contains("200"), "{line}");
    drop(on);

    // In use: fatal.
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let busy = held.local_addr().unwrap().to_string();
    let spare: [ReservedPort; 4] = std::array::from_fn(|_| reserve_port());
    let (dir, catalog, keyring) = {
        let dir = tempfile::tempdir().unwrap();
        let c = dir.path().join("catalog.json");
        std::fs::write(&c, r#"{"entries":[]}"#).unwrap();
        let k = dir.path().join("keyring.json");
        std::fs::write(&k, kubeclaw_broker::KeyRing::generate("k1").to_json().unwrap()).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&k, std::fs::Permissions::from_mode(0o400)).unwrap();
        }
        (dir, c, k)
    };
    let out = Command::new(env!("CARGO_BIN_EXE_kubeclaw-coordinator"))
        .env_clear()
        .env("HOME", dir.path())
        .env("KUBECLAW_JOB_RUNNER", "none")
        .env("KUBECLAW_DATABASE_URL", &db_url)
        .env("KUBECLAW_CATALOG_PATH", &catalog)
        .env("KUBECLAW_KEYRING_PATH", &keyring)
        .env("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", format!("http://{llm}/anthropic"))
        .env("KUBECLAW_GRPC_BIND", spare[0].addr().to_string())
        .env("KUBECLAW_BLOB_BIND", spare[1].addr().to_string())
        .env("KUBECLAW_ADMIN_BIND", spare[2].addr().to_string())
        .env("KUBECLAW_GATEWAY_BIND", spare[3].addr().to_string())
        .env("KUBECLAW_METRICS_BIND", &busy)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && err.contains("binding metrics listener"), "{err}");
}

/// Waits for `c` to exit (60 s at most) while asserting that nothing ever accepts a connection on its gateway port; returns the exit
/// success flag and the log.
fn expect_refusal(c: &mut Coordinator) -> (bool, String) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        assert!(
            TcpStream::connect(&c.gateway).is_err(),
            "the gateway port accepted a connection: startup did not stop before the listeners"
        );
        if let Some(st) = c.child.try_wait().unwrap() {
            return (st.success(), std::fs::read_to_string(&c.stderr_path).unwrap_or_default());
        }
        assert!(Instant::now() < deadline, "the coordinator neither started nor exited");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Row 10 of docs/specs/2026-11-30-v2-god-module-split.md (`the_binary_validates_model_windows_before_listener_setup`): a model window
/// with no room for the output limit stops startup before any listener binds. The control starts with the same environment but a
/// window that leaves room, so the refusal is about the window.
#[tokio::test(flavor = "multi_thread")]
async fn a_too_small_model_window_stops_startup_before_the_gateway_ever_listens() {
    let (db_url, _guard) = kubeclaw_test_support::fresh_db_url().await;
    let llm = serve_fake_llm().await;
    // The check refuses a model when `KUBECLAW_MAX_OUTPUT_TOKENS >= threshold(window)`, the threshold being 75% of the window:
    // `m=64000` gives 48000 <= 50000 (refused); the control `m=80000` gives 60000 > 50000 (accepted).
    let env = |windows: &'static str| {
        [
            ("KUBECLAW_CONTEXT_WINDOW_TOKENS", "200000"),
            ("KUBECLAW_MAX_OUTPUT_TOKENS", "50000"),
            ("KUBECLAW_MODEL_CONTEXT_WINDOWS", windows),
        ]
    };
    let (url, l) = (db_url.clone(), llm.clone());
    let ok = tokio::task::spawn_blocking(move || spawn_none_with(&url, &l, "/", &env("m=80000")))
        .await
        .unwrap();
    drop(ok);

    let (success, log) = tokio::task::spawn_blocking(move || {
        let mut bad = launch_none(&db_url, &llm, "/", &env("m=64000"));
        expect_refusal(&mut bad)
    })
    .await
    .unwrap();
    assert!(!success, "{log}");
    assert!(
        log.contains("KUBECLAW_MODEL_CONTEXT_WINDOWS") && log.contains("leaves no room"),
        "the error names the variable and the cause: {log}"
    );
    assert!(!log.contains("workload gateway listening"), "no listener was set up: {log}");
}

/// Row 7 (`run_server_marks_the_process_ending_on_every_return`): a startup error AFTER `spawn_background_loops` ends the process
/// non-zero, with the real error in the log and no "a background loop ended outside shutdown" line from the loops the failed start
/// drops. The failing step is the gRPC bind (the last fallible step of `serve`: the admin and blob binds happen in spawned tasks that only
/// log, so they cannot fail the start). The log must show the loops were spawned before the failure.
#[tokio::test(flavor = "multi_thread")]
async fn a_startup_error_after_the_loops_were_spawned_does_not_log_them_as_crashed() {
    let (db_url, _guard) = kubeclaw_test_support::fresh_db_url().await;
    let llm = serve_fake_llm().await;
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let busy = held.local_addr().unwrap().to_string();
    let (success, log) = tokio::task::spawn_blocking(move || {
        let mut c = launch_none(&db_url, &llm, "/", &[("KUBECLAW_GRPC_BIND", &busy)]);
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(st) = c.child.try_wait().unwrap() {
                return (st.success(), std::fs::read_to_string(&c.stderr_path).unwrap_or_default());
            }
            assert!(Instant::now() < deadline, "the coordinator neither started nor exited");
            std::thread::sleep(Duration::from_millis(20));
        }
    })
    .await
    .unwrap();
    drop(held);
    assert!(!success, "{log}");
    assert!(log.contains("agent run instance id"), "the loops were spawned before the failure: {log}");
    assert!(
        log.contains("Address already in use") || log.contains("transport error"),
        "the log carries the bind error: {log}"
    );
    assert!(
        !log.contains("a background loop ended outside shutdown"),
        "the loops dropped by the failed start must not log as crashed: {log}"
    );
}
