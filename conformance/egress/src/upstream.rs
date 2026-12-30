//! Harness-owned upstreams on this host's non-loopback address.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use crate::fixtures::{local_ip, Pki};

/// One request as the upstream received it, byte for byte.
#[derive(Clone, Debug)]
pub struct Seen {
    pub method: String,
    /// The request-target exactly as received.
    pub target: String,
    /// Names lower-cased, wire order.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[derive(Clone)]
pub enum Reply {
    /// 200, body `up-ok`.
    Ok,
    Status(u16, &'static str),
    Redirect(&'static str),
    /// Reads the request, then closes the connection without answering.
    Close,
    Custom {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
}

/// A running upstream; the listener task stops on drop.
pub struct Upstream {
    pub addr: SocketAddr,
    seen: Arc<Mutex<Vec<Seen>>>,
    hits: Arc<AtomicUsize>,
    accepts: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl Drop for Upstream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Upstream {
    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    pub fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    /// Requests received (HTTP), or connections accepted (echo upstreams).
    /// TCP connections accepted so far, whatever they carried (a TLS handshake or a bare connect counts).
    pub fn connections(&self) -> usize {
        self.accepts.load(Ordering::SeqCst)
    }

    pub fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

async fn bind() -> (TcpListener, SocketAddr) {
    let listener = TcpListener::bind("0.0.0.0:0").await.expect("bind upstream");
    let port = listener.local_addr().unwrap().port();
    (listener, SocketAddr::new(local_ip().into(), port))
}

/// A listener that never accepts and whose accept queue is full, so a SYN to it is dropped and a dial hangs. While it
/// is held the dial stays pending; `release` closes it, and the dialler's next SYN retransmit (at about 3 s) is
/// answered with a reset, so the dial then fails as a refused connection.
pub struct Blackhole {
    port: u16,
    listener: Option<TcpListener>,
    queued: Vec<std::net::TcpStream>,
}

impl Blackhole {
    pub async fn new() -> Blackhole {
        let socket = tokio::net::TcpSocket::new_v4().expect("socket");
        socket
            .bind("0.0.0.0:0".parse().unwrap())
            .expect("bind blackhole");
        let port = socket.local_addr().unwrap().port();
        let listener = socket.listen(0).expect("listen blackhole");
        let target = SocketAddr::new(local_ip().into(), port);
        let mut queued = Vec::new();
        for _ in 0..6 {
            let t = target;
            let attempt = tokio::task::spawn_blocking(move || {
                std::net::TcpStream::connect_timeout(&t, Duration::from_millis(300))
            })
            .await
            .expect("join");
            match attempt {
                Ok(c) => queued.push(c),
                Err(_) => break,
            }
        }
        let full = tokio::task::spawn_blocking(move || {
            std::net::TcpStream::connect_timeout(&target, Duration::from_millis(300)).is_err()
        })
        .await
        .expect("join");
        assert!(full, "the blackhole's accept queue did not fill");
        Blackhole {
            port,
            listener: Some(listener),
            queued,
        }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Closes the listener: the pending dial fails at its next SYN retransmit.
    pub fn release(&mut self) {
        self.listener = None;
        self.queued.clear();
    }
}

/// A port nothing listens on, kept that way for the rest of the process (see `ReservedPort`).
pub fn closed_port() -> u16 {
    kubeclaw_broker::envoy::testkit::closed_port()
}

fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

async fn read_request<S: AsyncRead + Unpin>(s: &mut S) -> Option<Seen> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let end = loop {
        if let Some(e) = find_head_end(&buf) {
            break e;
        }
        let n = s.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        // A TLS record, not a request line: refuse it as a real HTTP server does, so a TLS client fails fast.
        if buf[0] == 0x16 {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&buf[..end]).to_string();
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let method = first.next()?.to_string();
    let target = first.next()?.to_string();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let len = headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = buf[end + 4..].to_vec();
    while body.len() < len {
        let n = s.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(len);
    Some(Seen {
        method,
        target,
        headers,
        body,
    })
}

fn render(reply: &Reply) -> Vec<u8> {
    let (status, mut headers, body) = match reply {
        Reply::Ok => (200, vec![], b"up-ok".to_vec()),
        Reply::Status(s, b) => (*s, vec![], b.as_bytes().to_vec()),
        Reply::Close => unreachable!("Close is handled before render"),
        Reply::Redirect(l) => (
            302,
            vec![("Location".to_string(), (*l).to_string())],
            vec![],
        ),
        Reply::Custom {
            status,
            headers,
            body,
        } => (*status, headers.clone(), body.clone()),
    };
    headers.push(("Content-Length".to_string(), body.len().to_string()));
    headers.push(("Connection".to_string(), "close".to_string()));
    let mut out = format!("HTTP/1.1 {status} X\r\n").into_bytes();
    for (k, v) in headers {
        out.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
    }
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(&body);
    out
}

async fn serve_conn<S: AsyncRead + AsyncWrite + Unpin>(
    mut s: S,
    reply: &Reply,
    seen: &Mutex<Vec<Seen>>,
    hits: &AtomicUsize,
) {
    if let Some(req) = read_request(&mut s).await {
        seen.lock().unwrap().push(req);
        hits.fetch_add(1, Ordering::SeqCst);
        if matches!(reply, Reply::Close) {
            let _ = s.shutdown().await;
            return;
        }
        let _ = s.write_all(&render(reply)).await;
        let _ = s.shutdown().await;
    }
}

pub async fn spawn_http(reply: Reply) -> Upstream {
    spawn_server(reply, None, None).await
}

/// `spawn_http` bound to one address and port (port 0: any) instead of every address, so two upstreams of one port can
/// live on two addresses of this host and a dial can be told apart by where it landed.
pub async fn spawn_http_at(reply: Reply, ip: std::net::Ipv4Addr, port: u16) -> Upstream {
    spawn_server(reply, None, Some((ip, port))).await
}

/// `spawn_tls` bound as `spawn_http_at` is.
pub async fn spawn_tls_at(reply: Reply, pki: &Pki, ip: std::net::Ipv4Addr, port: u16) -> Upstream {
    spawn_server(reply, Some(tls_acceptor(pki)), Some((ip, port))).await
}

/// A TLS upstream presenting the `Pki` leaf.
pub async fn spawn_tls(reply: Reply, pki: &Pki) -> Upstream {
    spawn_server(reply, Some(tls_acceptor(pki)), None).await
}

fn tls_acceptor(pki: &Pki) -> tokio_rustls::TlsAcceptor {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cert = rustls::pki_types::CertificateDer::from(pki.leaf_der.clone());
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(rustls::pki_types::PrivatePkcs8KeyDer::from(
        pki.key_der.clone(),
    ));
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .unwrap();
    tokio_rustls::TlsAcceptor::from(Arc::new(config))
}

async fn spawn_server(
    reply: Reply,
    tls: Option<tokio_rustls::TlsAcceptor>,
    at: Option<(std::net::Ipv4Addr, u16)>,
) -> Upstream {
    let (listener, addr) = match at {
        None => bind().await,
        Some((ip, port)) => {
            let l = TcpListener::bind(SocketAddr::new(ip.into(), port))
                .await
                .expect("bind upstream");
            let addr = l.local_addr().unwrap();
            (l, addr)
        }
    };
    let accepts = Arc::new(AtomicUsize::new(0));
    let accepts2 = accepts.clone();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let hits = Arc::new(AtomicUsize::new(0));
    let (seen2, hits2) = (seen.clone(), hits.clone());
    let task = tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            accepts2.fetch_add(1, Ordering::SeqCst);
            let (reply, seen, hits, tls) =
                (reply.clone(), seen2.clone(), hits2.clone(), tls.clone());
            tokio::spawn(async move {
                match tls {
                    Some(acceptor) => {
                        if let Ok(s) = acceptor.accept(tcp).await {
                            serve_conn(s, &reply, &seen, &hits).await;
                        }
                    }
                    None => serve_conn(tcp, &reply, &seen, &hits).await,
                }
            });
        }
    });
    Upstream {
        addr,
        seen,
        hits,
        accepts,
        task,
    }
}

/// A raw TCP echo server.
pub async fn spawn_tcp_echo() -> Upstream {
    let (listener, addr) = bind().await;
    let hits = Arc::new(AtomicUsize::new(0));
    let hits2 = hits.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                return;
            };
            hits2.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let (mut r, mut w) = s.split();
                let _ = tokio::io::copy(&mut r, &mut w).await;
            });
        }
    });
    Upstream {
        addr,
        seen: Arc::default(),
        hits,
        accepts: Arc::default(),
        task,
    }
}

