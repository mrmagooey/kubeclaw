//! Peer capture on the Rust plane: the connection's remote address reaches every `RequestMeta` from the socket,
//! never from a header.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use kubeclaw_broker::decision::{Mode, PEER_PROBE};
use kubeclaw_broker::{Catalog, KeyRing};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

async fn spawn_empty_broker() -> SocketAddr {
    let servable = Catalog { entries: vec![] }
        .into_servable(&[], None)
        .unwrap();
    kubeclaw_broker::connect::spawn_test_broker(servable, KeyRing::generate("k1")).await
}

/// Sends `raw` and waits for the broker to answer (any status), returning the local address the broker saw.
async fn send(broker: SocketAddr, raw: &str) -> SocketAddr {
    let mut s = TcpStream::connect(broker).await.unwrap();
    let local = s.local_addr().unwrap();
    s.write_all(raw.as_bytes()).await.unwrap();
    let mut buf = [0u8; 256];
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), s.read(&mut buf)).await;
    local
}

fn recorded(mode: Mode, target: &str) -> Vec<Option<SocketAddr>> {
    PEER_PROBE
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, t, _)| *m == mode && t.contains(target))
        .map(|(_, _, p)| *p)
        .collect()
}

#[tokio::test]
async fn the_rust_plane_records_the_peer_for_a_plain_request_a_connect_and_a_websocket_upgrade() {
    let broker = spawn_empty_broker().await;

    let local = send(
        broker,
        "GET /peer-probe-plain/x HTTP/1.1\r\nHost: broker\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(recorded(Mode::Path, "peer-probe-plain"), vec![Some(local)]);

    let local = send(
        broker,
        "CONNECT peer-probe-connect.invalid:443 HTTP/1.1\r\nHost: peer-probe-connect.invalid:443\r\n\r\n",
    )
    .await;
    assert_eq!(
        recorded(Mode::Connect, "peer-probe-connect"),
        vec![Some(local)]
    );

    let local = send(
        broker,
        "GET /peer-probe-ws/x HTTP/1.1\r\nHost: broker\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
    )
    .await;
    assert_eq!(
        recorded(Mode::WebSocket, "peer-probe-ws"),
        vec![Some(local)]
    );
}

#[tokio::test]
async fn a_forged_forwarded_header_changes_nothing() {
    let broker = spawn_empty_broker().await;
    let forged = "X-Forwarded-For: 203.0.113.9\r\nForwarded: for=203.0.113.10;proto=http\r\nX-Real-IP: 203.0.113.11\r\n";

    let local = send(
        broker,
        &format!("GET /peer-probe-forged-plain HTTP/1.1\r\nHost: broker\r\n{forged}Connection: close\r\n\r\n"),
    )
    .await;
    assert_eq!(
        recorded(Mode::Path, "peer-probe-forged-plain"),
        vec![Some(local)]
    );

    let local = send(
        broker,
        &format!(
            "CONNECT peer-probe-forged-connect.invalid:443 HTTP/1.1\r\nHost: x:443\r\n{forged}\r\n"
        ),
    )
    .await;
    assert_eq!(
        recorded(Mode::Connect, "peer-probe-forged-connect"),
        vec![Some(local)]
    );

    let local = send(
        broker,
        &format!(
            "GET /peer-probe-forged-ws HTTP/1.1\r\nHost: broker\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n{forged}\r\n"
        ),
    )
    .await;
    assert_eq!(
        recorded(Mode::WebSocket, "peer-probe-forged-ws"),
        vec![Some(local)]
    );
}

fn rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            rust_sources(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

#[test]
fn no_source_reads_forwarding_headers_for_a_decision() {
    let mut files = Vec::new();
    rust_sources(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    assert!(files.len() > 10, "the scan must see the broker sources");
    let mut hits = Vec::new();
    for f in files {
        if f.file_name()
            .is_some_and(|n| n.to_string_lossy().ends_with("tests.rs"))
        {
            continue;
        }
        let text = std::fs::read_to_string(&f).unwrap();
        // Unit tests sit at the end of a file and may name the headers to show they are passed through untouched.
        let code = text.split("#[cfg(test)]").next().unwrap();
        for (n, line) in code.lines().enumerate() {
            let t = line.trim_start();
            if t.starts_with("//") {
                continue;
            }
            let l = line.to_ascii_lowercase();
            if l.contains("x-forwarded")
                || l.contains("x-real-ip")
                || l.contains("\"forwarded\"")
                || l.contains("header::forwarded")
            {
                hits.push(format!("{}:{}: {}", f.display(), n + 1, line.trim()));
            }
        }
    }
    assert!(
        hits.is_empty(),
        "forwarding headers read in code:\n{}",
        hits.join("\n")
    );
}
