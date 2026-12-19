//! A raw HTTP/1.1 client (exact wire bytes, no normalisation), CONNECT and WebSocket helpers.

use std::net::SocketAddr;

use anyhow::{anyhow, bail, Context};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::plane::WAIT;

#[derive(Clone, Debug)]
pub struct RawReq {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl RawReq {
    pub fn get(target: &str) -> RawReq {
        RawReq {
            method: "GET".to_string(),
            target: target.to_string(),
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn method(mut self, m: &str) -> RawReq {
        self.method = m.to_string();
        self
    }

    pub fn header(mut self, name: &str, value: &str) -> RawReq {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    pub fn token(self, t: &str) -> RawReq {
        self.header("x-kubeclaw-token", t)
    }

    pub fn body(mut self, b: impl Into<Vec<u8>>) -> RawReq {
        self.body = b.into();
        self
    }
}

#[derive(Clone, Debug)]
pub struct RawResp {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl RawResp {
    /// First value, name compared case-insensitively.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.header_all(name).into_iter().next()
    }

    pub fn header_all(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .collect()
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).to_string()
    }
}

async fn dial(addr: SocketAddr) -> anyhow::Result<TcpStream> {
    tokio::time::timeout(WAIT, TcpStream::connect(addr))
        .await
        .context("connect timed out")?
        .context("connect failed")
}

fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_head(head: &str) -> anyhow::Result<(u16, Vec<(String, String)>)> {
    let mut lines = head.split("\r\n");
    let status_line = lines.next().ok_or_else(|| anyhow!("empty response"))?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| anyhow!("bad status line {status_line:?}"))?;
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    Ok((status, headers))
}

fn dechunk(mut raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let Some(pos) = raw.windows(2).position(|w| w == b"\r\n") else {
            return out;
        };
        let size_str = String::from_utf8_lossy(&raw[..pos]);
        let size =
            usize::from_str_radix(size_str.split(';').next().unwrap_or("").trim(), 16).unwrap_or(0);
        raw = &raw[pos + 2..];
        if size == 0 || raw.len() < size {
            out.extend_from_slice(&raw[..raw.len().min(size)]);
            return out;
        }
        out.extend_from_slice(&raw[..size]);
        raw = raw.get(size + 2..).unwrap_or(&[]);
    }
}

fn build_response(raw: &[u8]) -> anyhow::Result<RawResp> {
    let end = find_head_end(raw).ok_or_else(|| anyhow!("response without a complete head"))?;
    let (status, headers) = parse_head(&String::from_utf8_lossy(&raw[..end]))?;
    let body = &raw[end + 4..];
    let chunked = headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked")
    });
    let body = if chunked {
        dechunk(body)
    } else {
        body.to_vec()
    };
    Ok(RawResp {
        status,
        headers,
        body,
    })
}

fn serialize(req: &RawReq) -> Vec<u8> {
    let has_host = req
        .headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("host"));
    let default_host = if has_host { "" } else { "Host: broker\r\n" };
    let mut head = format!(
        "{} {} HTTP/1.1\r\n{default_host}Connection: close\r\n",
        req.method, req.target
    );
    for (k, v) in &req.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    let framed = req.headers.iter().any(|(k, _)| {
        k.eq_ignore_ascii_case("content-length") || k.eq_ignore_ascii_case("transfer-encoding")
    });
    if !framed && (!req.body.is_empty() || req.method == "POST" || req.method == "PUT") {
        head.push_str(&format!("Content-Length: {}\r\n", req.body.len()));
    }
    head.push_str("\r\n");
    let mut out = head.into_bytes();
    out.extend_from_slice(&req.body);
    out
}

/// Bytes of the request head as `send` writes it: request line, every header line and the blank line.
pub fn head_len(req: &RawReq) -> usize {
    serialize(req).len() - req.body.len()
}

/// Sends one request and reads the whole response (until close). The writer runs concurrently with the reader, so an
/// early answer to a large body is observed rather than lost to a reset.
pub async fn send(addr: SocketAddr, req: RawReq) -> anyhow::Result<RawResp> {
    let stream = dial(addr).await?;
    let (mut rd, mut wr) = stream.into_split();
    let bytes = serialize(&req);
    let write = async move {
        let _ = wr.write_all(&bytes).await;
        wr
    };
    let read = async move {
        let mut raw = Vec::new();
        let _ = rd.read_to_end(&mut raw).await;
        raw
    };
    let work = async { tokio::join!(write, read) };
    let (_wr, raw) = tokio::time::timeout(WAIT, work)
        .await
        .context("response timed out")?;
    build_response(&raw)
}

/// Writes `bytes` verbatim (no normalisation, no added headers) and returns the first response: the head and as many
/// body bytes as its `content-length` promises (or everything up to the close). For requests a codec may refuse.
pub async fn send_raw(addr: SocketAddr, bytes: &[u8]) -> anyhow::Result<RawResp> {
    let mut stream = dial(addr).await?;
    stream.write_all(bytes).await.context("write")?;
    let read = async {
        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            if let Some(end) = find_head_end(&raw) {
                let head = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
                let want = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse::<usize>().ok());
                if want.is_some_and(|n| raw.len() >= end + 4 + n) {
                    return raw;
                }
            }
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => return raw,
                Ok(n) => raw.extend_from_slice(&buf[..n]),
            }
        }
    };
    let raw = tokio::time::timeout(WAIT, read)
        .await
        .context("response timed out")?;
    build_response(&raw)
}

