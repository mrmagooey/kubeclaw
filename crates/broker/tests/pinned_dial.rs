//! A reqwest client whose only resolver is a `PinnedResolver` dials exactly the pinned list, in order.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use kubeclaw_broker::decision::PinnedResolver;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Answers every connection with a 200 and counts the requests it served.
fn serve(listener: TcpListener) -> Arc<AtomicUsize> {
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let counter = counter.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                counter.fetch_add(1, Ordering::SeqCst);
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                    )
                    .await;
            });
        }
    });
    hits
}

fn client(resolver: Arc<PinnedResolver>) -> reqwest::Client {
    reqwest::Client::builder()
        .dns_resolver(resolver)
        .no_proxy()
        .build()
        .unwrap()
}

#[tokio::test]
async fn reqwest_dials_exactly_the_pinned_list_in_order() {
    let second = TcpListener::bind("127.0.0.2:0").await.unwrap();
    let port = second.local_addr().unwrap().port();
    let second_hits = serve(second);
    let first_addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let second_addr: SocketAddr = format!("127.0.0.2:{port}").parse().unwrap();

    // Nothing listens on the first address: it is refused, the second answers.
    let resolver = PinnedResolver::new();
    let _guard = resolver.pin("pin.test", &[first_addr, second_addr]);
    let response = client(resolver)
        .get(format!("http://pin.test:{port}/"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(second_hits.load(Ordering::SeqCst), 1);

    // Both listen now; the pinned order puts 127.0.0.2 first, so 127.0.0.1 gets nothing.
    let first_hits = serve(TcpListener::bind(first_addr).await.unwrap());
    let resolver = PinnedResolver::new();
    let _guard = resolver.pin("pin.test", &[second_addr, first_addr]);
    let response = client(resolver)
        .get(format!("http://pin.test:{port}/"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(second_hits.load(Ordering::SeqCst), 2);
    assert_eq!(first_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn unpinned_host_fails_closed_instead_of_using_the_system_resolver() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = serve(listener);
    let result = client(PinnedResolver::new())
        .get(format!("http://localhost:{port}/"))
        .send()
        .await;
    assert!(result.is_err());
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

/// A resolver answering `name` with a list the test can swap, and counting lookups.
struct SwapResolver {
    answer: std::sync::Mutex<Vec<SocketAddr>>,
    lookups: AtomicUsize,
}

#[async_trait::async_trait]
impl kubeclaw_broker::connect::Resolver for SwapResolver {
    async fn lookup(&self, _host: &str, _port: u16) -> std::io::Result<Vec<SocketAddr>> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        Ok(self.answer.lock().unwrap().clone())
    }
}

#[tokio::test]
async fn static_path_dials_exactly_the_decided_list_in_order() {
    let second = TcpListener::bind("127.0.0.2:0").await.unwrap();
    let port = second.local_addr().unwrap().port();
    let second_hits = serve(second);
    let first_addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let second_addr: SocketAddr = format!("127.0.0.2:{port}").parse().unwrap();

    // `.svc.cluster.local` is exempt from the IPv4 deny-list, so loopback answers survive the policy.
    let catalog = kubeclaw_broker::Catalog::from_json(&serde_json::json!({
        "entries": [{
            "id": "pinned-static", "host": "up.ns.svc.cluster.local", "port": port,
            "scheme": "http", "position": "header", "base_url_envs": {}
        }]
    }))
    .unwrap()
    .into_servable(&[], None)
    .unwrap();
    let resolver = Arc::new(SwapResolver {
        answer: std::sync::Mutex::new(vec![first_addr, second_addr]),
        lookups: AtomicUsize::new(0),
    });
    let broker = kubeclaw_broker::connect::spawn_test_broker_with(
        catalog,
        kubeclaw_broker::KeyRing::generate("k1"),
        resolver.clone(),
        std::time::Duration::from_secs(30),
    )
    .await;
    let get = || {
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(format!("http://{broker}/pinned-static/x"))
            .send()
    };

    // Nothing listens on the first address: refused, the second answers. One lookup, no re-resolution.
    let response = get().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(second_hits.load(Ordering::SeqCst), 1);
    assert_eq!(resolver.lookups.load(Ordering::SeqCst), 1);

    // Both listen now and the answer is reversed: the first listed address (127.0.0.2) gets the request.
    let first_hits = serve(TcpListener::bind(first_addr).await.unwrap());
    *resolver.answer.lock().unwrap() = vec![second_addr, first_addr];
    let response = get().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(second_hits.load(Ordering::SeqCst), 2);
    assert_eq!(first_hits.load(Ordering::SeqCst), 0);
    assert_eq!(resolver.lookups.load(Ordering::SeqCst), 2);
}
