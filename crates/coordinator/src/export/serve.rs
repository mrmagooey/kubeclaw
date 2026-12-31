//! Reading an export's bytes (docs/specs/2026-12-30-v2-run-file-export.md 8.8), shared by the gateway, user and admin content routes.
//!
//! The object is streamed from the bucket to the reader through a producer task and a bounded channel (as the audit export does): the
//! producer hashes and counts what it forwards and holds back the last [`HOLD_BACK`] bytes until the whole object is read and its size
//! and SHA-256 match the row. A mismatch, a short or long object, a bucket error mid-stream, a bucket that stops sending or a reader that
//! stops reading for [`NO_PROGRESS`] ends the body with an error, so the connection aborts and the reader sees fewer bytes than
//! `Content-Length`: a damaged export is never delivered as complete. Nothing is buffered whole and no byte is logged.

use super::metrics;
use super::store::{ExportStore, StoreError};
use super::{Exports, ReadPermit};
use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue};
use axum::response::Response;
use bytes::Bytes;
use futures::stream::{BoxStream, StreamExt};
use kubeclaw_store::run_export::ExportRow;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// Bytes held back until the hash of the whole object matches.
pub const HOLD_BACK: usize = 64 * 1024;
/// How long a content read may make no progress (the bucket sends nothing, or the reader takes nothing) before it is ended.
pub const NO_PROGRESS: Duration = Duration::from_secs(30);
/// Chunks in flight between the producer and the response body.
const CHANNEL: usize = 4;

/// What the streamed object must be: the row's size and digest; `id` and `surface` (`gateway`, `user`, `admin`) are for the log and the
/// read counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Expected {
    pub id: Uuid,
    pub size: u64,
    pub sha256: [u8; 32],
    pub surface: &'static str,
}

impl Expected {
    /// `None` for a row without a committed digest or with a negative size (never a `ready` row).
    pub fn of(row: &ExportRow, surface: &'static str) -> Option<Expected> {
        Some(Expected {
            id: row.id,
            size: u64::try_from(row.size).ok()?,
            sha256: row.sha256.as_deref()?.try_into().ok()?,
            surface,
        })
    }
}

/// GetObject and the first chunk, each within `no_progress`: a bucket that fails or stalls before the first byte is an error the caller
/// answers with a `502`, before any response head. The chunk read is put back in front of the stream.
pub async fn open(
    store: &dyn ExportStore,
    key: &str,
    no_progress: Duration,
) -> Result<BoxStream<'static, Result<Bytes, StoreError>>, StoreError> {
    let stalled = || StoreError::Other(anyhow::anyhow!("the export bucket did not answer in time"));
    let mut body = tokio::time::timeout(no_progress, store.get(key))
        .await
        .map_err(|_| stalled())??;
    match tokio::time::timeout(no_progress, body.next()).await {
        Err(_) => Err(stalled()),
        Ok(None) => Ok(futures::stream::empty().boxed()),
        Ok(Some(Err(e))) => Err(e),
        Ok(Some(Ok(first))) => Ok(futures::stream::iter([Ok(first)]).chain(body).boxed()),
    }
}

/// The whole answer of a content read once the caller has admitted it (row resolved, permit taken, audit row written): GetObject, the
/// headers of [`headers`] and the verified body. `None` when the bucket fails or stalls before the first byte (the caller answers its
/// own `502`); the permit is released then. Shared by the gateway, user and operator routes, so there is one streaming path.
pub async fn response(
    exports: &Exports,
    row: &ExportRow,
    expected: Expected,
    permit: ReadPermit,
) -> Option<Response> {
    let no_progress = exports.no_progress();
    let body = match open(exports.store.as_ref(), &row.object_key, no_progress).await {
        Ok(body) => body,
        Err(e) => {
            // The store's error text can carry a response body; the export id and the kind are enough.
            let kind = if matches!(e, StoreError::NotFound) {
                "missing"
            } else {
                "failed"
            };
            tracing::error!(export = %row.id, kind, "an export read could not open its object");
            return None;
        }
    };
    let mut resp = Response::new(verified(body, expected, no_progress, permit));
    *resp.headers_mut() = headers(row);
    Some(resp)
}

