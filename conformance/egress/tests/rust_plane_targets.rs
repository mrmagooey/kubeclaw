//! The Rust plane's ingress (hyper, then `http::Uri`) answers 400 with an empty body for exactly the request targets
//! `kubeclaw_broker::envoy::authz::ingress_refuses` names. The ext_authz adapter refuses those same targets with the
//! same answer, so Envoy never forwards what the Rust plane would reject. Measured for every byte value in the path,
//! in the query and at the end of the target, plus the target shapes.

use conformance_egress::fixtures::host_entry;
use conformance_egress::upstream::{spawn_http, Reply};
use conformance_egress::{serial, DataPlane, Fixtures, RustPlane};
use kubeclaw_broker::envoy::authz::ingress_refuses;
use kubeclaw_broker::CredentialPosition;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn status_and_body(addr: std::net::SocketAddr, token: &str, target: &[u8]) -> (u16, Vec<u8>) {
    let mut req = b"GET ".to_vec();
    req.extend_from_slice(target);
    req.extend_from_slice(
        format!(" HTTP/1.1\r\nHost: b\r\nConnection: close\r\nx-kubeclaw-token: {token}\r\n\r\n")
            .as_bytes(),
    );
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(&req).await.unwrap();
    let mut raw = Vec::new();
    let _ = s.read_to_end(&mut raw).await;
    let text = String::from_utf8_lossy(&raw).to_string();
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| raw[i + 4..].to_vec())
        .unwrap_or_default();
    (status, body)
}

#[tokio::test(flavor = "multi_thread")]
async fn the_rust_plane_refuses_exactly_the_targets_the_adapter_refuses() {
    let _serial = serial().await;
    let up = spawn_http(Reply::Ok).await;
    let mut fx = Fixtures::new();
    fx.secrets.put_file("up-secret", "token", "s");
    fx.entries.push(host_entry(
        "up-p",
        &up,
        Some("up-secret"),
        CredentialPosition::Header,
    ));
    let token = fx.token("job-1", "user:alice", &["up-p"]);
    let h = RustPlane::new().start(fx).await.unwrap();
    let mut targets: Vec<Vec<u8>> = Vec::new();
    for b in 0u8..=255 {
        targets.push([b"/up-p/x".as_slice(), &[b], b"y"].concat());
        targets.push([b"/up-p/x?a=".as_slice(), &[b], b"y"].concat());
        targets.push([b"/up-p/x".as_slice(), &[b]].concat());
    }
    let shapes: [&[u8]; 20] = [
        b"noslash",
        b"up-p/x",
        b"*",
        b"http://h/up-p/x",
        b"http://h",
        b"h:80",
        b"h:80/x",
        b"//x",
        b"?x",
        b"x?y",
        b"#",
        b"/",
        b"/#",
        b"foo:bar",
        b"a@b/x",
        b"http:/x",
        b"http://",
        b"/up-p/x?",
        b"/up-p/x#frag",
        b"/up-p/x%00y",
    ];
    targets.extend(shapes.iter().map(|s| s.to_vec()));
    for target in targets {
        let (status, body) = status_and_body(h.workload, &token, &target).await;
        let refused = ingress_refuses(&target);
        assert_eq!(status == 400, refused, "{target:?}: rust status {status}");
        if refused {
            assert!(body.is_empty(), "{target:?}: the refusal has no body");
        }
    }
}
