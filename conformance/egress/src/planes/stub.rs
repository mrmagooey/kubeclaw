//! A deliberately broken plane: it admits everything. Proves the suite fails when it should.

use std::net::SocketAddr;
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::fixtures::Fixtures;
use crate::plane::{DataPlane, EgressEvent, Observe, PlaneHandle};

pub struct AcceptAllPlane;

struct NoObs;

impl Observe for NoObs {
    fn audit_lines(&self, _entry: &str) -> Vec<String> {
        Vec::new()
    }
    fn events(&self, _entry: &str) -> Vec<EgressEvent> {
        Vec::new()
    }
    fn metrics(&self) -> String {
        String::new()
    }
    fn log_text(&self) -> String {
        String::new()
    }
}

struct Guard(tokio::task::JoinHandle<()>);

impl Drop for Guard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn answer(mut s: tokio::net::TcpStream) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        match s.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let reply: &[u8] = if buf.starts_with(b"CONNECT ") {
        b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n"
    } else {
        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
    };
    let _ = s.write_all(reply).await;
    let _ = s.shutdown().await;
}

#[async_trait::async_trait]
impl DataPlane for AcceptAllPlane {
    fn name(&self) -> &'static str {
        "stub"
    }

    async fn start(&self, _fx: Fixtures) -> anyhow::Result<PlaneHandle> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr: SocketAddr = listener.local_addr()?;
        let task = tokio::spawn(async move {
            while let Ok((s, _)) = listener.accept().await {
                tokio::spawn(answer(s));
            }
        });
        Ok(PlaneHandle::new(addr, Arc::new(NoObs), Guard(task)))
    }
}
