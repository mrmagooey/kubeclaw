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

#[tokio::test]
async fn connections_get_their_own_peer_a_kept_alive_connection_keeps_it_and_a_bare_service_has_none(
) {
    let broker = spawn_empty_broker().await;
    let a = send(
        broker,
        "GET /peer-probe-conn-a HTTP/1.1\r\nHost: b\r\nConnection: close\r\n\r\n",
    )
    .await;
    let b = send(
        broker,
        "GET /peer-probe-conn-b HTTP/1.1\r\nHost: b\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_ne!(a, b);
    assert_eq!(recorded(Mode::Path, "peer-probe-conn-a"), vec![Some(a)]);
    assert_eq!(recorded(Mode::Path, "peer-probe-conn-b"), vec![Some(b)]);

    // Two requests on one keep-alive connection.
    let mut s = TcpStream::connect(broker).await.unwrap();
    let local = s.local_addr().unwrap();
    for n in 0..2 {
        let req = format!("GET /peer-probe-keepalive-{n} HTTP/1.1\r\nHost: b\r\n\r\n");
        s.write_all(req.as_bytes()).await.unwrap();
        let mut buf = [0u8; 1024];
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), s.read(&mut buf)).await;
    }
    for n in 0..2 {
        assert_eq!(
            recorded(Mode::Path, &format!("peer-probe-keepalive-{n}")),
            vec![Some(local)]
        );
    }

    // `broker_service` served without the make-service never has a peer.
    let state = kubeclaw_broker::decision::testkit::state(
        vec![],
        KeyRing::generate("k1"),
        std::sync::Arc::new(kubeclaw_broker::connect::TokioResolver),
        std::sync::Arc::new(kubeclaw_broker::proxy::FileSecretStore {
            base_dir: std::env::temp_dir(),
        }),
    );
    let router = kubeclaw_broker::build_router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bare = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            tower::make::Shared::new(kubeclaw_broker::broker_service(state, router)),
        )
        .await;
    });
    send(
        bare,
        "GET /peer-probe-bare HTTP/1.1\r\nHost: b\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(recorded(Mode::Path, "peer-probe-bare"), vec![None]);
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

/// The code lines of a source text: block and line comments removed, and every `#[cfg(test)]`-gated `mod` item
/// (with its brace-matched body) dropped. Other `#[cfg(test)]` items stay in view.
fn production_code(text: &str) -> Vec<(usize, String)> {
    let mut no_block = String::new();
    let (mut depth, mut chars) = (0usize, text.chars().peekable());
    while let Some(c) = chars.next() {
        match (c, chars.peek()) {
            ('/', Some('*')) => {
                chars.next();
                depth += 1;
            }
            ('*', Some('/')) if depth > 0 => {
                chars.next();
                depth -= 1;
            }
            ('\n', _) => no_block.push('\n'),
            _ if depth == 0 => no_block.push(c),
            _ => {}
        }
    }
    let lines: Vec<&str> = no_block.lines().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let t = lines[i].trim();
        let gated_mod = t == "#[cfg(test)]"
            && lines.get(i + 1).is_some_and(|n| {
                let n = n.trim_start();
                n.starts_with("mod ")
                    || n.starts_with("pub mod ")
                    || n.starts_with("pub(crate) mod ")
            });
        if gated_mod {
            i += 1;
            let mut braces = 0i64;
            let mut opened = false;
            while i < lines.len() {
                for c in lines[i].chars() {
                    match c {
                        '{' => {
                            braces += 1;
                            opened = true;
                        }
                        '}' => braces -= 1,
                        _ => {}
                    }
                }
                i += 1;
                if (opened && braces <= 0) || (!opened && lines[i - 1].trim_end().ends_with(';')) {
                    break;
                }
            }
            continue;
        }
        if !t.starts_with("//") {
            out.push((i + 1, lines[i].to_string()));
        }
        i += 1;
    }
    out
}

fn forwarding_reads(text: &str) -> Vec<(usize, String)> {
    production_code(text)
        .into_iter()
        .filter(|(_, l)| {
            let l = l.to_ascii_lowercase();
            l.contains("forwarded") || l.contains("x-real-ip") || l.contains("x_real_ip")
        })
        .collect()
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
        for (n, line) in forwarding_reads(&std::fs::read_to_string(&f).unwrap()) {
            hits.push(format!("{}:{}: {}", f.display(), n, line.trim()));
        }
    }
    assert!(
        hits.is_empty(),
        "forwarding headers read in code:\n{}",
        hits.join("\n")
    );
}

#[test]
fn the_scanner_catches_a_read_after_an_early_test_only_use_and_ignores_comments_and_test_modules() {
    let planted =
        "#[cfg(test)]\nuse std::fmt;\nfn f(h: &H) {\n    h.get(\"x-forwarded-for\");\n}\n";
    assert_eq!(forwarding_reads(planted).len(), 1);
    assert_eq!(
        forwarding_reads("const FORWARDED: &str = \"a\";\n").len(),
        1
    );
    assert_eq!(
        forwarding_reads("fn f() { h.get(\"X-Real-IP\"); }\n").len(),
        1
    );
    let quiet = "// x-forwarded-for\n/* forwarded\n x-real-ip */\n#[cfg(test)]\nmod tests {\n    fn t() { \"x-forwarded-for\"; }\n}\nfn ok() {}\n";
    assert!(forwarding_reads(quiet).is_empty());
}
