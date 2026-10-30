//! The opt-in large attachment tier of the blob server (docs/specs/2026-10-29-v2-small-interface-items.md C2-C4, C7 layer 1, C15):
//! a real in-process axum server against real Postgres. The 16-permit gate and the 5 MiB contract are in `blob.rs` / `blob_robustness.rs`.
//!
//! Where the server answers before the body is fully sent (a refusal at the crossing chunk), the client may see a connection reset
//! instead of the status; those probes use `upload_early` (status asserted whenever one is read) and are ALSO pinned by a side
//! effect (nothing stored, permits intact) and by a deterministic one-byte-over variant that leaves nothing unsent.

use std::sync::Arc;
use std::time::Duration;

use kubeclaw_coordinator::blob::{MAX_ATTACHMENT_BYTES, MAX_LARGE_READS, MAX_LARGE_UPLOADS};
use kubeclaw_coordinator::{blob_router, BlobState};
use sha2::Digest;
use sqlx::PgPool;

const MIB: usize = 1024 * 1024;
const OVER_INLINE: usize = MAX_ATTACHMENT_BYTES + 1;

async fn insert_channel_with_credential(pool: &PgPool, id: &str, credential: &str) {
    let ty = format!("{id}-type");
    sqlx::query("INSERT INTO channel_manifest (type, image, credential_mode, verification, features) VALUES ($1, $2, 'brokered', 'none', '{}'::jsonb)")
        .bind(&ty)
        .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ($1, $2, '{}'::jsonb, $3)")
        .bind(id)
        .bind(&ty)
        .bind(kubeclaw_store::registry::hash_credential(credential))
        .execute(pool)
        .await
        .unwrap();
}

fn image() -> String {
    format!("img@sha256:{}", "a".repeat(64))
}

/// A capability that opted in to large items (`by_handle: true` on `kubeclaw.on_attachment`).
async fn register_by_handle_capability(pool: &PgPool) {
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, hook_config) VALUES ('extractor', $1, 'http://x/mcp', '{}', ARRAY['kubeclaw.on_attachment'], $2)")
        .bind(image())
        .bind(serde_json::json!({"kubeclaw.on_attachment": {"by_handle": true}}))
        .execute(pool)
        .await
        .unwrap();
}

struct Server {
    base: String,
    state: Arc<BlobState>,
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
}

/// Instance `chan` / credential `secret`, a state tuned by `tune`.
async fn server(tune: impl FnOnce(BlobState) -> BlobState) -> Server {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    insert_channel_with_credential(&pool, "chan", "secret").await;
    let state = Arc::new(tune(BlobState::new(pool.clone())));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = blob_router(state.clone());
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Server { base: format!("http://{addr}"), state, pool, _g: g }
}

fn req(s: &Server) -> reqwest::RequestBuilder {
    reqwest::Client::new()
        .post(format!("{}/v1/blobs", s.base))
        .header("x-kubeclaw-instance", "chan")
        .header("authorization", "Bearer secret")
        .header("content-type", "application/pdf")
}

async fn upload(s: &Server, n: usize) -> reqwest::Response {
    req(s).body(vec![9u8; n]).send().await.unwrap()
}

/// For a refusal the server makes before the whole body is sent: `Some((status, text))` when the response was read, `None` on a reset.
async fn upload_early(s: &Server, n: usize) -> Option<(u16, String)> {
    match req(s).body(vec![9u8; n]).send().await {
        Ok(r) => {
            let status = r.status().as_u16();
            Some((status, r.text().await.unwrap_or_default()))
        }
        Err(_) => None,
    }
}

async fn stored(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM blob").fetch_one(pool).await.unwrap()
}

/// Polls until `cond` holds (5 s ceiling), instead of sleeping a fixed time.
async fn eventually(what: &str, cond: impl Fn() -> bool) {
    for _ in 0..100 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}

type Chunk = Result<Vec<u8>, std::io::Error>;

/// A request whose body is `first` bytes, then stays open until the returned sender is dropped.
fn held_upload(s: &Server, first: usize) -> (tokio::task::JoinHandle<reqwest::Response>, tokio::sync::mpsc::Sender<Chunk>) {
    let (tx, rx) = tokio::sync::mpsc::channel::<Chunk>(4);
    let body = reqwest::Body::wrap_stream(tokio_stream::wrappers::ReceiverStream::new(rx));
    let builder = req(s).body(body);
    let h = tokio::spawn(async move { builder.send().await.unwrap() });
    let tx2 = tx.clone();
    tokio::spawn(async move {
        let _ = tx2.send(Ok(vec![9u8; first])).await;
    });
    (h, tx)
}

