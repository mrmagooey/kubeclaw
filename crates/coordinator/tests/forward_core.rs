//! The forwarder core against loopback peers (HA R10 task 2): guard header, streaming, connect failures and the liveness watch.

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::routing::any;
use axum::Router;
use kubeclaw_coordinator::forward::{
    Forwarder, OwnerKey, OwnerSource, PeerAddr, PeerRequest, PgOwners, Port, SendError,
    FORWARD_HEADER,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, Notify};
use uuid::Uuid;

fn addr(instance: Uuid, ip: &str, port: u16) -> PeerAddr {
    PeerAddr {
        instance,
        ip: ip.into(),
        gateway_port: port,
        admin_port: port,
    }
}

fn request(headers: HeaderMap) -> PeerRequest {
    PeerRequest {
        method: Method::POST,
        path_and_query: "/v1/messages?x=1".into(),
        headers,
        body: bytes::Bytes::from_static(b"hello"),
    }
}

fn key() -> OwnerKey {
    OwnerKey {
        turn_id: "t1".into(),
        agent_run: None,
    }
}

/// What the recording peer saw: headers, query, body.
type Seen = Arc<Mutex<Option<(HeaderMap, String, String)>>>;

/// An owner source whose answer a test flips.
struct Flip(Mutex<Option<PeerAddr>>);

#[async_trait]
impl OwnerSource for Flip {
    async fn lookup(&self, _: &OwnerKey) -> anyhow::Result<Option<PeerAddr>> {
        Ok(self.0.lock().unwrap().clone())
    }
}

fn forwarder(source: Arc<dyn OwnerSource>, connect: Duration, watch: Duration) -> Arc<Forwarder> {
    Forwarder::with_watch(source, Uuid::new_v4(), connect, watch)
}

async fn serve(app: Router) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    port
}

#[tokio::test]
async fn send_adds_the_guard_header_and_replaces_a_callers_value() {
    let seen = Arc::new(Mutex::new(None));
    let app = Router::new()
        .route(
            "/v1/messages",
            any(
                |State(s): State<Seen>,
                 h: HeaderMap,
                 uri: axum::http::Uri,
                 body: String| async move {
                    *s.lock().unwrap() = Some((h, uri.query().unwrap_or("").to_owned(), body));
                    "ok"
                },
            ),
        )
        .with_state(seen.clone());
    let port = serve(app).await;
    let me = Uuid::new_v4();
    let f = Forwarder::new(Arc::new(Flip(Mutex::new(None))), me, Duration::from_secs(2));
    let mut h = HeaderMap::new();
    h.insert(FORWARD_HEADER, "someone-else".parse().unwrap());
    h.insert("x-api-key", "k".parse().unwrap());
    let r = f
        .send(
            &addr(Uuid::new_v4(), "127.0.0.1", port),
            Port::Gateway,
            request(h),
        )
        .await
        .unwrap();
    assert_eq!(r.status, StatusCode::OK);
    let (headers, query, body) = seen.lock().unwrap().take().unwrap();
    assert_eq!(headers.get_all(FORWARD_HEADER).iter().count(), 1);
    assert_eq!(
        headers.get(FORWARD_HEADER).unwrap().to_str().unwrap(),
        f.me().to_string()
    );
    assert_eq!(headers.get("x-api-key").unwrap(), "k");
    assert!(headers.get("authorization").is_none());
    assert_eq!((query.as_str(), body.as_str()), ("x=1", "hello"));
}

