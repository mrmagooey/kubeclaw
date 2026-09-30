//! D3 W13/W16: proves `websocket::dial_upstream` rebuilds Host/SNI from
//! the catalog hostname (never the dialed IP) and validates the upstream
//! certificate against that hostname, with certificate validation ON --
//! not the `danger_accept_invalid_certs` shortcut `tests/proxy.rs`'s
//! existing harness uses for its own upstream. Trusts its own throwaway
//! CA only through the `test-support` feature's `client_config_with_roots`.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use kubeclaw_broker::catalog::UpstreamScheme;
use kubeclaw_broker::websocket::client_config_with_roots;
use kubeclaw_broker::websocket::test_support::dial_upstream;
use rcgen::{CertificateParams, KeyPair};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_rustls::TlsAcceptor;

fn ensure_crypto_provider() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Issues a throwaway CA and a leaf cert for `sans`, returning
/// (root_store containing only this CA, server TLS config for the leaf).
///
/// Note: `rcgen 0.13.2`'s actual signing API is
/// `CertificateParams::signed_by(self, public_key, issuer: &Certificate,
/// issuer_key: &KeyPair)` -- there is no public `rcgen::Issuer` type in
/// this version (it exists only as a private struct rcgen builds
/// internally from a `Certificate` + `KeyPair`), unlike the sketch this
/// test was drafted from. Adapted to the real API; the test's intent is
/// unchanged: a CA the client explicitly trusts, signing a leaf for a
/// specific hostname.
fn issue_test_ca_and_leaf(sans: Vec<String>) -> (rustls::RootCertStore, rustls::ServerConfig) {
    let ca_key = KeyPair::generate().unwrap();
    let ca_params = CertificateParams::new(vec![]).unwrap();
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();

    let leaf_key = KeyPair::generate().unwrap();
    let leaf_params = CertificateParams::new(sans).unwrap();
    let leaf_cert = leaf_params.signed_by(&leaf_key, &ca_cert, &ca_key).unwrap();

    let mut roots = rustls::RootCertStore::empty();
    roots.add(ca_cert.der().clone()).unwrap();

    let server_config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf_cert.der().clone()],
            rustls::pki_types::PrivateKeyDer::Pkcs8(leaf_key.serialize_der().into()),
        )
        .unwrap();
    (roots, server_config)
}

/// A minimal TLS server that records the SNI it received and hands the
/// test an accepted stream to read one line off of (a real HTTP client
/// would send a request line here; this test only needs to prove the TLS
/// handshake itself carried the right name).
async fn spawn_tls_probe(config: rustls::ServerConfig) -> (SocketAddr, Arc<Mutex<Option<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let seen_sni = Arc::new(Mutex::new(None));
    let seen_sni_for_task = seen_sni.clone();
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let tls = acceptor.accept(tcp).await.unwrap();
        let sni = tls.get_ref().1.server_name().map(|s| s.to_string());
        *seen_sni_for_task.lock().unwrap() = sni;
        let mut tls = tls;
        let mut buf = [0u8; 64];
        let _ = tls.read(&mut buf).await;
        let _ = tls.write_all(b"ok").await;
    });
    (addr, seen_sni)
}

#[tokio::test]
async fn dial_upstream_presents_the_configured_hostname_as_sni_and_the_cert_validates() {
    ensure_crypto_provider();
    let (roots, server_config) = issue_test_ca_and_leaf(vec!["ws.upstream.test".to_string()]);
    let (addr, seen_sni) = spawn_tls_probe(server_config).await;

    let tls_config = client_config_with_roots(roots);
    let mut stream = dial_upstream(addr, "ws.upstream.test", UpstreamScheme::Https, tls_config)
        .await
        .expect("a matching hostname/cert pair must dial successfully");
    stream.write_all(b"hi").await.unwrap();

    // Give the server task a moment to record SNI before asserting.
    for _ in 0..20 {
        if seen_sni.lock().unwrap().is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(
        seen_sni.lock().unwrap().as_deref(),
        Some("ws.upstream.test")
    );
}

#[tokio::test]
async fn a_hostname_not_matching_the_certs_san_fails_the_handshake() {
    ensure_crypto_provider();
    let (roots, server_config) = issue_test_ca_and_leaf(vec!["ws.upstream.test".to_string()]);
    let (addr, _seen_sni) = spawn_tls_probe(server_config).await;

    let tls_config = client_config_with_roots(roots);
    let result = dial_upstream(addr, "wrong-host.test", UpstreamScheme::Https, tls_config).await;

    assert!(
        result.is_err(),
        "a hostname the leaf cert's SAN does not cover must fail certificate validation, \
         not silently succeed"
    );
}

#[tokio::test]
async fn positive_control_a_plain_ws_dial_needs_no_tls_at_all() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 8];
        let _ = tcp.read(&mut buf).await;
    });

    // Empty root store is fine -- the Http branch never touches TLS at all.
    let tls_config = client_config_with_roots(rustls::RootCertStore::empty());
    let mut stream = dial_upstream(addr, "irrelevant", UpstreamScheme::Http, tls_config)
        .await
        .expect("a plain ws:// dial needs no certificate at all");
    stream.write_all(b"hi").await.unwrap();
}
