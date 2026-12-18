//! The forwarder core against loopback peers (HA R10 task 2): guard header, streaming, connect failures and the liveness watch.

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::routing::any;
use axum::Router;
use kubeclaw_coordinator::forward::{
    ForwardOutcome, Forwarder, Lookup, OwnerKey, OwnerSource, PeerAddr, PeerRequest, PgOwners,
    Port, SendError, FORWARD_HEADER,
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
    async fn lookup(&self, _: &OwnerKey) -> anyhow::Result<Lookup> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .clone()
            .map_or(Lookup::NoLiveOwner, Lookup::Peer))
    }
    async fn is_alive(&self, instance: Uuid) -> anyhow::Result<bool> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|p| p.instance == instance))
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

/// An owner source that answers from a script (the last answer repeats) and counts its lookups.
struct Script(Mutex<std::collections::VecDeque<Option<PeerAddr>>>);

#[async_trait]
impl OwnerSource for Script {
    async fn lookup(&self, _: &OwnerKey) -> anyhow::Result<Lookup> {
        Ok(self.next().map_or(Lookup::NoLiveOwner, Lookup::Peer))
    }
    /// The watch consumes the next scripted answer too: `None` means the owner died.
    async fn is_alive(&self, _: Uuid) -> anyhow::Result<bool> {
        Ok(self.next().is_some())
    }
}

impl Script {
    fn next(&self) -> Option<PeerAddr> {
        let mut q = self.0.lock().unwrap();
        if q.len() > 1 {
            q.pop_front().unwrap()
        } else {
            q.front().cloned().unwrap()
        }
    }
}

fn script(answers: Vec<Option<PeerAddr>>) -> Arc<Script> {
    Arc::new(Script(Mutex::new(answers.into())))
}

/// A peer that counts the connections it accepts, reads each request head and never answers.
async fn counting_silent_peer() -> (u16, Arc<std::sync::atomic::AtomicUsize>, Arc<Notify>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let first = Arc::new(Notify::new());
    let (c, n) = (count.clone(), first.clone());
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((s, _)) = l.accept().await {
            c.fetch_add(1, Ordering::SeqCst);
            held.push(s);
            n.notify_one();
        }
    });
    (port, count, first)
}

#[tokio::test]
async fn a_lapsed_heartbeat_that_comes_back_never_replays_to_the_same_instance() {
    let (port, accepted_count, _first) = counting_silent_peer().await;
    let owner = addr(Uuid::new_v4(), "127.0.0.1", port);
    // resolve: the owner; the watch: gone; the fresh lookup: the same owner again.
    let source = script(vec![Some(owner.clone()), None, Some(owner.clone())]);
    let f = forwarder(source, Duration::from_secs(2), Duration::from_millis(20));
    let out = tokio::time::timeout(
        Duration::from_secs(10),
        f.forward(&key(), Port::Gateway, request(HeaderMap::new())),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(out, ForwardOutcome::Unavailable));
    assert_eq!(
        accepted_count.load(Ordering::SeqCst),
        1,
        "the request reached the peer once"
    );
}

#[tokio::test]
async fn a_different_instance_after_owner_gone_gets_exactly_one_retry() {
    let (old_port, old_count, _first) = counting_silent_peer().await;
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let h = hits.clone();
    let new_port = serve(Router::new().route(
        "/v1/messages",
        any(move || {
            let h = h.clone();
            async move {
                h.fetch_add(1, Ordering::SeqCst);
                "new owner"
            }
        }),
    ))
    .await;
    let old = addr(Uuid::new_v4(), "127.0.0.1", old_port);
    let new = addr(Uuid::new_v4(), "127.0.0.1", new_port);
    let new_instance = new.instance;
    let source = script(vec![Some(old), None, Some(new)]);
    let f = forwarder(source, Duration::from_secs(2), Duration::from_millis(20));
    let out = f
        .forward(&key(), Port::Gateway, request(HeaderMap::new()))
        .await
        .unwrap();
    match out {
        ForwardOutcome::Response {
            response,
            retried,
            owner,
        } => {
            assert!(retried);
            assert_eq!(
                owner, new_instance,
                "the answering instance is the second one"
            );
            assert_eq!(response.status, StatusCode::OK);
        }
        _ => panic!("expected the new owner's answer"),
    }
    assert_eq!(
        (
            old_count.load(Ordering::SeqCst),
            hits.load(Ordering::SeqCst)
        ),
        (1, 1)
    );
}