/// Reads one byte at a time to the end of the head so no byte after it is consumed.
async fn read_head(stream: &mut TcpStream) -> anyhow::Result<String> {
    let mut buf = Vec::new();
    let read = async {
        loop {
            let b = stream
                .read_u8()
                .await
                .context("connection closed inside the head")?;
            buf.push(b);
            if buf.ends_with(b"\r\n\r\n") {
                return Ok::<_, anyhow::Error>(());
            }
            if buf.len() > 64 * 1024 {
                bail!("head too large");
            }
        }
    };
    tokio::time::timeout(WAIT, read)
        .await
        .context("head timed out")??;
    buf.truncate(buf.len() - 4);
    Ok(String::from_utf8_lossy(&buf).to_string())
}

pub struct ConnectReply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub stream: TcpStream,
}

/// Sends `CONNECT <authority>` and reads the reply head only; the stream is positioned right after it.
pub async fn connect_via(
    addr: SocketAddr,
    authority: &str,
    headers: &[(&str, &str)],
) -> anyhow::Result<ConnectReply> {
    let mut stream = dial(addr).await?;
    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await?;
    let head = read_head(&mut stream).await?;
    let (status, headers) = parse_head(&head)?;
    Ok(ConnectReply {
        status,
        headers,
        stream,
    })
}

/// A WebSocket upgrade request; the stream is returned only on a 101.
pub async fn ws_handshake(
    addr: SocketAddr,
    target: &str,
    headers: &[(&str, &str)],
) -> anyhow::Result<(RawResp, Option<TcpStream>)> {
    let mut stream = dial(addr).await?;
    let mut req = format!(
        "GET {target} HTTP/1.1\r\nHost: broker\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n"
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await?;
    let head = read_head(&mut stream).await?;
    let (status, resp_headers) = parse_head(&head)?;
    if status == 101 {
        return Ok((
            RawResp {
                status,
                headers: resp_headers,
                body: Vec::new(),
            },
            Some(stream),
        ));
    }
    let mut body = Vec::new();
    let declared: Option<usize> = resp_headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse().ok());
    match declared {
        // The connection is kept alive after a refusal: read exactly the declared body, not to EOF.
        Some(n) => {
            body.resize(n, 0);
            let _ = tokio::time::timeout(WAIT, stream.read_exact(&mut body)).await;
        }
        None => {
            let _ = tokio::time::timeout(WAIT, stream.read_to_end(&mut body)).await;
        }
    }
    let mut resp = RawResp {
        status,
        headers: resp_headers,
        body,
    };
    if resp
        .header("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
    {
        resp.body = dechunk(&resp.body);
    }
    Ok((resp, None))
}

/// One masked text frame out, one frame in (RFC 6455 5.2; payloads under 126 bytes).
pub async fn ws_echo_roundtrip(stream: &mut TcpStream, text: &str) -> anyhow::Result<String> {
    let payload = text.as_bytes();
    if payload.len() >= 126 {
        bail!("ws_echo_roundtrip supports payloads under 126 bytes");
    }
    let key = [0x12u8, 0x34, 0x56, 0x78];
    let mut frame = vec![0x81, 0x80 | payload.len() as u8];
    frame.extend_from_slice(&key);
    frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ key[i % 4]));
    stream.write_all(&frame).await?;
    let read = async {
        let mut head = [0u8; 2];
        stream.read_exact(&mut head).await?;
        let len = usize::from(head[1] & 0x7f);
        if len >= 126 || head[1] & 0x80 != 0 {
            bail!("unexpected frame header {head:?}");
        }
        let mut body = vec![0u8; len];
        stream.read_exact(&mut body).await?;
        Ok(String::from_utf8_lossy(&body).to_string())
    };
    tokio::time::timeout(WAIT, read)
        .await
        .context("frame timed out")?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(req: &RawReq) -> String {
        String::from_utf8(serialize(req)).unwrap()
    }

    #[test]
    fn content_length_added_for_a_body() {
        let t = text(&RawReq::get("/x").method("POST").body("abc"));
        assert_eq!(t.matches("Content-Length: 3\r\n").count(), 1, "{t}");
    }

    #[test]
    fn caller_host_replaces_the_default_host() {
        let t = text(&RawReq::get("/x").header("Host", "evil.example"));
        assert_eq!(t.to_ascii_lowercase().matches("host:").count(), 1, "{t}");
        assert!(t.contains("Host: evil.example\r\n"), "{t}");
        let t = text(&RawReq::get("/x"));
        assert_eq!(t.matches("Host: broker\r\n").count(), 1, "{t}");
    }

    #[test]
    fn caller_framing_headers_are_not_doubled() {
        let t = text(
            &RawReq::get("/x")
                .method("POST")
                .header("content-length", "3")
                .body("abc"),
        );
        assert_eq!(
            t.to_ascii_lowercase().matches("content-length").count(),
            1,
            "{t}"
        );
        let t = text(
            &RawReq::get("/x")
                .method("POST")
                .header("Transfer-Encoding", "chunked")
                .body("3\r\nabc\r\n0\r\n\r\n"),
        );
        assert!(!t.to_ascii_lowercase().contains("content-length"), "{t}");
    }
}