#[tokio::test]
async fn send_streams_a_response_without_buffering() {
    let (first_read_tx, first_read_rx) = mpsc::unbounded_channel::<()>();
    let gate = Arc::new(tokio::sync::Mutex::new(first_read_rx));
    let app = Router::new().route(
        "/v1/messages",
        any(move || {
            let gate = gate.clone();
            async move {
                let stream = async_stream::stream! {
                    yield Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"one"));
                    // Held until the test has read the first chunk.
                    gate.lock().await.recv().await;
                    yield Ok(bytes::Bytes::from_static(b"two"));
                };
                Body::from_stream(stream)
            }
        }),
    );
    let port = serve(app).await;
    let f = forwarder(
        Arc::new(Flip(Mutex::new(None))),
        Duration::from_secs(2),
        Duration::from_secs(5),
    );
    let r = f
        .send(
            &addr(Uuid::new_v4(), "127.0.0.1", port),
            Port::Gateway,
            request(HeaderMap::new()),
        )
        .await
        .unwrap();
    let mut body = r.body.into_data_stream();
    use futures::StreamExt;
    let first = tokio::time::timeout(Duration::from_secs(5), body.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(&first[..], b"one");
    first_read_tx.send(()).unwrap();
    let second = tokio::time::timeout(Duration::from_secs(5), body.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(&second[..], b"two");
}

#[tokio::test]
async fn a_connect_failure_is_connect() {
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap().port()
    };
    let f = forwarder(
        Arc::new(Flip(Mutex::new(None))),
        Duration::from_secs(2),
        Duration::from_secs(5),
    );
    let e = f
        .send(
            &addr(Uuid::new_v4(), "127.0.0.1", port),
            Port::Gateway,
            request(HeaderMap::new()),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(e, SendError::Connect);
}

#[tokio::test]
async fn a_connect_to_a_blackhole_gives_up_at_the_configured_timeout() {
    let f = forwarder(
        Arc::new(Flip(Mutex::new(None))),
        Duration::from_millis(500),
        Duration::from_secs(5),
    );
    let started = Instant::now();
    let e = f
        .send(
            &addr(Uuid::new_v4(), "192.0.2.1", 9),
            Port::Gateway,
            request(HeaderMap::new()),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(e, SendError::Connect);
    let elapsed = started.elapsed();
    if elapsed < Duration::from_millis(100) {
        eprintln!("skipped the timing check: the sandbox refused 192.0.2.1 at once ({elapsed:?}), the same variant");
        return;
    }
    assert!(elapsed < Duration::from_millis(1500), "{elapsed:?}");
}

/// A peer that accepts connections and never answers.
async fn silent_peer() -> (u16, Arc<Notify>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let accepted = Arc::new(Notify::new());
    let a = accepted.clone();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((s, _)) = l.accept().await {
            held.push(s);
            a.notify_one();
        }
    });
    (port, accepted)
}

#[tokio::test]
async fn the_watch_abandons_a_call_whose_owner_stopped_being_alive() {
    let (port, accepted) = silent_peer().await;
    let owner = addr(Uuid::new_v4(), "127.0.0.1", port);
    let source = Arc::new(Flip(Mutex::new(Some(owner.clone()))));
    let f = forwarder(
        source.clone(),
        Duration::from_secs(2),
        Duration::from_millis(20),
    );
    let call = {
        let (f, owner) = (f.clone(), owner.clone());
        tokio::spawn(async move {
            f.send_watched(&key(), &owner, Port::Gateway, request(HeaderMap::new()))
                .await
                .err()
        })
    };
    // Forced, not timed: the owner is declared dead only once the peer holds the connection.
    tokio::time::timeout(Duration::from_secs(5), accepted.notified())
        .await
        .unwrap();
    assert!(
        !call.is_finished(),
        "an owner that is still alive keeps the call waiting"
    );
    *source.0.lock().unwrap() = None;
    let e = tokio::time::timeout(Duration::from_secs(5), call)
        .await
        .expect("the watch ends the wait")
        .unwrap();
    assert_eq!(e, Some(SendError::OwnerGone));
    assert!(
        SendError::OwnerGone.retryable()
            && SendError::Connect.retryable()
            && !SendError::Io.retryable()
    );
}

#[tokio::test]
async fn the_watch_abandons_a_call_whose_owner_changed_and_the_retry_reaches_the_new_one() {
    let (port, accepted) = silent_peer().await;
    let old = addr(Uuid::new_v4(), "127.0.0.1", port);
    let new_port =
        serve(Router::new().route("/v1/messages", any(|| async { "from the new owner" }))).await;
    let new = addr(Uuid::new_v4(), "127.0.0.1", new_port);
    let source = Arc::new(Flip(Mutex::new(Some(old.clone()))));
    let f = forwarder(
        source.clone(),
        Duration::from_secs(2),
        Duration::from_millis(20),
    );
    let call = {
        let (f, old) = (f.clone(), old.clone());
        tokio::spawn(async move {
            f.send_watched(&key(), &old, Port::Gateway, request(HeaderMap::new()))
                .await
                .err()
        })
    };
    tokio::time::timeout(Duration::from_secs(5), accepted.notified())
        .await
        .unwrap();
    *source.0.lock().unwrap() = Some(new.clone());
    assert_eq!(call.await.unwrap(), Some(SendError::OwnerGone));
    // The caller's single retry: drop the entry, look up afresh, send to whoever owns it now.
    f.forget("t1");
    let owner = f.resolve(&key(), true).await.unwrap();
    assert_eq!(
        owner,
        kubeclaw_coordinator::forward::Owner::Peer(new.clone())
    );
    let r = f
        .send_watched(&key(), &new, Port::Gateway, request(HeaderMap::new()))
        .await
        .unwrap();
    assert_eq!(r.status, StatusCode::OK);
}