#[tokio::test]
async fn with_the_tier_off_nothing_above_5_mib_is_accepted_and_the_contract_is_unchanged() {
    let s = server(|b| b).await;
    register_by_handle_capability(&s.pool).await;
    let r = upload(&s, OVER_INLINE).await;
    assert_eq!(r.status(), 413);
    assert_eq!(r.text().await.unwrap(), "attachment exceeds the 5242880-byte ceiling");
    if let Some((status, _)) = upload_early(&s, 6 * MIB).await {
        assert_eq!(status, 413);
    }
    assert_eq!(stored(&s.pool).await, 0);
    assert_eq!(upload(&s, MAX_ATTACHMENT_BYTES).await.status(), 201, "exactly 5 MiB is not large (control)");
    assert_eq!(s.state.large_uploads.available_permits(), MAX_LARGE_UPLOADS, "the tier-off path never takes a large permit");
}

#[tokio::test]
async fn the_tier_on_with_no_by_handle_capability_is_the_same_413_and_stores_nothing() {
    let s = server(|b| b.with_large_attachment_max_bytes(8 * MIB)).await;
    // exactly the inline cap is not large: accepted without any capability (boundary, control for the 413s below)
    assert_eq!(upload(&s, MAX_ATTACHMENT_BYTES).await.status(), 201);
    assert_eq!(stored(&s.pool).await, 1);
    let r = upload(&s, OVER_INLINE).await;
    assert_eq!(r.status(), 413, "5242881 is large");
    assert_eq!(r.text().await.unwrap(), "attachment exceeds the 5242880-byte ceiling");
    if let Some((status, text)) = upload_early(&s, 6 * MIB).await {
        assert_eq!(status, 413);
        assert_eq!(text, "attachment exceeds the 5242880-byte ceiling");
    }
    assert_eq!(stored(&s.pool).await, 1, "only the 5 MiB control exists");
    assert_eq!(s.state.large_uploads.available_permits(), MAX_LARGE_UPLOADS, "a layer-1 refusal takes no permit (the check precedes it)");
    // a capability that declares the hook but did NOT opt in does not open the tier
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks) VALUES ('plain', $1, 'http://x/mcp', '{}', ARRAY['kubeclaw.on_attachment'])")
        .bind(image())
        .execute(&s.pool)
        .await
        .unwrap();
    assert_eq!(upload(&s, OVER_INLINE).await.status(), 413);
    // control: once a by_handle capability is registered the very same upload is stored
    register_by_handle_capability(&s.pool).await;
    assert_eq!(upload(&s, 6 * MIB).await.status(), 201);
    assert_eq!(stored(&s.pool).await, 2);
}

#[tokio::test]
async fn a_large_upload_is_stored_hashed_and_served_whole_and_the_ceiling_is_exact() {
    let s = server(|b| b.with_large_attachment_max_bytes(8 * MIB)).await;
    register_by_handle_capability(&s.pool).await;
    let body = vec![7u8; 6 * MIB];
    let want = format!("{:x}", sha2::Sha256::digest(&body));
    let r = req(&s).body(body.clone()).send().await.unwrap();
    assert_eq!(r.status(), 201);
    let j: serde_json::Value = r.json().await.unwrap();
    assert_eq!((j["sha256"].as_str().unwrap(), j["size"].as_u64().unwrap()), (want.as_str(), (6 * MIB) as u64));
    // the adapter fetch serves the whole row (reader audit: no limit assumed)
    let got = reqwest::Client::new()
        .get(format!("{}/v1/blobs/{want}", s.base))
        .header("x-kubeclaw-instance", "chan")
        .header("authorization", "Bearer secret")
        .send()
        .await
        .unwrap();
    assert_eq!(got.status(), 200);
    assert_eq!(got.bytes().await.unwrap().len(), 6 * MIB);
    // one byte over the inline cap (the crossing lands inside a chunk), exactly the ceiling, and one past it
    assert_eq!(upload(&s, OVER_INLINE).await.status(), 201);
    assert_eq!(upload(&s, 8 * MIB).await.status(), 201);
    let r = upload(&s, 8 * MIB + 1).await;
    assert_eq!(r.status(), 413);
    assert_eq!(r.text().await.unwrap(), "attachment exceeds the 8388608-byte ceiling");
    assert_eq!(s.state.large_uploads.available_permits(), MAX_LARGE_UPLOADS, "success and 413 both release the permit");
    assert_eq!(upload(&s, 8 * MIB).await.status(), 201, "a following large upload works: no leaked permit");
}