#[tokio::test]
async fn a_reset_mid_call_is_unavailable_with_no_retry() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let c = count.clone();
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        while let Ok((mut s, _)) = l.accept().await {
            c.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf).await;
            drop(s); // closed after the request was read: it may have been applied
        }
    });
    let owner = addr(Uuid::new_v4(), "127.0.0.1", port);
    let f = forwarder(
        script(vec![Some(owner)]),
        Duration::from_secs(2),
        Duration::from_secs(5),
    );
    let out = f
        .forward(&key(), Port::Gateway, request(HeaderMap::new()))
        .await
        .unwrap();
    assert!(matches!(out, ForwardOutcome::Unavailable));
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_timeout_after_the_request_was_written_is_io_and_never_resent() {
    let (port, count, _first) = counting_silent_peer().await;
    let owner = addr(Uuid::new_v4(), "127.0.0.1", port);
    let (port_b, count_b, _first_b) = counting_silent_peer().await;
    let owner_b = addr(Uuid::new_v4(), "127.0.0.1", port_b);
    // A total timeout makes the error `is_timeout()` without `is_connect()`, as a TCP user timeout does after delivery.
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(200))
        .no_proxy()
        .build()
        .unwrap();
    let f = Forwarder::with_client(
        script(vec![Some(owner_b)]),
        Uuid::new_v4(),
        Duration::from_secs(2),
        Duration::from_secs(60),
        client,
    );
    let e = f
        .send(&owner, Port::Gateway, request(HeaderMap::new()))
        .await
        .err()
        .unwrap();
    assert_eq!(e, SendError::Io);
    let out = f
        .forward(&key(), Port::Gateway, request(HeaderMap::new()))
        .await
        .unwrap();
    assert!(matches!(out, ForwardOutcome::Unavailable));
    assert_eq!(count.load(Ordering::SeqCst), 1);
    // Exactly one request reached the peer behind `forward`: no resend to the same instance.
    assert_eq!(count_b.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_421_is_retried_once_after_a_fresh_lookup() {
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let h = hits.clone();
    let port = serve(Router::new().route(
        "/v1/messages",
        any(move || {
            let h = h.clone();
            async move {
                if h.fetch_add(1, Ordering::SeqCst) == 0 {
                    StatusCode::MISDIRECTED_REQUEST
                } else {
                    StatusCode::OK
                }
            }
        }),
    ))
    .await;
    let owner = addr(Uuid::new_v4(), "127.0.0.1", port);
    let instance = owner.instance;
    let f = forwarder(
        script(vec![Some(owner)]),
        Duration::from_secs(2),
        Duration::from_secs(5),
    );
    match f
        .forward(&key(), Port::Gateway, request(HeaderMap::new()))
        .await
        .unwrap()
    {
        ForwardOutcome::Response {
            response,
            retried,
            owner,
        } => {
            assert!(retried && response.status == StatusCode::OK);
            assert_eq!(owner, instance);
        }
        _ => panic!("expected a retried answer"),
    }
}

#[tokio::test]
async fn a_plain_success_names_the_first_instance_as_the_answering_owner() {
    let port = serve(Router::new().route("/v1/messages", any(|| async { "ok" }))).await;
    let owner = addr(Uuid::new_v4(), "127.0.0.1", port);
    let instance = owner.instance;
    let f = forwarder(
        script(vec![Some(owner)]),
        Duration::from_secs(2),
        Duration::from_secs(5),
    );
    match f
        .forward(&key(), Port::Gateway, request(HeaderMap::new()))
        .await
        .unwrap()
    {
        ForwardOutcome::Response { retried, owner, .. } => {
            assert!(!retried);
            assert_eq!(owner, instance);
        }
        _ => panic!("expected the owner's answer"),
    }
}

/// Answers `None` ("gone") only after the test releases it, and says when the watch's lookup began.
struct Gated {
    owner: PeerAddr,
    started: Notify,
    release: Notify,
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl OwnerSource for Gated {
    async fn lookup(&self, _: &OwnerKey) -> anyhow::Result<Lookup> {
        Ok(Lookup::Peer(self.owner.clone()))
    }
    async fn is_alive(&self, _: Uuid) -> anyhow::Result<bool> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.started.notify_one();
        self.release.notified().await;
        Ok(false)
    }
}

#[tokio::test]
async fn a_head_that_arrives_during_the_watch_lookup_is_returned_not_replayed() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let (go, written) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (g, w) = (go.clone(), written.clone());
    tokio::spawn(async move {
        let (mut s, _) = l.accept().await.unwrap();
        let mut buf = [0u8; 1024];
        let _ = s.read(&mut buf).await;
        g.notified().await;
        s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
            .await
            .unwrap();
        s.flush().await.unwrap();
        w.notify_one();
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    let owner = addr(Uuid::new_v4(), "127.0.0.1", port);
    let source = Arc::new(Gated {
        owner: owner.clone(),
        started: Notify::new(),
        release: Notify::new(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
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
        })
    };
    tokio::time::timeout(Duration::from_secs(5), source.started.notified())
        .await
        .unwrap();
    go.notify_one();
    tokio::time::timeout(Duration::from_secs(5), written.notified())
        .await
        .unwrap();
    source.release.notify_one(); // the lookup now says gone, with the head already sitting in the socket
    let r = tokio::time::timeout(Duration::from_secs(5), call)
        .await
        .unwrap()
        .unwrap();
    let head = r.unwrap_or_else(|e| panic!("the ready head must win, got {e:?}"));
    assert_eq!(head.status, StatusCode::OK);
}

#[tokio::test]
async fn a_second_421_after_the_retry_is_turn_ended_after_exactly_two_requests() {
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let h = hits.clone();
    let port = serve(Router::new().route(
        "/v1/messages",
        any(move || {
            let h = h.clone();
            async move {
                h.fetch_add(1, Ordering::SeqCst);
                StatusCode::MISDIRECTED_REQUEST
            }
        }),
    ))
    .await;
    let owner = addr(Uuid::new_v4(), "127.0.0.1", port);
    let f = forwarder(
        script(vec![Some(owner)]),
        Duration::from_secs(2),
        Duration::from_secs(5),
    );
    let out = f
        .forward(&key(), Port::Gateway, request(HeaderMap::new()))
        .await
        .unwrap();
    assert!(matches!(out, ForwardOutcome::TurnEnded));
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn an_owner_that_dies_while_calls_wait_aborts_every_waiting_call() {
    let (port, accepted_count, first) = counting_silent_peer().await;
    let owner = addr(Uuid::new_v4(), "127.0.0.1", port);
    let source = Arc::new(Flip(Mutex::new(Some(owner.clone()))));
    let f = forwarder(
        source.clone(),
        Duration::from_secs(2),
        Duration::from_millis(20),
    );
    let calls: Vec<_> = (0..6)
        .map(|_| {
            let (f, owner) = (f.clone(), owner.clone());
            tokio::spawn(async move {
                f.send_watched(&key(), &owner, Port::Gateway, request(HeaderMap::new()))
                    .await
                    .err()
            })
        })
        .collect();
    tokio::time::timeout(Duration::from_secs(5), first.notified())
        .await
        .unwrap();
    while accepted_count.load(Ordering::SeqCst) < 6 {
        tokio::task::yield_now().await;
    }
    *source.0.lock().unwrap() = None;
    for c in calls {
        let e = tokio::time::timeout(Duration::from_secs(5), c)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(e, Some(SendError::OwnerGone));
    }
}
