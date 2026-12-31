//! One file from the pod into the bucket: the read stream is hashed and counted while it fills one part buffer; a file of at most
//! one part goes up as one put, a longer one as a multipart upload whose id is recorded on the export row before the first part.
//!
//! Nothing here keeps a byte longer than one part buffer, and nothing of the body reaches a log, a row or an error text.

use super::store::{ExportStore, PartTag};
use bytes::Bytes;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tokio::io::{AsyncRead, AsyncReadExt};
use uuid::Uuid;

/// The part buffer: a file of at most this many bytes is one put; a longer one is parts of exactly this size but the last.
pub const PART_BYTES: usize = 8 * 1024 * 1024;

/// Why an upload did not complete. Every one of them aborted the upload (or deleted the single object) before it was returned.
#[derive(Debug)]
pub enum UploadError {
    /// The stream ended before the declared size.
    Short,
    /// The stream held more than the declared size.
    Long,
    /// The per-file deadline passed (or the stream went idle past its limit).
    Deadline,
    /// The bucket refused a call, or the stream failed in another way.
    Store(anyhow::Error),
    /// The export row is no longer `uploading` (the sweep reclaimed it, or an erase marked it).
    Gone,
}

impl std::fmt::Display for UploadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UploadError::Short => f.write_str("the stream ended before the declared size"),
            UploadError::Long => f.write_str("the stream was longer than the declared size"),
            UploadError::Deadline => f.write_str("the transfer deadline passed"),
            UploadError::Store(e) => write!(f, "the transfer failed: {e:#}"),
            UploadError::Gone => f.write_str("the export row is no longer uploading"),
        }
    }
}

impl std::error::Error for UploadError {}

/// A failed upload: why, and whether what it had started in the bucket was undone. Only an undone failure may release the export row;
/// otherwise the row stays `uploading` (with its object key and any upload id, still counted against the caps) for the sweep to finish.
#[derive(Debug)]
pub struct UploadFailure {
    pub error: UploadError,
    /// The multipart upload was aborted or the single object deleted (or nothing had been started).
    pub undone: bool,
}

fn of_io(e: std::io::Error) -> UploadError {
    match e.kind() {
        std::io::ErrorKind::UnexpectedEof => UploadError::Short,
        std::io::ErrorKind::InvalidData => UploadError::Long,
        std::io::ErrorKind::TimedOut => UploadError::Deadline,
        // The error text is the stream's, never the body's.
        _ => UploadError::Store(anyhow::anyhow!("reading the file failed: {}", e.kind())),
    }
}

fn of_store(e: super::StoreError) -> UploadError {
    UploadError::Store(anyhow::Error::new(e))
}

/// What was started in the bucket, so a failure can undo it.
#[derive(Default)]
struct Started {
    upload_id: Option<String>,
    put: bool,
}

/// Streams `body` (exactly `size` bytes, then its end) to `key`, under `deadline`, and returns the sha256 of the bytes. A file of at
/// most [`PART_BYTES`] is one put; a longer one is a multipart upload whose id is written to the `uploading` row `export` before the
/// first part (`Gone` when the row is no longer `uploading`). On any error the upload is aborted and its key deleted (or the single
/// object deleted) and the failure says whether that worked. The row itself is left to the caller.
pub async fn upload(
    store: &dyn ExportStore,
    pool: &PgPool,
    export: Uuid,
    key: &str,
    size: u64,
    body: &mut (dyn AsyncRead + Send + Unpin),
    deadline: tokio::time::Instant,
) -> Result<[u8; 32], UploadFailure> {
    let mut started = Started::default();
    let outcome = match tokio::time::timeout_at(
        deadline,
        transfer(store, pool, export, key, size, body, &mut started),
    )
    .await
    {
        Ok(r) => r,
        Err(_) => Err(UploadError::Deadline),
    };
    match outcome {
        Ok(h) => Ok(h),
        Err(error) => Err(UploadFailure {
            error,
            undone: undo(store, key, &started).await,
        }),
    }
}