#[tokio::test]
async fn once_headers_arrive_the_watch_stops_and_a_dead_owner_cannot_cut_the_stream() {
    let released = Arc::new(AtomicBool::new(false));
    let hold = Arc::new(Notify::new());
    let (h2, r2) = (hold.clone(), released.clone());
    let app = Router::new().route(
        "/v1/messages",
        any(move || {
            let (hold, released) = (h2.clone(), r2.clone());
            async move {
                let stream = async_stream::stream! {
                    yield Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"head"));
                    hold.notified().await;
                    released.store(true, Ordering::SeqCst);
                    yield Ok(bytes::Bytes::from_static(b"tail"));
                };
                Body::from_stream(stream)
            }
        }),
    );
    let port = serve(app).await;
    let owner = addr(Uuid::new_v4(), "127.0.0.1", port);
    let source = Arc::new(Flip(Mutex::new(Some(owner.clone()))));
    let f = forwarder(
        source.clone(),
        Duration::from_secs(2),
        Duration::from_millis(10),
    );
    let r = f
        .send_watched(&key(), &owner, Port::Gateway, request(HeaderMap::new()))
        .await
        .unwrap();
    *source.0.lock().unwrap() = None;
    tokio::time::sleep(Duration::from_millis(100)).await; // many watch periods; the watch no longer exists
    hold.notify_one();
    let all = axum::body::to_bytes(r.body, 1024).await.unwrap();
    assert_eq!(&all[..], b"headtail");
    assert!(released.load(Ordering::SeqCst));
}

#[tokio::test]
async fn pg_owners_sees_an_owner_stop_being_alive_and_the_watch_reacts() {
    use kubeclaw_store::coordinator_instance::{mark_stopped, register, NewInstance};
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (port, accepted) = silent_peer().await;
    let owner = Uuid::new_v4();
    register(
        &pool,
        &NewInstance {
            id: owner,
            pod_name: "owner".into(),
            pod_ip: "127.0.0.1".into(),
            gateway_port: i32::from(port),
            admin_port: i32::from(port),
            grpc_port: 9004,
            tls: false,
            binary_version: "0.1.0".into(),
            schema_version: 118,
            mode: "active".into(),
        },
    )
    .await
    .unwrap();
    kubeclaw_test_support::fixtures::insert_channel(&pool, "c1", "none").await;
    let user = kubeclaw_test_support::fixtures::insert_user(&pool, "alice", None, "active").await;
    let turn = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO turn (id, kind, channel_instance_id, conversation_ref, principal_id, state, owner_instance, lease_until) \
         VALUES ($1, 'inbound', 'c1', 'room', $2, 'running', $3, now() + interval '1 minute')",
    )
    .bind(turn)
    .bind(user)
    .bind(owner)
    .execute(&pool)
    .await
    .unwrap();
    let key = OwnerKey {
        turn_id: turn.to_string(),
        agent_run: None,
    };
    let f = forwarder(
        Arc::new(PgOwners(pool.clone())),
        Duration::from_secs(2),
        Duration::from_millis(20),
    );
    let peer = match f.resolve(&key, false).await.unwrap() {
        kubeclaw_coordinator::forward::Owner::Peer(p) => p,
        other => panic!("{other:?}"),
    };
    assert_eq!((peer.instance, peer.gateway_port), (owner, port));
    let call = {
        let (f, key, peer) = (f.clone(), key.clone(), peer.clone());
        tokio::spawn(async move {
            f.send_watched(&key, &peer, Port::Gateway, request(HeaderMap::new()))
                .await
                .err()
        })
    };
    tokio::time::timeout(Duration::from_secs(5), accepted.notified())
        .await
        .unwrap();
    mark_stopped(&pool, owner).await.unwrap();
    let e = tokio::time::timeout(Duration::from_secs(5), call)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(e, Some(SendError::OwnerGone));
    assert_eq!(
        f.resolve(&key, true).await.unwrap(),
        kubeclaw_coordinator::forward::Owner::Gone
    );
}
