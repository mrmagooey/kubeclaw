//! G6a TLS (spec §11): `with_extra_roots` trusts an operator CA for capability endpoints, hostname verification stays
//! ON, and without the CA the same endpoint fails. Integration-only (no https capability exists in e2e).
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct Pki {
    ca_pem: String,
    ca_cert: rcgen::Certificate,
    ca_key: rcgen::KeyPair,
}

fn pki() -> Pki {
    let mut params = rcgen::CertificateParams::new(vec![]).unwrap();
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "kubeclaw test CA");
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let ca_cert = params.self_signed(&ca_key).unwrap();
    Pki {
        ca_pem: ca_cert.pem(),
        ca_cert,
        ca_key,
    }
}

/// A server cert for `dns_name` signed by `pki`; answers EVERY POST with a minimal JSON-RPC result (`initialize` and
/// `tools/list` both accept `{"tools": []}`). Reads the whole request (headers + Content-Length body) before replying so
/// the client never sees a reset.
async fn serve_https(pki: &Pki, dns_name: &str) -> std::net::SocketAddr {
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = rcgen::CertificateParams::new(vec![dns_name.to_string()])
        .unwrap()
        .signed_by(&key, &pki.ca_cert, &pki.ca_key)
        .unwrap();
    let chain = vec![cert.der().clone()];
    let der =
        tokio_rustls::rustls::pki_types::PrivateKeyDer::try_from(key.serialize_der()).unwrap();
    let config = tokio_rustls::rustls::ServerConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(chain, der)
    .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let mut seen = Vec::new();
                let mut buf = [0u8; 4096];
                // Read until the headers end, then the declared body.
                loop {
                    let Ok(n) = tls.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    seen.extend_from_slice(&buf[..n]);
                    let Some(end) = seen.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&seen[..end]).to_lowercase();
                    let len: usize = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .and_then(|v| v.trim().parse().ok())
                        .unwrap_or(0);
                    if seen.len() >= end + 4 + len {
                        break;
                    }
                }
                let body = ok_body_for(&String::from_utf8_lossy(&seen));
                let _ = tls
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await;
                let _ = tls.shutdown().await;
            });
        }
    });
    addr
}

fn install_ring() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

async fn list(client: &kubeclaw_coordinator::HttpMcpClient, url: &str) -> anyhow::Result<()> {
    use kubeclaw_coordinator::CapabilityClient;
    client.list_tools(url, "identity-token").await.map(|_| ())
}

#[tokio::test]
async fn an_operator_ca_is_trusted_for_the_right_host_and_never_for_the_wrong_one() {
    install_ring();
    let pki = pki();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ca.pem");
    std::fs::write(&path, &pki.ca_pem).unwrap();
    let roots = kubeclaw_coordinator::capability::load_extra_roots(&path).unwrap();
    // The certificate names `localhost`, which resolves to the loopback fixture on every host (no DNS override needed).
    let addr = serve_https(&pki, "localhost").await;
    let url = format!("https://localhost:{}/mcp", addr.port());
    let with_ca = kubeclaw_coordinator::HttpMcpClient::with_extra_roots(
        Duration::from_secs(10),
        roots.clone(),
    );
    assert!(
        list(&with_ca, &url).await.is_ok(),
        "positive control: the operator CA vouches for the right name"
    );
    // Without the CA the same endpoint fails (system roots do not know it).
    let without = kubeclaw_coordinator::HttpMcpClient::new(Duration::from_secs(10));
    assert!(list(&without, &url).await.is_err());
    // A certificate for ANOTHER name fails even with the CA: hostname verification is never disabled.
    let wrong = serve_https(&pki, "other.example").await;
    let wrong_url = format!("https://localhost:{}/mcp", wrong.port());
    assert!(list(&with_ca, &wrong_url).await.is_err());
    // `with_extra_roots` with no roots is the plain client (and must build).
    let _ = kubeclaw_coordinator::HttpMcpClient::with_extra_roots(Duration::from_secs(1), vec![]);
}