/// Why a read was ended early.
enum Ended {
    /// The size or the digest did not match the row.
    Integrity(&'static str),
    /// The bucket failed or stalled, or the reader stalled or went away.
    Aborted(&'static str),
}

/// The response body of a content read (see the module comment). `hold` (the read permit) is released when the producer ends: done,
/// failed, or the reader stalled for `no_progress` or went away; dropping the bucket stream with it closes the bucket connection.
pub fn verified<H: Send + 'static>(
    body: BoxStream<'static, Result<Bytes, StoreError>>,
    expected: Expected,
    no_progress: Duration,
    hold: H,
) -> Body {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(CHANNEL);
    let aborted = Arc::new(AtomicBool::new(false));
    tokio::spawn(produce(
        body,
        expected,
        no_progress,
        tx,
        aborted.clone(),
        hold,
    ));
    let stream = async_stream::stream! {
        while let Some(item) = rx.recv().await {
            yield item;
        }
        // A channel closed by a producer that gave up ends with an error, never a clean (truncated) end.
        if aborted.load(Ordering::SeqCst) {
            yield Err(std::io::Error::other("the export read was aborted"));
        }
    };
    Body::from_stream(stream)
}

/// Sets the abort flag when dropped during a panic, so the body ends with an error rather than a clean end.
struct PanicGuard(Arc<AtomicBool>);

impl Drop for PanicGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.store(true, Ordering::SeqCst);
        }
    }
}

async fn produce<H>(
    mut body: BoxStream<'static, Result<Bytes, StoreError>>,
    expected: Expected,
    no_progress: Duration,
    tx: tokio::sync::mpsc::Sender<Result<Bytes, std::io::Error>>,
    aborted: Arc<AtomicBool>,
    hold: H,
) {
    let _hold = hold;
    let _guard = PanicGuard(aborted.clone());
    let id = expected.id;
    match pump(&mut body, &expected, no_progress, &tx).await {
        Ok(()) => metrics::record_read(expected.surface, "ok"),
        Err(Ended::Integrity(why)) => {
            aborted.store(true, Ordering::SeqCst);
            metrics::record_read(expected.surface, "integrity");
            tracing::error!(export = %id, "an export read was aborted: {why}");
        }
        Err(Ended::Aborted(why)) => {
            aborted.store(true, Ordering::SeqCst);
            metrics::record_read(expected.surface, "aborted");
            tracing::warn!(export = %id, "an export read was aborted: {why}");
        }
    }
}

async fn send(
    tx: &tokio::sync::mpsc::Sender<Result<Bytes, std::io::Error>>,
    chunk: Bytes,
    no_progress: Duration,
) -> Result<(), Ended> {
    use tokio::sync::mpsc::error::SendTimeoutError;
    let n = chunk.len() as u64;
    match tx.send_timeout(Ok(chunk), no_progress).await {
        Ok(()) => {
            metrics::add_bytes("out", n);
            Ok(())
        }
        Err(SendTimeoutError::Timeout(_)) => Err(Ended::Aborted("the reader made no progress")),
        Err(SendTimeoutError::Closed(_)) => Err(Ended::Aborted("the reader went away")),
    }
}