#[tokio::test]
async fn a_ceiling_of_exactly_64_mib_accepts_64_mib_and_refuses_one_more_naming_it() {
    let s = server(|b| b.with_large_attachment_max_bytes(64 * MIB)).await;
    register_by_handle_capability(&s.pool).await;
    assert_eq!(upload(&s, 64 * MIB).await.status(), 201, "the database CHECK allows exactly 64 MiB");
    let r = upload(&s, 64 * MIB + 1).await;
    assert_eq!(r.status(), 413);
    assert_eq!(r.text().await.unwrap(), "attachment exceeds the 67108864-byte ceiling");
}

#[tokio::test]
async fn the_crossing_chunk_takes_the_permit_and_two_permits_bound_large_uploads() {
    let s = server(|b| b.with_large_attachment_max_bytes(8 * MIB)).await;
    register_by_handle_capability(&s.pool).await;
    // below 5 MiB: no permit
    let (h0, tx0) = held_upload(&s, MAX_ATTACHMENT_BYTES - 10);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(s.state.large_uploads.available_permits(), 2, "an upload still under the inline cap holds no large permit");
    // the crossing chunk straddles 5 MiB (10 bytes below, 100 bytes sent): the permit is taken now
    tx0.send(Ok(vec![9u8; 100])).await.unwrap();
    let st = s.state.clone();
    eventually("the first large permit", || st.large_uploads.available_permits() == 1).await;
    // a second one
    let (h1, tx1) = held_upload(&s, 6 * MIB);
    let st = s.state.clone();
    eventually("the second large permit", || st.large_uploads.available_permits() == 0).await;
    // the third large upload is refused with 503 and its text (answered at the crossing: the status is read when the client sees one)
    if let Some((status, text)) = upload_early(&s, 6 * MIB).await {
        assert_eq!(status, 503);
        assert_eq!(text, "too many concurrent large uploads");
    }
    let r = upload(&s, OVER_INLINE).await;
    assert_eq!(r.status(), 503);
    assert_eq!(r.text().await.unwrap(), "too many concurrent large uploads");
    assert_eq!(upload(&s, MIB).await.status(), 201, "small uploads do not need a large permit");
    // finishing the first releases its permit and the following large upload works
    drop(tx0);
    assert_eq!(h0.await.unwrap().status(), 201);
    assert_eq!(s.state.large_uploads.available_permits(), 1);
    assert_eq!(upload(&s, 6 * MIB).await.status(), 201);
    drop(tx1);
    assert_eq!(h1.await.unwrap().status(), 201);
    assert_eq!(s.state.large_uploads.available_permits(), 2, "all permits are back");
}

#[tokio::test]
async fn the_permit_is_released_by_a_dropped_connection_and_by_the_request_timeout() {
    let s = server(|b| b.with_large_attachment_max_bytes(8 * MIB).with_request_timeout(Duration::from_millis(1500))).await;
    register_by_handle_capability(&s.pool).await;
    // a stalled large body is ended by the timeout (408) and frees its permit
    let (h, _tx) = held_upload(&s, 6 * MIB);
    let st = s.state.clone();
    eventually("the permit", || st.large_uploads.available_permits() == 1).await;
    let resp = tokio::time::timeout(Duration::from_secs(10), h).await.expect("the request timeout must fire").unwrap();
    assert_eq!(resp.status(), 408);
    assert_eq!(s.state.large_uploads.available_permits(), 2);
    // a client that goes away mid-body: abort the request task, the permit still comes back
    let (h, tx) = held_upload(&s, 6 * MIB);
    let st = s.state.clone();
    eventually("the permit", || st.large_uploads.available_permits() == 1).await;
    h.abort();
    drop(tx);
    let st = s.state.clone();
    eventually("the permit to be released after the connection dropped", || st.large_uploads.available_permits() == 2).await;
    assert_eq!(stored(&s.pool).await, 0, "nothing stored by either");
    assert_eq!(upload(&s, 6 * MIB).await.status(), 201, "a following large upload works: no leaked permit");
}

#[tokio::test]
async fn a_failing_layer_1_check_is_a_500_that_stores_nothing_and_takes_no_permit() {
    let s = server(|b| b.with_large_attachment_max_bytes(8 * MIB)).await;
    register_by_handle_capability(&s.pool).await;
    // the check cannot run: the table it reads is gone (credential verification does not read it)
    sqlx::query("ALTER TABLE capability_manifest RENAME TO capability_manifest_gone").execute(&s.pool).await.unwrap();
    let r = upload(&s, OVER_INLINE).await;
    assert_eq!(r.status(), 500, "a failed check must never accept the upload");
    assert_eq!(r.text().await.unwrap(), "storing attachment failed");
    if let Some((status, _)) = upload_early(&s, 6 * MIB).await {
        assert_eq!(status, 500);
    }
    assert_eq!(stored(&s.pool).await, 0);
    assert_eq!(s.state.large_uploads.available_permits(), MAX_LARGE_UPLOADS);
    assert_eq!(upload(&s, MIB).await.status(), 201, "a small upload never runs the check (control)");
    // the failed check left the server healthy: restore the table and the same upload now succeeds
    sqlx::query("ALTER TABLE capability_manifest_gone RENAME TO capability_manifest").execute(&s.pool).await.unwrap();
    assert_eq!(upload(&s, OVER_INLINE).await.status(), 201);
}

