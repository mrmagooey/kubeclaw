//! The CLI path end to end: a conformant adapter (the reference channel-http, which replays its
//! unanswered message after the forced drop) run through the real `kubeclaw-conformance-channel`
//! binary exits 0, and `max_message_bytes_respected` is listed as not exercisable, not as a failure.
//! `KUBECLAW_CONFORMANCE_CMD` overrides the harness process (release verification).

use std::{path::PathBuf, process::Stdio, time::Duration};

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

/// A loopback port held for a child process to bind, for as long as this value lives.
///
/// Binding port 0 and closing the socket before the child binds (a plain `free_port()`) is a race: the kernel may hand
/// the same port to a parallel test, or use it as the source port of an outgoing connection, before the child binds it.
/// A child that cannot bind exits, and its test then talks to whichever process does listen there.
///
/// This socket is bound with SO_REUSEADDR and never listens. Linux then keeps the port out of every automatic choice
/// (`bind` to port 0 and the source port of `connect`), while a child that binds the same address explicitly with
/// SO_REUSEADDR (tokio's and std's `TcpListener::bind` both set it) still succeeds and listens.
struct ReservedPort {
    port: u16,
    _socket: tokio::net::TcpSocket,
}

fn reserve_port() -> ReservedPort {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_reuseaddr(true).unwrap();
    socket
        .bind(std::net::SocketAddr::from(([127, 0, 0, 1], 0)))
        .unwrap();
    let port = socket.local_addr().unwrap().port();
    ReservedPort {
        port,
        _socket: socket,
    }
}

/// The adapter is another package's binary, so `CARGO_BIN_EXE_*` does not cover it: build it explicitly,
/// the same pattern as `device_adapter.rs` (honours `CARGO_TARGET_DIR`). The CLI under test is this
/// package's own binary and uses `CARGO_BIN_EXE_kubeclaw-conformance-channel`.
fn adapter_binary() -> PathBuf {
    let status = std::process::Command::new(env!("CARGO"))
        .args(["build", "-p", "kubeclaw-channel-http"])
        .status()
        .expect("cargo build");
    assert!(status.success());
    let mut path = match std::env::var_os("CARGO_TARGET_DIR") {
        Some(d) => PathBuf::from(d),
        None => {
            let mut root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            root.pop();
            root.pop();
            root.join("target")
        }
    };
    path.push("debug/kubeclaw-channel-http");
    assert!(path.exists(), "expected the adapter binary at {path:?}");
    path
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conformant_adapter_exits_zero_through_the_cli_with_the_size_check_not_exercisable() {
    let adapter_bin = adapter_binary();
    // Held until the test ends: the harness process binds it.
    let reserved = reserve_port();
    let port = reserved.port;
    // KUBECLAW_CONFORMANCE_CMD lets the release check run the BUILT artifact (the static binary, or
    // `docker run --rm --network host IMAGE`) through this same test; the bind address is appended.
    let mut harness: Vec<String> = std::env::var("KUBECLAW_CONFORMANCE_CMD")
        .ok()
        .map(|s| s.split_whitespace().map(String::from).collect())
        .filter(|v: &Vec<String>| !v.is_empty())
        .unwrap_or_else(|| vec![env!("CARGO_BIN_EXE_kubeclaw-conformance-channel").to_string()]);
    // Evidence for scripts/verify-release-artifacts.sh that the override (not a fallback) ran.
    eprintln!("harness command: {}", harness.join(" "));
    let program = harness.remove(0);
    let mut cli = Command::new(program)
        .args(harness)
        .arg(format!("127.0.0.1:{port}"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn cli");
    let mut cli_err = BufReader::new(cli.stderr.take().unwrap()).lines();
    // Wait for the listener announcement before dialling.
    let first = cli_err.next_line().await.unwrap().unwrap();
    assert!(first.contains("listening"), "{first}");
    let cred_dir = tempfile::tempdir().unwrap();
    let cred = cred_dir.path().join("credential");
    std::fs::write(&cred, "c").unwrap();
    let mut adapter = Command::new(&adapter_bin)
        .env(
            "KUBECLAW_COORDINATOR_ADDR",
            format!("http://127.0.0.1:{port}"),
        )
        .env("KUBECLAW_CHANNEL_INSTANCE_ID", "http-cli")
        .env("KUBECLAW_CHANNEL_CREDENTIAL_FILE", &cred)
        .env("KUBECLAW_HTTP_BIND", "127.0.0.1:0")
        .env("KUBECLAW_BLOB_BASE_URL", "http://127.0.0.1:1")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn adapter");
    let mut out = BufReader::new(adapter.stdout.take().unwrap()).lines();
    // The adapter's tracing output also goes to stdout, and under load a log line from its coordinator
    // link can come before the bound-address line: skip lines until the announcement.
    let http = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let line = out
                .next_line()
                .await
                .unwrap()
                .expect("adapter stdout closed before KUBECLAW_HTTP_BOUND");
            if let Some(addr) = line.strip_prefix("KUBECLAW_HTTP_BOUND=") {
                break addr.trim().to_string();
            }
        }
    })
    .await
    .expect("adapter printed no KUBECLAW_HTTP_BOUND line within 10s");

    // Do what the CLI's ACTION lines ask, like the person it is written for.
    let client = reqwest::Client::new();
    let post = |conv: &'static str, text: &'static str, key: &'static str| {
        let (client, http) = (client.clone(), http.clone());
        tokio::spawn(async move {
            let _ = client
                .post(format!("http://{http}/message"))
                .json(&serde_json::json!({"user":"U1","conversation":conv,"text":text,"idempotency_key":key}))
                .timeout(Duration::from_secs(5))
                .send()
                .await;
        });
    };
    let drive = async {
        while let Ok(Some(l)) = cli_err.next_line().await {
            if l.contains("send a message through your adapter now") {
                post("C-drop", "first", "drop-1");
            } else if l.contains("send a second") {
                post("C1", "second", "k1");
            }
        }
    };
    let status = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(drive, cli.wait()).1
    })
    .await
    .expect("cli finished within 60s")
    .unwrap();
    let mut stdout = String::new();
    tokio::io::AsyncReadExt::read_to_string(&mut cli.stdout.take().unwrap(), &mut stdout)
        .await
        .unwrap();
    let _ = adapter.kill().await;
    assert!(
        stdout.contains("NOT-EXERCISABLE max_message_bytes_respected"),
        "{stdout}"
    );
    assert!(stdout.contains("PASS idempotency_dedup"), "{stdout}");
    assert!(
        !stdout.contains("FAIL ") && !stdout.contains("UNDECIDED "),
        "{stdout}"
    );
    assert_eq!(status.code(), Some(0), "{stdout}");
}