/// Forwards everything but the last [`HOLD_BACK`] bytes as it arrives, then the rest once size and digest match.
async fn pump(
    body: &mut BoxStream<'static, Result<Bytes, StoreError>>,
    expected: &Expected,
    no_progress: Duration,
    tx: &tokio::sync::mpsc::Sender<Result<Bytes, std::io::Error>>,
) -> Result<(), Ended> {
    let mut hasher = Sha256::new();
    let mut seen: u64 = 0;
    let mut held: VecDeque<Bytes> = VecDeque::new();
    let mut held_len = 0usize;
    loop {
        let next = tokio::time::timeout(no_progress, body.next())
            .await
            .map_err(|_| Ended::Aborted("the bucket made no progress"))?;
        let Some(chunk) = next else { break };
        let chunk = chunk.map_err(|_| Ended::Aborted("the bucket failed mid-stream"))?;
        seen = seen.saturating_add(chunk.len() as u64);
        if seen > expected.size {
            return Err(Ended::Integrity("the object is longer than its row"));
        }
        hasher.update(&chunk);
        held_len += chunk.len();
        held.push_back(chunk);
        while held_len > HOLD_BACK {
            let Some(front) = held.front_mut() else { break };
            let take = front.len().min(held_len - HOLD_BACK);
            let out = front.split_to(take);
            if front.is_empty() {
                held.pop_front();
            }
            held_len -= take;
            send(tx, out, no_progress).await?;
        }
    }
    if seen != expected.size {
        return Err(Ended::Integrity("the object is shorter than its row"));
    }
    if hasher.finalize().as_slice() != expected.sha256 {
        return Err(Ended::Integrity(
            "the object's digest does not match its row",
        ));
    }
    for chunk in held {
        send(tx, chunk, no_progress).await?;
    }
    Ok(())
}

/// The headers of a content answer: `application/octet-stream`, the row's size, no caching, no sniffing, the digest, and the path as an
/// RFC 5987 ext-value (`UTF-8''` and percent-encoded UTF-8, so no quote, CR or LF of a file name can reach the header).
pub fn headers(row: &ExportRow) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(row.size.max(0)));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    if let Ok(v) = HeaderValue::from_str(&hex::encode(row.sha256.as_deref().unwrap_or_default())) {
        h.insert(HeaderName::from_static("x-kubeclaw-export-sha256"), v);
    }
    let path = crate::gateway::attachments::rfc5987_encode(&row.path);
    if let Ok(v) = HeaderValue::from_str(&format!("UTF-8''{path}")) {
        h.insert(HeaderName::from_static("x-kubeclaw-export-path"), v);
    }
    h
}