// ===================================================================== F1: bounded large READS

/// Stores `n` bytes as an owned blob of `chan` straight in the table; returns its sha256.
async fn store_blob(s: &Server, n: usize) -> String {
    let bytes = vec![7u8; n];
    let sha = hex::encode(sha2::Sha256::digest(&bytes));
    kubeclaw_store::attachment::insert_blob(&s.pool, "chan", &sha, "application/pdf", n as i64, &bytes).await.unwrap();
    sha
}

async fn download(s: &Server, sha: &str) -> reqwest::Response {
    reqwest::Client::new()
        .get(format!("{}/v1/blobs/{sha}", s.base))
        .header("x-kubeclaw-instance", "chan")
        .header("authorization", "Bearer secret")
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn a_large_read_is_refused_with_503_while_every_read_permit_is_held_and_served_once_one_is_released() {
    let s = server(|b| b.with_large_attachment_max_bytes(8 * MIB)).await;
    let large = store_blob(&s, OVER_INLINE).await;
    let small = store_blob(&s, 1024).await;
    assert_eq!(MAX_LARGE_READS, 4);
    let held = s.state.large_reads.clone().acquire_many_owned(MAX_LARGE_READS as u32).await.unwrap();
    let r = download(&s, &large).await;
    assert_eq!(r.status(), 503);
    assert_eq!(r.text().await.unwrap(), "too many concurrent large downloads");
    let r = download(&s, &small).await;
    assert_eq!((r.status().as_u16(), r.bytes().await.unwrap().len()), (200, 1024), "a small blob never touches the semaphore");
    drop(held);
    let one = s.state.large_reads.clone().acquire_many_owned(MAX_LARGE_READS as u32 - 1).await.unwrap();
    let r = download(&s, &large).await;
    assert_eq!((r.status().as_u16(), r.bytes().await.unwrap().len()), (200, OVER_INLINE), "positive control: one permit free");
    drop(one);
}

#[tokio::test]
async fn the_read_permit_is_released_after_each_large_read() {
    let s = server(|b| b.with_large_attachment_max_bytes(8 * MIB)).await;
    let large = store_blob(&s, OVER_INLINE).await;
    for i in 0..=MAX_LARGE_READS {
        let r = download(&s, &large).await;
        assert_eq!(r.status(), 200, "read {i}");
        assert_eq!(r.bytes().await.unwrap().len(), OVER_INLINE);
    }
    assert_eq!(s.state.large_reads.available_permits(), MAX_LARGE_READS);
}

#[tokio::test]
async fn the_read_permit_lives_in_the_response_body_until_it_is_dropped() {
    use tower::ServiceExt;
    let s = server(|b| b.with_large_attachment_max_bytes(64 * MIB)).await;
    let large = store_blob(&s, OVER_INLINE).await;
    let app = blob_router(s.state.clone());
    let get = |app: axum::Router| {
        let req = axum::http::Request::builder()
            .uri(format!("/v1/blobs/{large}"))
            .header("x-kubeclaw-instance", "chan")
            .header("authorization", "Bearer secret")
            .body(axum::body::Body::empty())
            .unwrap();
        async move { app.oneshot(req).await.unwrap() }
    };
    // In-process and never polled: the bodies cannot be sent, so no socket buffer or timing is involved.
    let mut held = Vec::new();
    for _ in 0..MAX_LARGE_READS {
        let r = get(app.clone()).await;
        assert_eq!(r.status(), 200);
        held.push(r);
    }
    assert_eq!(s.state.large_reads.available_permits(), 0, "every unread body still holds its permit");
    let refused = get(app.clone()).await;
    assert_eq!(refused.status(), 503, "the fifth large read is refused while four bodies are unsent");
    let text = axum::body::to_bytes(refused.into_body(), usize::MAX).await.unwrap();
    assert_eq!(text, "too many concurrent large downloads");
    let first = held.remove(0);
    assert_eq!(axum::body::to_bytes(first.into_body(), usize::MAX).await.unwrap().len(), OVER_INLINE);
    assert_eq!(s.state.large_reads.available_permits(), 1, "a consumed body returns its permit");
    drop(held.remove(0)); // abandoned, not consumed
    assert_eq!(s.state.large_reads.available_permits(), 2, "a dropped body returns its permit");
    drop(held);
    assert_eq!(s.state.large_reads.available_permits(), MAX_LARGE_READS);
}
