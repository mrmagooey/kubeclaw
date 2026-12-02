//! F1 follow-up (att-f1-brief.md, F2 tests): the blob upload server's
//! defenses against a body that doesn't behave like the well-formed
//! bounded uploads `tests/blob.rs` exercises -- a lying `Content-Length`,
//! a chunked body with no `Content-Length` at all, a client that stalls
//! mid-body, and more concurrent uploads than the server will read a body
//! for at once. Uses raw `TcpStream`s (not `reqwest`) wherever the test
//! needs to control HTTP framing a normal client library won't let you
//! construct (mismatched `Content-Length`/`Transfer-Encoding`, an
//! intentionally incomplete body).

use std::sync::Arc;
use std::time::{Duration, Instant};

use kubeclaw_coordinator::{blob_router, BlobState};
use sqlx::PgPool;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

async fn insert_channel_with_credential(pool: &PgPool, id: &str, credential: &str) {
    let ty = format!("{id}-type");
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ($1, $2, 'brokered', 'none', '{}'::jsonb)",
    )
    .bind(&ty)
    .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
    .execute(pool)
    .await
    .expect("insert channel_manifest");
    sqlx::query(
        "INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ($1, $2, '{}'::jsonb, $3)",
    )
    .bind(id)
    .bind(&ty)
    .bind(kubeclaw_store::registry::hash_credential(credential))
    .execute(pool)
    .await
    .expect("insert channel_instance");
}

async fn stored_blob_count(pool: &PgPool, instance_id: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM blob WHERE channel_instance_id = $1")
        .bind(instance_id)
        .fetch_one(pool)
        .await
        .expect("count blob rows")
}

