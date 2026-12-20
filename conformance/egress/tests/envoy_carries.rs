//! Carried checks of N3 Task 10 that need the real Envoy image (C1, C2, C3, C10). Docker is required.
//! Run with `scripts/ci.sh conformance-envoy`.

use std::net::IpAddr;

use conformance_egress::client::{send, send_raw, RawReq};
use conformance_egress::fixtures::{host_entry, local_ip, slug, Fixtures, Pki};
use conformance_egress::plane::wait_events;
use conformance_egress::planes::envoy::EnvoyPlane;
use conformance_egress::upstream::{spawn_tls, Reply, Upstream};
use conformance_egress::{serial, DataPlane};
use kubeclaw_broker::envoy::testkit::{als_summaries, docker_available};
use kubeclaw_broker::{CredentialPosition, Destination, UpstreamScheme};

/// Which key a test CA signs with.
#[derive(Clone, Copy, Debug)]
enum CaKey {
    EcdsaP256,
    Rsa2048,
}

/// A CA key pair: an ECDSA P-256 key from rcgen, or an RSA-2048 key made by the `openssl` CLI (rcgen on `ring` cannot
/// generate RSA keys, only use them).
fn ca_key(kind: CaKey) -> rcgen::KeyPair {
    match kind {
        CaKey::EcdsaP256 => rcgen::KeyPair::generate().expect("ecdsa key"),
        CaKey::Rsa2048 => {
            let out = std::process::Command::new("sh")
                .args([
                    "-c",
                    "openssl genrsa -traditional 2048 2>/dev/null | openssl pkcs8 -topk8 -nocrypt -outform DER",
                ])
                .output()
                .expect("the openssl CLI (RSA test key)");
            assert!(out.status.success(), "openssl failed");
            let der = rustls::pki_types::PrivateKeyDer::Pkcs8(
                rustls::pki_types::PrivatePkcs8KeyDer::from(out.stdout),
            );
            rcgen::KeyPair::from_der_and_sign_algo(&der, &rcgen::PKCS_RSA_SHA256)
                .expect("an RSA key rcgen can sign with")
        }
    }
}

/// A CA of `kind`, and a leaf for `name` signed by its real key, as the `Pki` a TLS upstream serves.
fn pki_signed_by(kind: CaKey, name: &str) -> (Pki, rcgen::Certificate) {
    use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa};
    let key = ca_key(kind);
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params
        .distinguished_name
        .push(DnType::CommonName, format!("carried C1 test CA {kind:?}"));
    let ca = params.self_signed(&key).unwrap();
    let leaf_key = rcgen::KeyPair::generate().unwrap();
    let leaf = CertificateParams::new(vec![name.to_string()])
        .unwrap()
        .signed_by(&leaf_key, &ca, &key)
        .unwrap();
    (
        Pki {
            ca_pem: ca.pem(),
            leaf_der: leaf.der().to_vec(),
            key_der: leaf_key.serialize_der(),
        },
        ca,
    )
}

/// The trust bundle Envoy is given for `ca`: the production synthesis of its trust anchor (subject, public key, a
/// placeholder signature of 64 zero bytes under an ECDSA OID), never the CA certificate itself.
fn synthesized_roots(ca: &rcgen::Certificate) -> String {
    let mut store = rustls::RootCertStore::empty();
    store
        .add(rustls::pki_types::CertificateDer::from(ca.der().to_vec()))
        .expect("an anchor");
    kubeclaw_broker::envoy::roots::anchor_pem(7, &store.roots[0])
}

fn https_entry(id: &str, name: &str, up: &Upstream) -> kubeclaw_broker::CatalogEntry {
    let mut e = host_entry(id, up, None, CredentialPosition::Header);
    e.scheme = UpstreamScheme::Https;
    e.destination = Destination::Host {
        host: name.to_string(),
        port: up.port(),
    };
    e
}

