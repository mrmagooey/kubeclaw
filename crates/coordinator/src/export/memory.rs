//! An in-memory [`ExportStore`] for tests (like `jobs::fake`): no network, deterministic, with a fault injector and a way to corrupt an
//! object after the fact.

use super::store::{ExportStore, PartTag, StoreError};
use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::{BoxStream, StreamExt};
use std::collections::{BTreeMap, HashSet};
use std::sync::Mutex;

/// The size of the chunks `get` yields.
const CHUNK: usize = 64 * 1024;

#[derive(Default)]
struct Inner {
    objects: BTreeMap<String, Vec<u8>>,
    /// `(key, upload id)` to the parts uploaded so far, by index.
    uploads: BTreeMap<(String, String), BTreeMap<usize, Vec<u8>>>,
    calls: Vec<&'static str>,
    fail: HashSet<&'static str>,
    next_upload: u64,
    /// Keys whose `delete` and `abort` are always refused (a 403 or an object lock).
    refused: HashSet<String>,
    /// Every call fails as an unreachable bucket does.
    unreachable: bool,
    /// Calls that take effect once and then answer with an error (an answer lost on the way back).
    lost: HashSet<&'static str>,
    /// Keys whose `delete` and `abort` never answer (a stalled request).
    stalled: HashSet<String>,
}

#[derive(Default)]
pub struct MemoryStore {
    inner: Mutex<Inner>,
}

impl MemoryStore {
    pub fn new() -> MemoryStore {
        MemoryStore::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Records the call and fails it once when `fail_next` armed it.
    fn enter(&self, op: &'static str) -> Result<std::sync::MutexGuard<'_, Inner>, StoreError> {
        let mut g = self.lock();
        g.calls.push(op);
        if g.unreachable {
            return Err(StoreError::Other(anyhow::Error::new(
                super::store::Unreachable,
            )));
        }
        if g.fail.remove(op) {
            return Err(StoreError::Other(anyhow::anyhow!("injected {op} failure")));
        }
        Ok(g)
    }

    pub fn objects(&self) -> BTreeMap<String, Vec<u8>> {
        self.lock().objects.clone()
    }

    /// Multipart uploads created and neither completed nor aborted.
    pub fn open_uploads(&self) -> usize {
        self.lock().uploads.len()
    }

    /// Every call so far, in order: `put`, `create`, `part`, `complete`, `abort`, `get`, `delete`.
    pub fn calls(&self) -> Vec<&'static str> {
        self.lock().calls.clone()
    }

    /// The next call of `op` (one of the names `calls` reports) fails once.
    pub fn fail_next(&self, op: &'static str) {
        self.lock().fail.insert(op);
    }

    /// The next `complete` takes effect and then fails once, as a complete whose answer was lost does.
    pub fn lose_next_complete(&self) {
        self.lock().lost.insert("complete");
    }

    /// `delete` and `abort_multipart` of `key` fail from now on (a refusal that names the object, not a transport failure).
    pub fn refuse_key(&self, key: &str) {
        self.lock().refused.insert(key.to_string());
    }

    /// `delete` and `abort_multipart` of `key` never answer from now on.
    pub fn stall_key(&self, key: &str) {
        self.lock().stalled.insert(key.to_string());
    }

    /// Waits forever when `key` is stalled (the lock is not held while waiting).
    async fn stall(&self, key: &str) {
        let stalled = self.lock().stalled.contains(key);
        if stalled {
            std::future::pending::<()>().await;
        }
    }

    /// Every call fails as an unreachable bucket does, until called with `false`.
    pub fn set_unreachable(&self, down: bool) {
        self.lock().unreachable = down;
    }

    /// Flips every bit of one byte of a stored object; a missing key or index is a no-op.
    pub fn corrupt(&self, key: &str, byte_index: usize) {
        if let Some(b) = self
            .lock()
            .objects
            .get_mut(key)
            .and_then(|o| o.get_mut(byte_index))
        {
            *b ^= 0xff;
        }
    }
}

#[async_trait]
impl ExportStore for MemoryStore {
    async fn put(&self, key: &str, body: Bytes) -> Result<(), StoreError> {
        self.enter("put")?
            .objects
            .insert(key.to_string(), body.to_vec());
        Ok(())
    }

    async fn create_multipart(&self, key: &str) -> Result<String, StoreError> {
        let mut g = self.enter("create")?;
        g.next_upload += 1;
        let id = format!("upload-{}", g.next_upload);
        g.uploads
            .insert((key.to_string(), id.clone()), BTreeMap::new());
        Ok(id)
    }

    async fn upload_part(
        &self,
        key: &str,
        upload_id: &str,
        index: usize,
        body: Bytes,
    ) -> Result<PartTag, StoreError> {
        let mut g = self.enter("part")?;
        let parts = g
            .uploads
            .get_mut(&(key.to_string(), upload_id.to_string()))
            .ok_or_else(|| StoreError::Other(anyhow::anyhow!("no such upload")))?;
        parts.insert(index, body.to_vec());
        Ok(PartTag(format!("{upload_id}:{index}")))
    }

