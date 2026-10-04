//! `reference/tcp-echo` (T10): the tiny in-cluster target M2e piece A's
//! e2e proves a broker CONNECT tunnel against. Deliberately protocol-free
//! -- a real Signal/iMessage upstream also just terminates a TLS session
//! the broker never inspects (spec §3.1: "the broker sees an opaque TLS
//! session it cannot inspect"), so nothing here needs to speak anything
//! more than raw bytes back at whoever sent them.

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

async fn handle(mut sock: TcpStream) {
    let mut buf = [0u8; 4096];
    loop {
        match sock.read(&mut buf).await {
            Ok(0) => return,
            Ok(n) => {
                if sock.write_all(&buf[..n]).await.is_err() {
                    return;
                }
            }
            Err(_) => return,
        }
    }
}

#[tokio::main]
async fn main() {
    // PID 1 gets no default SIGTERM action: exit promptly (0) instead of
    // making the kubelet wait out the grace period. Test vehicle, so no drain.
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        let mut int = signal(SignalKind::interrupt()).expect("install SIGINT handler");
        tokio::spawn(async move {
            tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
            std::process::exit(0);
        });
    }
    tracing_subscriber::fmt::init();
    let bind =
        std::env::var("KUBECLAW_TCP_ECHO_BIND").unwrap_or_else(|_| "0.0.0.0:9000".to_string());
    let listener = TcpListener::bind(&bind)
        .await
        .expect("binding KUBECLAW_TCP_ECHO_BIND");
    tracing::info!(bind = %bind, "tcp-echo listening");
    loop {
        let (sock, peer) = match listener.accept().await {
            Ok(pair) => pair,
            Err(e) => {
                tracing::warn!(error = %e, "accept failed");
                continue;
            }
        };
        tracing::info!(%peer, "accepted connection");
        tokio::spawn(handle(sock));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn echoes_bytes_back_verbatim_and_in_order() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            handle(sock).await;
        });
        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(b"hello-tcp-echo").await.unwrap();
        let mut buf = [0u8; 32];
        let n = client.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"hello-tcp-echo");
    }

    #[tokio::test]
    async fn closes_cleanly_when_the_peer_closes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle_task = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            handle(sock).await;
        });
        let client = TcpStream::connect(addr).await.unwrap();
        drop(client);
        tokio::time::timeout(std::time::Duration::from_secs(2), handle_task)
            .await
            .expect("handle() must return promptly once the peer closes")
            .unwrap();
    }

    /// Payload larger than the 4096-byte read buffer: proves `handle` loops
    /// across multiple `read`/`write_all` cycles rather than assuming one
    /// syscall carries an entire message.
    #[tokio::test]
    async fn echoes_a_payload_larger_than_one_read_buffer() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            handle(sock).await;
        });

        // 10KB, well over the 4096-byte internal buffer.
        let payload: Vec<u8> = (0..10 * 1024).map(|i| (i % 256) as u8).collect();

        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(&payload).await.unwrap();

        let mut received = Vec::with_capacity(payload.len());
        while received.len() < payload.len() {
            let mut buf = [0u8; 4096];
            let n = client.read(&mut buf).await.unwrap();
            assert!(n > 0, "peer closed before sending the full echo back");
            received.extend_from_slice(&buf[..n]);
        }
        assert_eq!(received, payload);
    }

    /// Two connections handled concurrently must not see each other's bytes:
    /// each spawned `handle` task owns its own socket and buffer.
    #[tokio::test]
    async fn two_concurrent_clients_stay_isolated() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (sock, _) = listener.accept().await.unwrap();
                tokio::spawn(handle(sock));
            }
        });

        let mut client_a = TcpStream::connect(addr).await.unwrap();
        let mut client_b = TcpStream::connect(addr).await.unwrap();

        client_a.write_all(b"from-client-a").await.unwrap();
        client_b.write_all(b"from-client-b").await.unwrap();

        let mut buf_a = [0u8; 32];
        let n_a = client_a.read(&mut buf_a).await.unwrap();
        let mut buf_b = [0u8; 32];
        let n_b = client_b.read(&mut buf_b).await.unwrap();

        assert_eq!(&buf_a[..n_a], b"from-client-a");
        assert_eq!(&buf_b[..n_b], b"from-client-b");
    }
}