/// C1: a leaf signed by the real key of a CA is accepted through Envoy when only the SYNTHESIZED anchor of that CA is
/// trusted, and a leaf of an unrelated CA of the same key type is refused with one `tls_failed` event.
async fn synthesized_anchor_is_trusted(kind: CaKey) {
    docker_available().expect("docker and the pinned Envoy image");
    let _serial = serial().await;
    let name = format!("c1-{kind:?}");
    let (good_pki, good_ca) = pki_signed_by(kind, "good.test");
    let (other_pki, _other_ca) = pki_signed_by(kind, "other.test");
    let good = spawn_tls(Reply::Ok, &good_pki).await;
    let other = spawn_tls(Reply::Ok, &other_pki).await;
    let mut fx = Fixtures::new();
    let ip = IpAddr::V4(local_ip());
    let (gid, oid) = (
        format!("good-{}", slug(&name)),
        format!("other-{}", slug(&name)),
    );
    fx.entries.push(https_entry(&gid, "good.test", &good));
    fx.entries.push(https_entry(&oid, "other.test", &other));
    fx.resolver.set("good.test", &[ip]);
    fx.resolver.set("other.test", &[ip]);
    let token = fx.token("job-1", "user:alice", &[&gid, &oid]);
    let plane = EnvoyPlane::new().with_roots(synthesized_roots(&good_ca));
    let handle = plane.start(fx).await.expect("plane starts");
    let ok = send(
        handle.workload,
        RawReq::get(&format!("/{gid}/x")).token(&token),
    )
    .await
    .expect("response");
    assert_eq!(
        (ok.status, ok.text().as_str()),
        (200, "up-ok"),
        "{kind:?}: the real CA's leaf"
    );
    let bad = send(
        handle.workload,
        RawReq::get(&format!("/{oid}/x")).token(&token),
    )
    .await
    .expect("response");
    assert_eq!(
        bad.status,
        502,
        "{kind:?}: an unrelated CA's leaf: {}",
        bad.text()
    );
    assert_eq!(
        other.hits(),
        0,
        "{kind:?}: a request crossed the failed handshake"
    );
    let events = wait_events(handle.obs.as_ref(), &oid, 1).await;
    assert!(
        events.iter().any(|e| e.reason == "tls_failed"),
        "{kind:?}: {events:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker and the pinned Envoy image"]
async fn c1_synthesized_anchor_of_an_ecdsa_ca_is_trusted() {
    synthesized_anchor_is_trusted(CaKey::EcdsaP256).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker and the pinned Envoy image"]
async fn c1_synthesized_anchor_of_an_rsa_ca_is_trusted() {
    synthesized_anchor_is_trusted(CaKey::Rsa2048).await;
}

fn series(metrics: &str, prefix: &str) -> f64 {
    metrics
        .lines()
        .find_map(|l| l.strip_prefix(prefix))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0.0)
}

/// C2: a `/healthz` request through Envoy produces an access-log entry on route `control`, and the request counter
/// (`none`/`ok`, where an unlabelled request would land) does not move.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker and the pinned Envoy image"]
async fn c2_healthz_entry_is_on_the_control_route_and_is_not_metered() {
    docker_available().expect("docker and the pinned Envoy image");
    let _serial = serial().await;
    let handle = EnvoyPlane::new()
        .start(Fixtures::new())
        .await
        .expect("plane starts");
    let none_ok = "kubeclaw_broker_requests_total{entry=\"none\",outcome=\"ok\"} ";
    let before = series(&handle.obs.metrics(), none_ok);
    let seen_before = als_summaries().len();
    for _ in 0..3 {
        let r = send(handle.workload, RawReq::get("/healthz"))
            .await
            .expect("response");
        assert_eq!(r.status, 200, "{}", r.text());
    }
    let deadline = tokio::time::Instant::now() + conformance_egress::WAIT;
    let healthz = loop {
        let found: Vec<_> = als_summaries()
            .into_iter()
            .skip(seen_before)
            .filter(|e| e.path == "/healthz")
            .collect();
        if found.len() >= 3 || tokio::time::Instant::now() >= deadline {
            break found;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    assert_eq!(healthz.len(), 3, "{healthz:?}");
    assert!(
        healthz.iter().all(|e| e.route_name == "control"),
        "{healthz:?}"
    );
    assert_eq!(series(&handle.obs.metrics(), none_ok), before, "metered");
}

/// C3: Envoy's own 413 (a body over 8 MiB) carries non-empty response code details in its access-log entry and is
/// metered `bad_request` for the entry, as the Rust plane meters it.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker and the pinned Envoy image"]
async fn c3_envoy_413_has_details_and_is_metered_bad_request() {
    docker_available().expect("docker and the pinned Envoy image");
    let _serial = serial().await;
    let up = conformance_egress::upstream::spawn_http(Reply::Ok).await;
    let mut fx = Fixtures::new();
    let id = "up-c3-413".to_string();
    fx.entries
        .push(host_entry(&id, &up, None, CredentialPosition::Header));
    let token = fx.token("job-1", "user:alice", &[&id]);
    let handle = EnvoyPlane::new().start(fx).await.expect("plane starts");
    let series_name =
        format!("kubeclaw_broker_requests_total{{entry=\"{id}\",outcome=\"bad_request\"}} ");
    let before = series(&handle.obs.metrics(), &series_name);
    let seen_before = als_summaries().len();
    let big = RawReq::get(&format!("/{id}/x"))
        .method("POST")
        .token(&token)
        .body(vec![b'a'; 8 * 1024 * 1024 + 1]);
    let r = send(handle.workload, big).await.expect("response");
    assert_eq!((r.status, r.text().as_str()), (413, "request too large"));
    assert_eq!(up.hits(), 0, "the upstream saw part of an over-limit body");
    let deadline = tokio::time::Instant::now() + conformance_egress::WAIT;
    let entry = loop {
        let found = als_summaries()
            .into_iter()
            .skip(seen_before)
            .find(|e| e.response_code == 413);
        if found.is_some() || tokio::time::Instant::now() >= deadline {
            break found;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    let entry = entry.expect("an access-log entry for the 413");
    assert!(!entry.response_code_details.is_empty(), "{entry:?}");
    assert_ne!(entry.response_code_details, "via_upstream", "{entry:?}");
    assert_eq!(series(&handle.obs.metrics(), &series_name), before + 1.0);
}

/// C10 (M3): a WebSocket handshake that announces a body by `content-length`, of any size, is a 400 with the Rust
/// plane's body before any upstream is dialled. (A chunked body is `websocket_handshake_chunked_body_is_refused`, on
/// the allow-list: Envoy's codec hides `transfer-encoding` from ext_authz.)
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker and the pinned Envoy image"]
async fn c10_websocket_handshake_with_a_body_is_refused_whatever_its_size() {
    docker_available().expect("docker and the pinned Envoy image");
    let _serial = serial().await;
    let up = conformance_egress::upstream::spawn_ws_echo(None).await;
    let mut fx = Fixtures::new();
    let id = "ws-c10".to_string();
    fx.secrets.put_file("up-secret", "token", "s3cret-c10");
    fx.entries.push(conformance_egress::fixtures::ws_entry(
        &id,
        &up,
        Some("up-secret"),
    ));
    fx.resolver
        .set(&local_ip().to_string(), &[IpAddr::V4(local_ip())]);
    let token = fx.token("job-1", "user:alice", &[&id]);
    let handle = EnvoyPlane::new().start(fx).await.expect("plane starts");
    for (framing, body) in [("content-length: 5", ""), ("content-length: 9437184", "")] {
        let raw = format!(
            "GET /{id}/chat HTTP/1.1\r\nhost: broker\r\nupgrade: websocket\r\nconnection: upgrade\r\nsec-websocket-version: 13\r\nsec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==\r\nx-kubeclaw-token: {token}\r\n{framing}\r\n\r\n{body}"
        );
        let r = send_raw(handle.workload, raw.as_bytes())
            .await
            .expect("response");
        assert_eq!(
            (r.status, r.text().as_str()),
            (400, "websocket handshake must not carry a body"),
            "{framing}"
        );
    }
    assert_eq!(up.hits(), 0, "a refused handshake reached the upstream");
}

/// M2 of the Task 10 review: when the upstream answers a chunked-body handshake with anything but 101, Envoy closes the
/// upstream connection after that answer, so the pipelined body bytes are never parsed there as a further request.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker and the pinned Envoy image"]
async fn c4b_non_101_answer_to_a_chunked_handshake_closes_the_upstream() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    docker_available().expect("docker and the pinned Envoy image");
    let _serial = serial().await;
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = tokio::sync::oneshot::channel::<(usize, bool)>();
    tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 8192];
        let mut got = Vec::new();
        while !got.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = s.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
        }
        // A keep-alive 200: a parser still reading would take the rest as the next request.
        let _ = s
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
            .await;
        let mut extra = 0usize;
        let closed = loop {
            match tokio::time::timeout(std::time::Duration::from_secs(5), s.read(&mut buf)).await {
                Ok(Ok(0)) | Ok(Err(_)) => break true,
                Ok(Ok(n)) => extra += n,
                Err(_) => break false,
            }
        };
        let _ = tx.send((extra, closed));
    });
    let mut fx = Fixtures::new();
    let id = "ws-c4b".to_string();
    let mut e = host_entry(
        &id,
        &conformance_egress::upstream::spawn_http(Reply::Ok).await,
        None,
        CredentialPosition::Header,
    );
    e.websocket = true;
    e.destination = Destination::Host {
        host: local_ip().to_string(),
        port,
    };
    fx.entries.push(e);
    fx.resolver
        .set(&local_ip().to_string(), &[IpAddr::V4(local_ip())]);
    let token = fx.token("job-1", "user:alice", &[&id]);
    let handle = EnvoyPlane::new().start(fx).await.expect("plane starts");
    let raw = format!(
        "GET /{id}/chat HTTP/1.1\r\nhost: broker\r\nupgrade: websocket\r\nconnection: upgrade\r\nsec-websocket-version: 13\r\nsec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==\r\nx-kubeclaw-token: {token}\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n"
    );
    let r = send_raw(handle.workload, raw.as_bytes())
        .await
        .expect("response");
    eprintln!("c4b: client saw {}", r.status);
    let (extra, closed) = tokio::time::timeout(std::time::Duration::from_secs(15), rx)
        .await
        .expect("the upstream was dialled")
        .expect("the upstream task");
    eprintln!("c4b: upstream read {extra} bytes after its answer; closed by Envoy: {closed}");
    assert!(
        closed,
        "Envoy kept the upstream connection open after a non-101 answer"
    );
}