/// Reads one request (headers) off `tcp`, counting it in `hits`, then answers with `reply(head)`.
async fn serve_plain(
    reply: impl Fn(&str) -> String + Send + Sync + 'static,
    hits: Arc<std::sync::atomic::AtomicUsize>,
) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let reply = Arc::new(reply);
    tokio::spawn(async move {
        loop {
            let Ok((mut tcp, _)) = listener.accept().await else {
                return;
            };
            let (hits, reply) = (hits.clone(), reply.clone());
            tokio::spawn(async move {
                let mut seen = Vec::new();
                let mut buf = [0u8; 4096];
                while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                    let Ok(n) = tcp.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    seen.extend_from_slice(&buf[..n]);
                }
                hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let head = String::from_utf8_lossy(&seen).into_owned();
                let _ = tcp.write_all(reply(&head).as_bytes()).await;
                let _ = tcp.shutdown().await;
            });
        }
    });
    addr
}

/// A success body answering the request text's own JSON-RPC id (the client rejects an answer for another id).
fn ok_body_for(request: &str) -> String {
    let id: String = request
        .split_once("\"id\":")
        .map(|(_, rest)| rest.chars().take_while(char::is_ascii_digit).collect())
        .unwrap_or_default();
    format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{"tools":[]}}}}"#)
}

/// A capability answering 3xx must not steer the coordinator (carrying its identity bearer and delegation header) to
/// another host: redirects are never followed, and the call is a clean error.
#[tokio::test]
async fn a_capability_redirect_is_not_followed_and_the_call_fails_cleanly() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let ok = move |req: &str| {
        let ok_body = ok_body_for(req);
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{ok_body}",
            ok_body.len()
        )
    };
    // Positive control: the identical request straight at the "other" listener succeeds, so a zero count below means
    // "not followed", not "the fixture cannot answer".
    let control_hits = Arc::new(AtomicUsize::new(0));
    let control = serve_plain(ok, control_hits.clone()).await;
    let client = kubeclaw_coordinator::HttpMcpClient::new(Duration::from_secs(10));
    assert!(
        list(&client, &format!("http://127.0.0.1:{}/mcp", control.port()))
            .await
            .is_ok()
    );
    assert!(control_hits.load(Ordering::SeqCst) > 0);

    let target_hits = Arc::new(AtomicUsize::new(0));
    let target = serve_plain(ok, target_hits.clone()).await;
    let location = format!("http://127.0.0.1:{}/elsewhere", target.port());
    let redirector_hits = Arc::new(AtomicUsize::new(0));
    let redirector = serve_plain(
        move |_| format!("HTTP/1.1 302 Found\r\nlocation: {location}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"),
        redirector_hits.clone(),
    )
    .await;
    let res = list(
        &client,
        &format!("http://127.0.0.1:{}/mcp", redirector.port()),
    )
    .await;
    assert!(res.is_err(), "a 3xx is an error result, not a followed hop");
    let (class, status) =
        kubeclaw_coordinator::capability::classify(res.as_ref().unwrap_err()).expect("typed");
    assert_eq!(
        (class, class.code(status).as_str()),
        (
            kubeclaw_coordinator::capability::ErrorClass::InvalidResponse,
            "http_302"
        ),
        "a redirect is a misconfigured endpoint: invalid_response with the status"
    );
    assert!(
        redirector_hits.load(Ordering::SeqCst) >= 1,
        "the redirector was reached"
    );
    assert_eq!(
        target_hits.load(Ordering::SeqCst),
        0,
        "the redirect target must receive no request"
    );
}

/// An untrusted certificate (the operator CA is not loaded) is a `tls` failure and the code names nothing else.
#[tokio::test]
async fn an_untrusted_certificate_is_tls() {
    use kubeclaw_coordinator::capability::{classify, ErrorClass};
    install_ring();
    let pki = pki();
    let addr = serve_https(&pki, "localhost").await;
    let without_ca = kubeclaw_coordinator::HttpMcpClient::new(Duration::from_secs(10));
    let e = list(
        &without_ca,
        &format!("https://localhost:{}/mcp", addr.port()),
    )
    .await
    .expect_err("untrusted");
    let (class, status) = classify(&e).expect("typed");
    assert_eq!(
        (class, class.code(status).as_str()),
        (ErrorClass::Tls, "tls"),
        "{e:#}"
    );
}