/// Aborts the multipart upload and then deletes the key (a complete may have taken effect although its answer was lost, and the abort
/// of a completed upload answers "no such upload"), or deletes the single object. Both calls treat a missing upload or object as done.
/// False when either failed (logged without the key): the caller leaves the row `uploading` for the sweep.
async fn undo(store: &dyn ExportStore, key: &str, started: &Started) -> bool {
    let r = match (&started.upload_id, started.put) {
        (Some(id), _) => remove(store, key, Some(id.as_str())).await,
        (None, true) => store.delete(key).await,
        (None, false) => return true,
    };
    if r.is_err() {
        tracing::warn!("undoing a failed export upload failed; the sweep finishes it");
    }
    r.is_ok()
}

/// Removes everything a move may have left under `key`: the multipart upload `upload_id` (when there is one), then the object. A missing
/// upload or object is done, so this is safe whether or not a complete took effect.
pub async fn remove(
    store: &dyn ExportStore,
    key: &str,
    upload_id: Option<&str>,
) -> Result<(), super::StoreError> {
    if let Some(id) = upload_id {
        store.abort_multipart(key, id).await?;
    }
    store.delete(key).await
}

/// Fills `buf` with up to `want` more bytes of `body`, hashing them. Fewer at the stream's end is `Short`.
async fn fill(
    body: &mut (dyn AsyncRead + Send + Unpin),
    buf: &mut Vec<u8>,
    want: usize,
    hash: &mut Sha256,
) -> Result<(), UploadError> {
    let start = buf.len();
    buf.resize(start + want, 0);
    let mut at = start;
    while at < buf.len() {
        let n = body.read(&mut buf[at..]).await.map_err(of_io)?;
        if n == 0 {
            buf.truncate(at);
            return Err(UploadError::Short);
        }
        at += n;
    }
    hash.update(&buf[start..]);
    Ok(())
}

/// After the declared size the stream must end: one more byte is `Long`.
async fn expect_end(body: &mut (dyn AsyncRead + Send + Unpin)) -> Result<(), UploadError> {
    let mut one = [0u8; 1];
    match body.read(&mut one).await.map_err(of_io)? {
        0 => Ok(()),
        _ => Err(UploadError::Long),
    }
}