/// Binds `state`'s blob router to an ephemeral local port and returns its
/// address, matching `tests/blob.rs`'s `spawn_blob_server` -- except this
/// takes the state directly, so a test can set a short
/// `request_timeout`/`max_concurrent_uploads` via `BlobState`'s builder
/// methods first.
async fn spawn_with_state(state: BlobState) -> std::net::SocketAddr {
    let state = Arc::new(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = blob_router(state);
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

/// Encodes `body` as an HTTP/1.1 chunked-transfer-coding byte stream,
/// including the terminating zero-length chunk -- so a server that reads
/// it to completion sees exactly `body`.
fn chunked_encode(body: &[u8], chunk_size: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for chunk in body.chunks(chunk_size.max(1)) {
        out.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"0\r\n\r\n");
    out
}

/// Connects to `addr` and writes a `POST /v1/blobs` request line and
/// headers (NOT the body) -- `extra_headers` must be pre-formatted with a
/// trailing `\r\n` per header. Returns the still-open connection so the
/// caller controls exactly what (if anything) is written as the body.
async fn connect_and_write_head(
    addr: std::net::SocketAddr,
    instance: &str,
    credential: &str,
    mime: &str,
    extra_headers: &str,
) -> TcpStream {
    let mut stream = TcpStream::connect(addr)
        .await
        .expect("connect to blob server");
    let head = format!(
        "POST /v1/blobs HTTP/1.1\r\n\
         Host: 127.0.0.1\r\n\
         x-kubeclaw-instance: {instance}\r\n\
         authorization: Bearer {credential}\r\n\
         content-type: {mime}\r\n\
         {extra_headers}\
         Connection: close\r\n\
         \r\n"
    );
    stream
        .write_all(head.as_bytes())
        .await
        .expect("write request head");
    stream
}

/// Reads the HTTP status line off `stream` and returns just the status
/// code, bounded by `within` so a bug that hangs the server doesn't hang
/// the test suite instead of failing it.
async fn read_status_code(stream: TcpStream, within: Duration) -> u16 {
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    tokio::time::timeout(within, reader.read_line(&mut status_line))
        .await
        .expect("server did not respond within the bound -- looks hung, not just slow")
        .expect("read status line");
    status_line
        .split_whitespace()
        .nth(1)
        .expect("status line has a status code field")
        .parse()
        .expect("status code is numeric")
}

/// F2: a request whose `Content-Length` header claims a small size while
/// `Transfer-Encoding: chunked` is ALSO present and carries the real,
/// oversized body -- per RFC 7230 §3.3.3, a compliant server (hyper does
/// this) uses the chunked framing and ignores `Content-Length` entirely,
/// so this is exactly the "declares small, delivers more" shape the
/// brief's finding is about. Proves `read_capped_body` enforces the cap
/// on bytes actually streamed, never on what a header claims.
#[tokio::test]
async fn a_lying_content_length_behind_a_chunked_body_over_the_cap_is_413_never_stored() {
    let (pool, _c) = test_pool().await;
    insert_channel_with_credential(&pool, "chan-lie", "secret-lie").await;
    let addr = spawn_with_state(BlobState::new(pool.clone())).await;

    let mut stream = connect_and_write_head(
        addr,
        "chan-lie",
        "secret-lie",
        "image/png",
        "Content-Length: 5\r\nTransfer-Encoding: chunked\r\n",
    )
    .await;

    let oversized = vec![7u8; kubeclaw_coordinator::blob::MAX_ATTACHMENT_BYTES + 4096];
    let chunked_body = chunked_encode(&oversized, 64 * 1024);
    // Written on a separate task: the server may answer 413 (and stop
    // reading) before this finishes writing, and `write_all` blocking on
    // a peer that has stopped reading must not deadlock the test.
    let writer = tokio::spawn(async move {
        let _ = stream.write_all(&chunked_body).await;
        stream
    });
    let stream = writer.await.expect("writer task");
    let status = read_status_code(stream, Duration::from_secs(10)).await;

    assert_eq!(
        status, 413,
        "declared Content-Length must never gate the cap -- only actual streamed bytes do"
    );
    assert_eq!(
        stored_blob_count(&pool, "chan-lie").await,
        0,
        "an oversized upload must never be stored, lying header or not"
    );
}

/// F2: a chunked body with no `Content-Length` header at all -- over the
/// cap is 413, under the cap is 201 (positive control: the refusal above
/// isn't just refusing every chunked request).
#[tokio::test]
async fn chunked_with_no_content_length_over_cap_is_413_positive_control_under_cap_is_201() {
    let (pool, _c) = test_pool().await;
    insert_channel_with_credential(&pool, "chan-chunked", "secret-chunked").await;
    let addr = spawn_with_state(BlobState::new(pool.clone())).await;

    let mut over_stream = connect_and_write_head(
        addr,
        "chan-chunked",
        "secret-chunked",
        "image/png",
        "Transfer-Encoding: chunked\r\n",
    )
    .await;
    let oversized = vec![9u8; kubeclaw_coordinator::blob::MAX_ATTACHMENT_BYTES + 4096];
    let over_body = chunked_encode(&oversized, 64 * 1024);
    let writer = tokio::spawn(async move {
        let _ = over_stream.write_all(&over_body).await;
        over_stream
    });
    let over_stream = writer.await.expect("writer task");
    let over_status = read_status_code(over_stream, Duration::from_secs(10)).await;
    assert_eq!(over_status, 413);
    assert_eq!(stored_blob_count(&pool, "chan-chunked").await, 0);

    let mut under_stream = connect_and_write_head(
        addr,
        "chan-chunked",
        "secret-chunked",
        "image/png",
        "Transfer-Encoding: chunked\r\n",
    )
    .await;
    let under_body = chunked_encode(b"a chunked body well under the cap", 8);
    under_stream
        .write_all(&under_body)
        .await
        .expect("write under-cap chunked body");
    let under_status = read_status_code(under_stream, Duration::from_secs(10)).await;
    assert_eq!(
        under_status, 201,
        "a chunked body under the cap must still succeed -- proves the 413 above is the cap, not chunked encoding itself"
    );
    assert_eq!(stored_blob_count(&pool, "chan-chunked").await, 1);
}

/// F2: a client that sends a few body bytes then stalls forever is
/// terminated by `request_timeout`, not left open indefinitely. Uses a
/// short test-configured timeout (`BlobState::with_request_timeout`), not
/// production's 120s. Positive control in the same test: a normal,
/// complete upload against the SAME short-timeout state still succeeds
/// well within it.
#[tokio::test]
async fn a_stalled_body_is_terminated_by_the_request_timeout_positive_control_a_normal_upload_succeeds(
) {
    let (pool, _c) = test_pool().await;
    insert_channel_with_credential(&pool, "chan-stall", "secret-stall").await;
    let short_timeout = Duration::from_millis(300);
    let addr =
        spawn_with_state(BlobState::new(pool.clone()).with_request_timeout(short_timeout)).await;

    let mut stream = connect_and_write_head(
        addr,
        "chan-stall",
        "secret-stall",
        "image/png",
        "Content-Length: 1000000\r\n",
    )
    .await;
    // A few real body bytes, then nothing else -- the connection stays
    // open (no `shutdown`/close), matching a client that stalled rather
    // than one that failed outright.
    stream
        .write_all(b"only a few bytes, then silence")
        .await
        .expect("write partial body");

    let started = Instant::now();
    let status = read_status_code(stream, short_timeout * 10).await;
    let elapsed = started.elapsed();

    assert_eq!(
        status, 408,
        "a stalled body must be answered 408, not left hanging"
    );
    assert!(
        elapsed >= short_timeout,
        "must not fire before the configured timeout: waited {elapsed:?}, configured {short_timeout:?}"
    );
    assert!(
        elapsed < short_timeout * 10,
        "must fire close to the configured timeout, not some much larger fallback: waited {elapsed:?}"
    );
    assert_eq!(stored_blob_count(&pool, "chan-stall").await, 0);

    // Positive control: the SAME short-timeout state still serves a
    // normal, complete upload -- the timeout only cuts off requests that
    // actually stall.
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{addr}/v1/blobs"))
        .header("x-kubeclaw-instance", "chan-stall")
        .header("authorization", "Bearer secret-stall")
        .header("content-type", "image/png")
        .body(b"a normal, complete upload".to_vec())
        .send()
        .await
        .expect("normal upload request");
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
}

/// F2: with `max_concurrent_uploads` set small, an extra concurrent
/// upload is refused (503) once every permit is held by a stalled
/// upload -- and a normal upload still succeeds while a permit remains
/// free (positive control, same test, same state).
#[tokio::test]
async fn concurrent_uploads_over_the_limit_are_503_positive_control_under_the_limit_succeeds() {
    let (pool, _c) = test_pool().await;
    insert_channel_with_credential(&pool, "chan-conc", "secret-conc").await;
    let addr = spawn_with_state(
        BlobState::new(pool.clone())
            .with_max_concurrent_uploads(2)
            .with_request_timeout(Duration::from_secs(5)),
    )
    .await;

    // Occupy permit 1/2 with a connection that never sends a body byte.
    let stalled_a = connect_and_write_head(
        addr,
        "chan-conc",
        "secret-conc",
        "image/png",
        "Content-Length: 1000000\r\n",
    )
    .await;

    // Positive control: with at most 1/2 permits in use, a normal complete
    // upload still succeeds -- no synchronization needed here: whether or
    // not `stalled_a`'s permit has landed yet, at most 2 permits could be
    // in flight at once, which is still within the limit of 2.
    let client = reqwest::Client::new();
    let resp_ok = client
        .post(format!("http://{addr}/v1/blobs"))
        .header("x-kubeclaw-instance", "chan-conc")
        .header("authorization", "Bearer secret-conc")
        .header("content-type", "image/png")
        .body(b"under the concurrency limit".to_vec())
        .send()
        .await
        .expect("under-limit upload request");
    assert_eq!(resp_ok.status(), reqwest::StatusCode::CREATED);

    // Occupy permit 2/2 with a second stalled connection.
    let stalled_b = connect_and_write_head(
        addr,
        "chan-conc",
        "secret-conc",
        "image/png",
        "Content-Length: 1000000\r\n",
    )
    .await;

    // Now both permits should be held -- an extra upload is refused. Both
    // stalled connections' dispatch/permit-acquisition is otherwise
    // unobservable from here, so this polls (bounded by `deadline`)
    // instead of guessing a fixed sleep: each attempt is itself a real,
    // harmless probe (a 201 just means it raced ahead of the permits
    // landing and gets retried).
    let poll_bound = Duration::from_secs(3);
    let deadline = Instant::now() + poll_bound;
    let mut status = probe_over_limit(&client, addr).await;
    while status != reqwest::StatusCode::SERVICE_UNAVAILABLE && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
        status = probe_over_limit(&client, addr).await;
    }
    assert_eq!(
        status,
        reqwest::StatusCode::SERVICE_UNAVAILABLE,
        "expected 503 once both permits are held, even after polling for {poll_bound:?}"
    );

    drop(stalled_a);
    drop(stalled_b);
}

/// One over-the-limit probe upload for `concurrent_uploads_over_the_limit_...`
/// above -- factored out so the poll loop there can retry it without
/// duplicating the request.
async fn probe_over_limit(
    client: &reqwest::Client,
    addr: std::net::SocketAddr,
) -> reqwest::StatusCode {
    client
        .post(format!("http://{addr}/v1/blobs"))
        .header("x-kubeclaw-instance", "chan-conc")
        .header("authorization", "Bearer secret-conc")
        .header("content-type", "image/png")
        .body(b"over the concurrency limit".to_vec())
        .send()
        .await
        .expect("over-limit upload request")
        .status()
}

/// #74 status-code pin: a body that ends before its declared
/// `Content-Length` (client half-closes after 10 of 100 bytes) is a
/// failed body read -> 400, and nothing is stored.
#[tokio::test]
async fn a_body_shorter_than_its_content_length_is_400_never_stored() {
    let (pool, _c) = test_pool().await;
    insert_channel_with_credential(&pool, "chan-short", "secret-short").await;
    let addr = spawn_with_state(BlobState::new(pool.clone())).await;

    let mut stream = connect_and_write_head(
        addr,
        "chan-short",
        "secret-short",
        "image/png",
        "Content-Length: 100\r\n",
    )
    .await;
    stream
        .write_all(&[1u8; 10])
        .await
        .expect("write partial body");
    stream.shutdown().await.expect("half-close");
    let status = read_status_code(stream, Duration::from_secs(10)).await;
    assert_eq!(status, 400);
    assert_eq!(stored_blob_count(&pool, "chan-short").await, 0);
}

/// R1: an upload deletes nothing. The retention `blob` class (hourly, batched) is the only sweeper: with 150 old orphans one upload
/// leaves all 150 (plus the new blob).
#[tokio::test]
async fn an_upload_deletes_nothing_the_retention_class_is_the_only_sweeper() {
    let (pool, _c) = test_pool().await;
    insert_channel_with_credential(&pool, "chan-sweep", "secret-sweep").await;
    for n in 0..150u32 {
        sqlx::query("INSERT INTO blob (channel_instance_id, sha256, mime, size, bytes, created_at) VALUES ('chan-sweep', $1, 'image/png', 3, 'abc', now() - interval '2 hours')")
            .bind(format!("{:064x}", n + 1))
            .execute(&pool)
            .await
            .unwrap();
    }
    let addr = spawn_with_state(BlobState::new(pool.clone())).await;
    let mut stream = connect_and_write_head(
        addr,
        "chan-sweep",
        "secret-sweep",
        "image/png",
        "Content-Length: 5\r\n",
    )
    .await;
    stream.write_all(b"fresh").await.unwrap();
    assert_eq!(read_status_code(stream, Duration::from_secs(10)).await, 201);
    assert_eq!(
        stored_blob_count(&pool, "chan-sweep").await,
        150 + 1,
        "no orphan was deleted, the new blob was added"
    );
}