/// One export in a list or an item answer.
pub fn item_json(row: &ExportRow) -> Value {
    json!({
        "id": row.id,
        "path": row.path,
        "size": row.size,
        "sha256": row.sha256.as_deref().map(hex::encode),
        "run_id": row.run_id,
        "sandbox": row.sandbox,
        "created_at": crate::admin::timefmt::rfc3339(row.created_at),
        "expires_at": crate::admin::timefmt::value(row.expires_at),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubeclaw_store::run_export::Anchor;

    fn expected(data: &[u8]) -> Expected {
        Expected {
            id: Uuid::from_u128(7),
            size: data.len() as u64,
            sha256: Sha256::digest(data).into(),
            surface: "gateway",
        }
    }

    type Feed = tokio::sync::mpsc::UnboundedSender<Result<Bytes, StoreError>>;

    /// A source stream fed by hand, chunk by chunk.
    fn source() -> (Feed, BoxStream<'static, Result<Bytes, StoreError>>) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (
            tx,
            tokio_stream::wrappers::UnboundedReceiverStream::new(rx).boxed(),
        )
    }

    /// Reads data frames until `n` bytes arrived, or `None` if the body ends or errors first.
    async fn read_n(
        body: &mut (impl futures::Stream<Item = Result<Bytes, axum::Error>> + Unpin),
        n: usize,
    ) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        while out.len() < n {
            match body.next().await {
                Some(Ok(b)) => out.extend_from_slice(&b),
                _ => return None,
            }
        }
        Some(out)
    }

    /// Everything the body yields until it ends: the bytes, and whether it ended with an error.
    async fn drain(
        body: &mut (impl futures::Stream<Item = Result<Bytes, axum::Error>> + Unpin),
    ) -> (Vec<u8>, bool) {
        let mut out = Vec::new();
        while let Some(item) = body.next().await {
            match item {
                Ok(b) => out.extend_from_slice(&b),
                Err(_) => return (out, true),
            }
        }
        (out, false)
    }

    fn data(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i % 251) as u8).collect()
    }

    #[tokio::test]
    async fn the_tail_is_sent_only_after_the_hash_matches() {
        let object = data(200 * 1024);
        let (feed, src) = source();
        let mut body = verified(src, expected(&object), NO_PROGRESS, ()).into_data_stream();
        feed.send(Ok(Bytes::copy_from_slice(&object))).unwrap();
        let head = read_n(&mut body, object.len() - HOLD_BACK).await.unwrap();
        assert_eq!(head, object[..object.len() - HOLD_BACK]);
        // The tail waits for the end of the object.
        assert!(
            tokio::time::timeout(Duration::from_millis(200), body.next())
                .await
                .is_err(),
            "the last 64 KiB must not be sent before the digest is known"
        );
        drop(feed);
        let (tail, failed) = drain(&mut body).await;
        assert!(!failed);
        assert_eq!(tail, object[object.len() - HOLD_BACK..]);
    }

    #[tokio::test]
    async fn a_mismatch_aborts_before_the_tail() {
        let object = data(200 * 1024);
        let mut damaged = object.clone();
        damaged[object.len() - 10] ^= 0xff;
        let (feed, src) = source();
        let body = verified(src, expected(&object), NO_PROGRESS, ());
        for c in damaged.chunks(64 * 1024) {
            feed.send(Ok(Bytes::copy_from_slice(c))).unwrap();
        }
        drop(feed);
        let (got, failed) = drain(&mut body.into_data_stream()).await;
        assert!(failed, "a digest mismatch ends the body with an error");
        assert_eq!(
            got.len(),
            object.len() - HOLD_BACK,
            "the tail is never sent"
        );
        assert_eq!(got, object[..got.len()]);
    }

    #[tokio::test]
    async fn a_short_object_aborts() {
        let object = data(100 * 1024);
        let (feed, src) = source();
        let body = verified(src, expected(&object), NO_PROGRESS, ());
        feed.send(Ok(Bytes::copy_from_slice(&object[..90 * 1024])))
            .unwrap();
        drop(feed);
        let (got, failed) = drain(&mut body.into_data_stream()).await;
        assert!(failed);
        assert!(got.len() < object.len());

        // A long object aborts too, and a bucket error mid-stream.
        let (feed, src) = source();
        let body = verified(src, expected(&object), NO_PROGRESS, ());
        let mut long = object.clone();
        long.push(0);
        feed.send(Ok(Bytes::from(long))).unwrap();
        drop(feed);
        assert!(drain(&mut body.into_data_stream()).await.1);
        let (feed, src) = source();
        let body = verified(src, expected(&object), NO_PROGRESS, ());
        feed.send(Ok(Bytes::copy_from_slice(&object[..1024])))
            .unwrap();
        feed.send(Err(StoreError::Other(anyhow::anyhow!("reset"))))
            .unwrap();
        assert!(drain(&mut body.into_data_stream()).await.1);
        // Control: the whole object, in pieces, is delivered whole and clean.
        let (feed, src) = source();
        let body = verified(src, expected(&object), NO_PROGRESS, ());
        for c in object.chunks(7000) {
            feed.send(Ok(Bytes::copy_from_slice(c))).unwrap();
        }
        drop(feed);
        assert_eq!(drain(&mut body.into_data_stream()).await, (object, false));
    }

    #[tokio::test(start_paused = true)]
    async fn a_stall_ends_the_body() {
        let object = data(10);
        let held = Arc::new(());
        let started = tokio::time::Instant::now();
        let body = verified(
            futures::stream::pending().boxed(),
            expected(&object),
            NO_PROGRESS,
            held.clone(),
        );
        let (got, failed) = drain(&mut body.into_data_stream()).await;
        assert!(failed && got.is_empty());
        assert!(started.elapsed() >= NO_PROGRESS);
        tokio::task::yield_now().await;
        assert_eq!(Arc::strong_count(&held), 1, "the read permit is released");
    }

    #[tokio::test(start_paused = true)]
    async fn a_reader_that_stops_reading_releases_the_hold() {
        let object = data(4 * 1024 * 1024);
        let held = Arc::new(());
        let src = futures::stream::iter(
            object
                .chunks(64 * 1024)
                .map(|c| Ok(Bytes::copy_from_slice(c)))
                .collect::<Vec<_>>(),
        )
        .boxed();
        let body = verified(src, expected(&object), NO_PROGRESS, held.clone());
        tokio::time::sleep(NO_PROGRESS + Duration::from_secs(1)).await;
        assert_eq!(Arc::strong_count(&held), 1, "the producer gave up");
        drop(body);
    }

    #[tokio::test]
    async fn open_puts_the_first_chunk_back_and_reports_early_failures() {
        let store = super::super::memory::MemoryStore::new();
        let object = data(150 * 1024);
        store.put("k", Bytes::from(object.clone())).await.unwrap();
        let mut s = open(&store, "k", NO_PROGRESS).await.unwrap();
        let mut got = Vec::new();
        while let Some(c) = s.next().await {
            got.extend_from_slice(&c.unwrap());
        }
        assert_eq!(got, object);
        assert!(open(&store, "missing", NO_PROGRESS).await.is_err());
        store.fail_next("get");
        assert!(open(&store, "k", NO_PROGRESS).await.is_err());
    }

    fn row(path: &str) -> ExportRow {
        ExportRow {
            id: Uuid::from_u128(1),
            anchor: Anchor::Task(Uuid::from_u128(2)),
            capability: Some("echo".into()),
            principal: Uuid::from_u128(3),
            conversation_id: None,
            run_id: Some(Uuid::from_u128(4)),
            sandbox: "sbx".into(),
            path: path.into(),
            size: 3,
            sha256: Some(vec![0xab; 32]),
            object_key: "p/task/x/y".into(),
            upload_id: None,
            state: "ready".into(),
            created_at: chrono::Utc::now(),
            committed_at: Some(chrono::Utc::now()),
            expires_at: None,
        }
    }

    #[test]
    fn the_path_header_is_rfc5987_encoded() {
        let h = headers(&row("out dir/50% ü \"q\".txt"));
        let v = h["x-kubeclaw-export-path"].to_str().unwrap();
        assert_eq!(v, "UTF-8''out%20dir%2F50%25%20%C3%BC%20%22q%22.txt");
        assert!(!v.contains('"') && !v.contains('\r') && !v.contains('\n'));
        let h = headers(&row("a\r\nX-Evil: 1"));
        assert!(h.get("x-evil").is_none());
        assert_eq!(h["x-kubeclaw-export-path"], "UTF-8''a%0D%0AX-Evil%3A%201");
        assert_eq!(h["content-type"], "application/octet-stream");
        assert_eq!(h["content-length"], "3");
        assert_eq!(h["cache-control"], "no-store");
        assert_eq!(h["x-content-type-options"], "nosniff");
        assert_eq!(h["x-kubeclaw-export-sha256"], "ab".repeat(32));
        assert_eq!(h.len(), 6, "{h:?}");
    }

    #[test]
    fn an_item_has_exactly_the_documented_members() {
        let v = item_json(&row("a.txt"));
        let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "created_at",
                "expires_at",
                "id",
                "path",
                "run_id",
                "sandbox",
                "sha256",
                "size"
            ]
        );
        assert_eq!(v["sha256"], "ab".repeat(32));
        assert!(v["expires_at"].is_null());
    }

    #[test]
    fn expected_needs_a_digest() {
        let mut r = row("a");
        assert_eq!(Expected::of(&r, "gateway").unwrap().size, 3);
        r.sha256 = None;
        assert!(Expected::of(&r, "gateway").is_none());
        r.sha256 = Some(vec![0; 31]);
        assert!(Expected::of(&r, "gateway").is_none());
    }
}