    async fn complete_multipart(
        &self,
        key: &str,
        upload_id: &str,
        parts: Vec<PartTag>,
    ) -> Result<(), StoreError> {
        let mut g = self.enter("complete")?;
        let slot = (key.to_string(), upload_id.to_string());
        let uploaded = g
            .uploads
            .get(&slot)
            .ok_or_else(|| StoreError::Other(anyhow::anyhow!("no such upload")))?;
        let mut joined = Vec::new();
        for tag in &parts {
            let index: usize = tag
                .0
                .strip_prefix(&format!("{upload_id}:"))
                .and_then(|i| i.parse().ok())
                .ok_or_else(|| StoreError::Other(anyhow::anyhow!("part tag of another upload")))?;
            joined.extend_from_slice(
                uploaded
                    .get(&index)
                    .ok_or_else(|| StoreError::Other(anyhow::anyhow!("missing part")))?,
            );
        }
        g.uploads.remove(&slot);
        g.objects.insert(key.to_string(), joined);
        if g.lost.remove("complete") {
            return Err(StoreError::Other(anyhow::anyhow!(
                "the complete answer was lost"
            )));
        }
        Ok(())
    }

    async fn abort_multipart(&self, key: &str, upload_id: &str) -> Result<(), StoreError> {
        self.stall(key).await;
        let mut g = self.enter("abort")?;
        if g.refused.contains(key) {
            return Err(StoreError::Other(anyhow::anyhow!(
                "access denied for the object"
            )));
        }
        g.uploads.remove(&(key.to_string(), upload_id.to_string()));
        Ok(())
    }

    async fn get(
        &self,
        key: &str,
    ) -> Result<BoxStream<'static, Result<Bytes, StoreError>>, StoreError> {
        let body = self
            .enter("get")?
            .objects
            .get(key)
            .cloned()
            .ok_or(StoreError::NotFound)?;
        let chunks: Vec<Result<Bytes, StoreError>> = body
            .chunks(CHUNK)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect();
        Ok(futures::stream::iter(chunks).boxed())
    }

    async fn delete(&self, key: &str) -> Result<(), StoreError> {
        self.stall(key).await;
        let mut g = self.enter("delete")?;
        if g.refused.contains(key) {
            return Err(StoreError::Other(anyhow::anyhow!(
                "access denied for the object"
            )));
        }
        g.objects.remove(key);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::TryStreamExt;

    async fn read_all(s: &MemoryStore, key: &str) -> Vec<u8> {
        s.get(key)
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .concat()
    }

    #[tokio::test]
    async fn memory_store_multipart_round_trip_and_abort() {
        let s = MemoryStore::new();
        let id = s.create_multipart("k").await.unwrap();
        // Uploaded out of order; the completion list decides the order.
        let t1 = s
            .upload_part("k", &id, 1, Bytes::from_static(b"world"))
            .await
            .unwrap();
        let t0 = s
            .upload_part("k", &id, 0, Bytes::from_static(b"hello "))
            .await
            .unwrap();
        assert_eq!(s.open_uploads(), 1);
        assert!(s.objects().is_empty(), "nothing readable before complete");
        s.complete_multipart("k", &id, vec![t0, t1]).await.unwrap();
        assert_eq!(s.open_uploads(), 0);
        assert_eq!(read_all(&s, "k").await, b"hello world");

        let id = s.create_multipart("gone").await.unwrap();
        s.upload_part("gone", &id, 0, Bytes::from_static(b"x"))
            .await
            .unwrap();
        s.abort_multipart("gone", &id).await.unwrap();
        assert_eq!(s.open_uploads(), 0);
        assert!(!s.objects().contains_key("gone"));
        s.abort_multipart("gone", &id).await.unwrap();
        assert_eq!(
            s.calls(),
            ["create", "part", "part", "complete", "get", "create", "part", "abort", "abort"]
        );
    }

    #[tokio::test]
    async fn memory_store_fail_next_fails_once() {
        let s = MemoryStore::new();
        s.fail_next("put");
        assert!(s.put("k", Bytes::from_static(b"a")).await.is_err());
        assert!(s.objects().is_empty());
        s.put("k", Bytes::from_static(b"a")).await.unwrap();
        assert_eq!(s.objects().len(), 1);
        assert_eq!(s.calls(), ["put", "put"]);
    }

    #[tokio::test]
    async fn get_missing_is_not_found_delete_missing_is_ok_and_corrupt_flips_a_byte() {
        let s = MemoryStore::new();
        assert!(matches!(
            s.get("nope").await.err(),
            Some(StoreError::NotFound)
        ));
        s.delete("nope").await.unwrap();
        s.put("k", Bytes::from(vec![0u8; 3 * CHUNK])).await.unwrap();
        s.corrupt("k", 5);
        let body = read_all(&s, "k").await;
        assert_eq!((body[5], body[4], body.len()), (0xff, 0, 3 * CHUNK));
    }
}