/// A WebSocket echo server (text frames); `extra_101_header` is added to the 101 response.
pub async fn spawn_ws_echo(extra_101_header: Option<(&'static str, &'static str)>) -> Upstream {
    use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
    use axum::response::IntoResponse;
    let (listener, addr) = bind().await;
    let hits = Arc::new(AtomicUsize::new(0));
    let hits2 = hits.clone();
    let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
    let seen2 = seen.clone();
    let app = axum::Router::new().fallback(
        move |ws: WebSocketUpgrade, req: axum::http::request::Parts| {
            let (hits, seen) = (hits2.clone(), seen2.clone());
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                seen.lock().unwrap().push(Seen {
                    method: req.method.to_string(),
                    target: req.uri.to_string(),
                    headers: req
                        .headers
                        .iter()
                        .map(|(k, v)| {
                            (
                                k.as_str().to_ascii_lowercase(),
                                String::from_utf8_lossy(v.as_bytes()).to_string(),
                            )
                        })
                        .collect(),
                    body: Vec::new(),
                });
                let mut resp = ws
                    .on_upgrade(|mut socket: WebSocket| async move {
                        while let Some(Ok(msg)) = socket.recv().await {
                            if let Message::Text(t) = msg {
                                if socket.send(Message::Text(t)).await.is_err() {
                                    return;
                                }
                            }
                        }
                    })
                    .into_response();
                if let Some((k, v)) = extra_101_header {
                    resp.headers_mut().insert(
                        axum::http::HeaderName::from_static(k),
                        axum::http::HeaderValue::from_static(v),
                    );
                }
                resp
            }
        },
    );
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Upstream {
        addr,
        seen,
        hits,
        accepts: Arc::default(),
        task,
    }
}