async fn transfer(
    store: &dyn ExportStore,
    pool: &PgPool,
    export: Uuid,
    key: &str,
    size: u64,
    body: &mut (dyn AsyncRead + Send + Unpin),
    started: &mut Started,
) -> Result<[u8; 32], UploadError> {
    let mut hash = Sha256::new();
    let part = PART_BYTES as u64;
    if size <= part {
        let mut buf = Vec::with_capacity(size as usize);
        fill(body, &mut buf, size as usize, &mut hash).await?;
        expect_end(body).await?;
        started.put = true;
        store.put(key, Bytes::from(buf)).await.map_err(of_store)?;
        return Ok(hash.finalize().into());
    }
    let id = store.create_multipart(key).await.map_err(of_store)?;
    started.upload_id = Some(id.clone());
    match kubeclaw_store::run_export::set_upload_id(pool, export, &id).await {
        Ok(true) => {}
        Ok(false) => return Err(UploadError::Gone),
        Err(e) => return Err(UploadError::Store(e)),
    }
    let mut tags: Vec<PartTag> = Vec::new();
    let mut left = size;
    while left > 0 {
        let n = left.min(part) as usize;
        let mut buf = Vec::with_capacity(n);
        fill(body, &mut buf, n, &mut hash).await?;
        left -= n as u64;
        if left == 0 {
            expect_end(body).await?;
        }
        let tag = store
            .upload_part(key, &id, tags.len(), Bytes::from(buf))
            .await
            .map_err(of_store)?;
        tags.push(tag);
    }
    store
        .complete_multipart(key, &id, tags)
        .await
        .map_err(of_store)?;
    Ok(hash.finalize().into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::export::memory::MemoryStore;
    use crate::export::StoreError;
    use async_trait::async_trait;
    use futures::stream::BoxStream;
    use kubeclaw_store::run_export::{self as rx, Anchor, ExportCaps, NewExport, Reserved};
    use std::sync::Mutex;
    use std::time::Duration;

    /// A store that records the part sizes and, at the first part, the upload id the row held.
    struct Recording {
        inner: MemoryStore,
        pool: PgPool,
        export: Uuid,
        parts: Mutex<Vec<usize>>,
        id_at_first_part: Mutex<Option<Option<String>>>,
    }

    #[async_trait]
    impl ExportStore for Recording {
        async fn put(&self, key: &str, body: Bytes) -> Result<(), StoreError> {
            self.inner.put(key, body).await
        }
        async fn create_multipart(&self, key: &str) -> Result<String, StoreError> {
            self.inner.create_multipart(key).await
        }
        async fn upload_part(
            &self,
            key: &str,
            upload_id: &str,
            index: usize,
            body: Bytes,
        ) -> Result<PartTag, StoreError> {
            if index == 0 {
                let row = rx::get(&self.pool, self.export, Duration::from_secs(60))
                    .await
                    .unwrap()
                    .unwrap();
                *self.id_at_first_part.lock().unwrap() = Some(row.upload_id);
            }
            self.parts.lock().unwrap().push(body.len());
            self.inner.upload_part(key, upload_id, index, body).await
        }
        async fn complete_multipart(
            &self,
            key: &str,
            upload_id: &str,
            parts: Vec<PartTag>,
        ) -> Result<(), StoreError> {
            self.inner.complete_multipart(key, upload_id, parts).await
        }
        async fn abort_multipart(&self, key: &str, upload_id: &str) -> Result<(), StoreError> {
            self.inner.abort_multipart(key, upload_id).await
        }
        async fn get(
            &self,
            key: &str,
        ) -> Result<BoxStream<'static, Result<Bytes, StoreError>>, StoreError> {
            self.inner.get(key).await
        }
        async fn delete(&self, key: &str) -> Result<(), StoreError> {
            self.inner.delete(key).await
        }
    }

    /// A reserved `uploading` row of `size` bytes under a turn anchor.
    async fn reserved(pool: &PgPool, size: u64) -> Uuid {
        let user = kubeclaw_test_support::fixtures::insert_user(
            pool,
            &format!("u{}", Uuid::new_v4()),
            None,
            "active",
        )
        .await;
        let id = Uuid::new_v4();
        let anchor = Anchor::Turn(format!("turn-{id}"));
        let key = format!("p/x/{id}");
        let r = rx::reserve(
            pool,
            &NewExport {
                id,
                anchor: &anchor,
                principal: user,
                conversation_id: None,
                run_id: None,
                sandbox: "box",
                path: "f.bin",
                size: size as i64,
                object_key: &key,
            },
            ExportCaps {
                anchor_bytes: i64::MAX,
                principal_bytes: 0,
                total_bytes: 0,
            },
        )
        .await
        .unwrap();
        assert!(matches!(r, Reserved::Ok { .. }), "{r:?}");
        id
    }

    fn bytes(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i * 31 % 251) as u8).collect()
    }

    fn later(secs: u64) -> tokio::time::Instant {
        tokio::time::Instant::now() + Duration::from_secs(secs)
    }

    async fn up(
        store: &dyn ExportStore,
        pool: &PgPool,
        export: Uuid,
        size: u64,
        data: Vec<u8>,
    ) -> Result<[u8; 32], UploadError> {
        up_undone(store, pool, export, size, data)
            .await
            .map_err(|f| {
                assert!(f.undone, "{:?}", f.error);
                f.error
            })
    }

    async fn up_undone(
        store: &dyn ExportStore,
        pool: &PgPool,
        export: Uuid,
        size: u64,
        data: Vec<u8>,
    ) -> Result<[u8; 32], UploadFailure> {
        let mut body = std::io::Cursor::new(data);
        upload(store, pool, export, "k", size, &mut body, later(30)).await
    }

    #[tokio::test]
    async fn a_small_file_is_one_put() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let export = reserved(&pool, 5).await;
        let store = MemoryStore::new();
        up(&store, &pool, export, 5, b"hello".to_vec())
            .await
            .unwrap();
        assert_eq!(store.calls(), ["put"]);
        assert_eq!(store.objects()["k"], b"hello");
    }

    #[tokio::test]
    async fn a_large_file_is_parts_of_8_mib_and_the_upload_id_is_stored_first() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let size = 2 * PART_BYTES + 3;
        let export = reserved(&pool, size as u64).await;
        let store = Recording {
            inner: MemoryStore::new(),
            pool: pool.clone(),
            export,
            parts: Mutex::new(Vec::new()),
            id_at_first_part: Mutex::new(None),
        };
        let data = bytes(size);
        up(&store, &pool, export, size as u64, data.clone())
            .await
            .unwrap();
        assert_eq!(
            store.inner.calls(),
            ["create", "part", "part", "part", "complete"]
        );
        assert_eq!(*store.parts.lock().unwrap(), [PART_BYTES, PART_BYTES, 3]);
        assert_eq!(
            *store.id_at_first_part.lock().unwrap(),
            Some(Some("upload-1".to_string())),
            "the upload id is on the row before the first part"
        );
        assert_eq!(store.inner.objects()["k"], data);
        assert_eq!(store.inner.open_uploads(), 0);
    }

    #[tokio::test]
    async fn a_short_stream_aborts_and_leaves_no_object() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        for size in [10usize, PART_BYTES + 10] {
            let export = reserved(&pool, size as u64).await;
            let store = MemoryStore::new();
            let r = up(&store, &pool, export, size as u64, bytes(size - 1)).await;
            assert!(matches!(r, Err(UploadError::Short)), "{size}: {r:?}");
            assert!(store.objects().is_empty(), "{size}");
            assert_eq!(store.open_uploads(), 0, "{size}");
        }
    }

    #[tokio::test]
    async fn a_long_stream_aborts() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        for size in [10usize, PART_BYTES, PART_BYTES + 10] {
            let export = reserved(&pool, size as u64).await;
            let store = MemoryStore::new();
            let r = up(&store, &pool, export, size as u64, bytes(size + 1)).await;
            assert!(matches!(r, Err(UploadError::Long)), "{size}: {r:?}");
            assert!(store.objects().is_empty(), "{size}");
            assert_eq!(store.open_uploads(), 0, "{size}");
        }
    }

    #[tokio::test]
    async fn a_failing_part_aborts_the_upload() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let size = PART_BYTES * 2;
        let export = reserved(&pool, size as u64).await;
        let store = MemoryStore::new();
        store.fail_next("part");
        let r = up(&store, &pool, export, size as u64, bytes(size)).await;
        assert!(matches!(r, Err(UploadError::Store(_))), "{r:?}");
        assert_eq!(store.open_uploads(), 0);
        assert!(store.objects().is_empty());
        assert_eq!(store.calls(), ["create", "part", "abort", "delete"]);
        // A failing single put deletes whatever it may have left.
        let export = reserved(&pool, 4).await;
        store.fail_next("put");
        let r = up(&store, &pool, export, 4, b"abcd".to_vec()).await;
        assert!(matches!(r, Err(UploadError::Store(_))), "{r:?}");
        assert!(store.objects().is_empty());
        assert_eq!(store.calls()[4..], ["put", "delete"]);
    }

    #[tokio::test]
    async fn a_row_that_is_not_uploading_is_gone_and_the_upload_is_aborted() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let size = PART_BYTES + 1;
        let export = reserved(&pool, size as u64).await;
        assert!(rx::mark_erasing(&pool, export).await.unwrap());
        let store = MemoryStore::new();
        let r = up(&store, &pool, export, size as u64, bytes(size)).await;
        assert!(matches!(r, Err(UploadError::Gone)), "{r:?}");
        assert_eq!(store.calls(), ["create", "abort", "delete"]);
        assert_eq!(store.open_uploads(), 0);
    }

    #[tokio::test]
    async fn a_deadline_aborts() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let size = PART_BYTES + 5;
        let export = reserved(&pool, size as u64).await;
        let store = MemoryStore::new();
        // The first part, then a stream that never yields again.
        let first = std::io::Cursor::new(bytes(PART_BYTES));
        let mut body = first.chain(Pending);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
        let r = upload(&store, &pool, export, "k", size as u64, &mut body, deadline).await;
        assert!(
            matches!(
                r,
                Err(UploadFailure {
                    error: UploadError::Deadline,
                    undone: true
                })
            ),
            "{r:?}"
        );
        assert_eq!(store.open_uploads(), 0);
        assert!(store.objects().is_empty());
        assert_eq!(store.calls(), ["create", "part", "abort", "delete"]);
    }

    struct Pending;

    impl AsyncRead for Pending {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            _: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Pending
        }
    }

    #[tokio::test]
    async fn the_hash_is_the_sha256_of_the_bytes() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        for size in [0usize, 1, PART_BYTES, PART_BYTES + 1] {
            let export = reserved(&pool, size as u64).await;
            let store = MemoryStore::new();
            let data = bytes(size);
            let h = up(&store, &pool, export, size as u64, data.clone())
                .await
                .unwrap();
            let want: [u8; 32] = Sha256::digest(&data).into();
            assert_eq!(h, want, "{size}");
            assert_eq!(store.objects()["k"], data, "{size}");
        }
    }

    #[tokio::test]
    async fn a_failed_undo_is_reported_not_undone() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        // A refused abort leaves the parts in the bucket.
        let size = PART_BYTES + 10;
        let export = reserved(&pool, size as u64).await;
        let store = MemoryStore::new();
        store.fail_next("abort");
        let r = up_undone(&store, &pool, export, size as u64, bytes(size - 1)).await;
        assert!(
            matches!(
                r,
                Err(UploadFailure {
                    error: UploadError::Short,
                    undone: false
                })
            ),
            "{r:?}"
        );
        assert_eq!(store.open_uploads(), 1);
        // A failed put whose delete fails too.
        let export = reserved(&pool, 3).await;
        store.fail_next("put");
        store.fail_next("delete");
        let r = up_undone(&store, &pool, export, 3, b"abc".to_vec()).await;
        assert!(
            matches!(
                r,
                Err(UploadFailure {
                    error: UploadError::Store(_),
                    undone: false
                })
            ),
            "{r:?}"
        );
        // Nothing started (a short small file): nothing to undo.
        let export = reserved(&pool, 3).await;
        let r = up_undone(&store, &pool, export, 3, b"ab".to_vec()).await;
        assert!(
            matches!(
                r,
                Err(UploadFailure {
                    error: UploadError::Short,
                    undone: true
                })
            ),
            "{r:?}"
        );
    }

    #[tokio::test]
    async fn a_complete_whose_answer_was_lost_is_undone_by_deleting_the_object() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let size = PART_BYTES + 10;
        let export = reserved(&pool, size as u64).await;
        let store = MemoryStore::new();
        store.lose_next_complete();
        let r = up_undone(&store, &pool, export, size as u64, bytes(size)).await;
        assert!(
            matches!(
                r,
                Err(UploadFailure {
                    error: UploadError::Store(_),
                    undone: true
                })
            ),
            "{r:?}"
        );
        assert!(
            store.objects().is_empty(),
            "the completed object is deleted"
        );
        assert_eq!(store.open_uploads(), 0);
        assert_eq!(
            store.calls(),
            ["create", "part", "part", "complete", "abort", "delete"]
        );
        // The same, but the delete fails: not undone, so the caller keeps the row for the sweep.
        let export = reserved(&pool, size as u64).await;
        store.lose_next_complete();
        store.fail_next("delete");
        let r = up_undone(&store, &pool, export, size as u64, bytes(size)).await;
        assert!(
            matches!(
                r,
                Err(UploadFailure {
                    error: UploadError::Store(_),
                    undone: false
                })
            ),
            "{r:?}"
        );
        assert_eq!(store.objects().len(), 1, "the object stays for the sweep");
    }

    #[test]
    fn the_part_buffer_is_8_mib() {
        assert_eq!(PART_BYTES, 8_388_608);
    }
}
