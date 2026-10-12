//! A TTL cache in front of any `SecretStore` (spec section 4.2). It caches ONLY shared managed values and external
//! values; per-user values and legacy file values are read from the backend on every request. Errors are never cached
//! and an expired entry is never served, even when the backend is down (fail closed). A `put`/`delete` through this
//! wrapper invalidates the key, and a read that was already in flight when the write began cannot repopulate it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

use super::{SecretError, SecretLocator, SecretOwner, SecretStore, StoredSecret};

/// A hard bound on entries; shared and external secrets are operator-registered, so this is never reached in practice.
const MAX_ENTRIES: usize = 1024;

struct Entry {
    value: StoredSecret,
    stored_at: Instant,
}

pub struct CachedSecretStore<S> {
    inner: S,
    ttl: Duration,
    entries: Mutex<HashMap<SecretLocator, Entry>>,
    /// Bumped around every write; a read only inserts its result if no write began since the read began.
    epoch: AtomicU64,
}

/// Only shared managed values and external values are cacheable. Per-user values are NEVER cached: a stale or
/// cross-user hit there would be a credential for the wrong principal.
pub fn is_cacheable(r: &SecretLocator) -> bool {
    match r {
        SecretLocator::Managed { owner, .. } => matches!(owner, SecretOwner::Shared),
        SecretLocator::External(_) => true,
        SecretLocator::File { .. } => false,
    }
}

impl<S: SecretStore> CachedSecretStore<S> {
    /// `ttl == 0` disables caching (every read goes to the backend).
    pub fn new(inner: S, ttl: Duration) -> Self {
        CachedSecretStore {
            inner,
            ttl,
            entries: Mutex::new(HashMap::new()),
            epoch: AtomicU64::new(0),
        }
    }

    fn entries(&self) -> MutexGuard<'_, HashMap<SecretLocator, Entry>> {
        // The map holds no invariant a panicking holder could break; recover the guard rather than propagate poison.
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lookup(&self, r: &SecretLocator) -> Option<StoredSecret> {
        let mut map = self.entries();
        if let Some(e) = map.get(r) {
            if e.stored_at.elapsed() < self.ttl {
                return Some(e.value.clone());
            }
        }
        map.remove(r);
        None
    }

    fn insert_if_current(&self, r: &SecretLocator, v: &StoredSecret, epoch: u64) {
        let mut map = self.entries();
        if self.epoch.load(Ordering::SeqCst) != epoch {
            return;
        }
        if map.len() >= MAX_ENTRIES {
            let ttl = self.ttl;
            map.retain(|_, e| e.stored_at.elapsed() < ttl);
            if map.len() >= MAX_ENTRIES {
                return;
            }
        }
        map.insert(
            r.clone(),
            Entry {
                value: v.clone(),
                stored_at: Instant::now(),
            },
        );
    }

    fn invalidate(&self, r: &SecretLocator) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.entries().remove(r);
    }
}

#[async_trait::async_trait]
impl<S: SecretStore> SecretStore for CachedSecretStore<S> {
    async fn get(&self, r: &SecretLocator) -> Result<StoredSecret, SecretError> {
        if !is_cacheable(r) || self.ttl.is_zero() {
            return self.inner.get(r).await;
        }
        if let Some(hit) = self.lookup(r) {
            return Ok(hit);
        }
        let epoch = self.epoch.load(Ordering::SeqCst);
        let fresh = self.inner.get(r).await?;
        self.insert_if_current(r, &fresh, epoch);
        Ok(fresh)
    }

    async fn put(&self, r: &SecretLocator, v: &StoredSecret) -> Result<u64, SecretError> {
        if !is_cacheable(r) {
            return self.inner.put(r, v).await;
        }
        self.epoch.fetch_add(1, Ordering::SeqCst);
        let out = self.inner.put(r, v).await;
        // Invalidate even when the write failed: the backend's state is then unknown.
        self.invalidate(r);
        out
    }

    async fn delete(&self, r: &SecretLocator) -> Result<(), SecretError> {
        if !is_cacheable(r) {
            return self.inner.delete(r).await;
        }
        self.epoch.fetch_add(1, Ordering::SeqCst);
        let out = self.inner.delete(r).await;
        self.invalidate(r);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::ExternalRef;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::Arc;
    use tokio::sync::Notify;
    use uuid::Uuid;
    use zeroize::Zeroizing;

    #[derive(Default)]
    struct Fake {
        data: Mutex<HashMap<SecretLocator, StoredSecret>>,
        gets: AtomicUsize,
        unavailable: AtomicBool,
        gate: Mutex<Option<Arc<Notify>>>,
        entered: Notify,
    }

    #[async_trait::async_trait]
    impl SecretStore for Fake {
        async fn get(&self, r: &SecretLocator) -> Result<StoredSecret, SecretError> {
            self.gets.fetch_add(1, Ordering::SeqCst);
            if self.unavailable.load(Ordering::SeqCst) {
                return Err(SecretError::Unavailable("down".into()));
            }
            let snapshot = self.data.lock().unwrap().get(r).cloned();
            let gate = self.gate.lock().unwrap().take();
            if let Some(g) = gate {
                self.entered.notify_one();
                g.notified().await;
            }
            snapshot.ok_or(SecretError::NotFound)
        }
        async fn put(&self, r: &SecretLocator, v: &StoredSecret) -> Result<u64, SecretError> {
            self.data.lock().unwrap().insert(r.clone(), v.clone());
            Ok(2)
        }
        async fn delete(&self, r: &SecretLocator) -> Result<(), SecretError> {
            self.data.lock().unwrap().remove(r);
            Ok(())
        }
    }

    fn secret(v: &str) -> StoredSecret {
        StoredSecret {
            value: Zeroizing::new(v.to_string()),
            binding: None,
        }
    }
    fn shared(k: &str) -> SecretLocator {
        SecretLocator::Managed {
            owner: SecretOwner::Shared,
            key: k.into(),
        }
    }
    fn user(u: u128, k: &str) -> SecretLocator {
        SecretLocator::Managed {
            owner: SecretOwner::User(Uuid::from_u128(u)),
            key: k.into(),
        }
    }
    fn external() -> SecretLocator {
        SecretLocator::External(ExternalRef::K8s {
            name: "ext".into(),
            key: "k".into(),
        })
    }
    fn gets(c: &CachedSecretStore<Fake>) -> usize {
        c.inner.gets.load(Ordering::SeqCst)
    }
    fn seeded(loc: &SecretLocator, v: &str, ttl: u64) -> CachedSecretStore<Fake> {
        let fake = Fake::default();
        fake.data.lock().unwrap().insert(loc.clone(), secret(v));
        CachedSecretStore::new(fake, Duration::from_secs(ttl))
    }

    #[test]
    fn only_shared_managed_and_external_locators_are_cacheable() {
        assert!(is_cacheable(&shared("k")));
        assert!(is_cacheable(&external()));
        assert!(!is_cacheable(&user(1, "k")));
        assert!(!is_cacheable(&SecretLocator::File {
            name: "n".into(),
            key: "k".into()
        }));
    }

    #[tokio::test(start_paused = true)]
    async fn a_shared_value_is_served_from_cache_until_the_ttl_then_refetched() {
        let loc = shared("k");
        let c = seeded(&loc, "v1", 60);
        assert_eq!(c.get(&loc).await.unwrap().value.as_str(), "v1");
        tokio::time::advance(Duration::from_secs(59)).await;
        assert_eq!(c.get(&loc).await.unwrap().value.as_str(), "v1");
        assert_eq!(gets(&c), 1, "within the TTL the backend is read once");
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(c.get(&loc).await.unwrap().value.as_str(), "v1");
        assert_eq!(gets(&c), 2, "past the TTL the backend is read again");
    }

    #[tokio::test(start_paused = true)]
    async fn an_external_value_is_cached_too() {
        let loc = external();
        let c = seeded(&loc, "v1", 60);
        c.get(&loc).await.unwrap();
        c.get(&loc).await.unwrap();
        assert_eq!(gets(&c), 1);
    }

    /// P4 (supporting): a per-user value is read from the backend on EVERY request, so a value stored for one user can
    /// never be served for another, and a rotation is visible at once.
    #[tokio::test]
    async fn p4_cache_never_caches_per_user_secrets() {
        let fake = Fake::default();
        fake.data
            .lock()
            .unwrap()
            .insert(user(1, "svc"), secret("alice-key"));
        fake.data
            .lock()
            .unwrap()
            .insert(user(2, "svc"), secret("bob-key"));
        let c = CachedSecretStore::new(fake, Duration::from_secs(60));
        for _ in 0..2 {
            assert_eq!(
                c.get(&user(1, "svc")).await.unwrap().value.as_str(),
                "alice-key"
            );
            assert_eq!(
                c.get(&user(2, "svc")).await.unwrap().value.as_str(),
                "bob-key"
            );
        }
        assert_eq!(gets(&c), 4, "every per-user read reaches the backend");
        // Positive control: the same four reads on a shared key hit the backend once.
        c.inner
            .data
            .lock()
            .unwrap()
            .insert(shared("svc"), secret("shared"));
        let before = gets(&c);
        for _ in 0..4 {
            c.get(&shared("svc")).await.unwrap();
        }
        assert_eq!(gets(&c) - before, 1);
    }

    #[tokio::test]
    async fn legacy_file_values_are_never_cached() {
        let loc = SecretLocator::File {
            name: "creds".into(),
            key: "token".into(),
        };
        let c = seeded(&loc, "v1", 60);
        c.get(&loc).await.unwrap();
        c.get(&loc).await.unwrap();
        assert_eq!(gets(&c), 2);
    }

    #[tokio::test]
    async fn a_zero_ttl_disables_caching() {
        let loc = shared("k");
        let c = seeded(&loc, "v1", 0);
        c.get(&loc).await.unwrap();
        c.get(&loc).await.unwrap();
        assert_eq!(gets(&c), 2);
    }

    #[tokio::test]
    async fn errors_are_not_cached() {
        let loc = shared("k");
        let c = seeded(&loc, "v1", 60);
        c.inner.unavailable.store(true, Ordering::SeqCst);
        assert!(matches!(
            c.get(&loc).await,
            Err(SecretError::Unavailable(_))
        ));
        assert!(matches!(
            c.get(&loc).await,
            Err(SecretError::Unavailable(_))
        ));
        assert_eq!(gets(&c), 2);
        c.inner.unavailable.store(false, Ordering::SeqCst);
        assert_eq!(
            c.get(&loc).await.unwrap().value.as_str(),
            "v1",
            "recovers as soon as the backend does"
        );
    }

    #[tokio::test]
    async fn not_found_is_not_cached() {
        let loc = shared("k");
        let c = CachedSecretStore::new(Fake::default(), Duration::from_secs(60));
        assert!(matches!(c.get(&loc).await, Err(SecretError::NotFound)));
        c.inner
            .data
            .lock()
            .unwrap()
            .insert(loc.clone(), secret("late"));
        assert_eq!(c.get(&loc).await.unwrap().value.as_str(), "late");
    }

    /// Fail closed: once an entry has expired it is never served, even if the backend is down.
    #[tokio::test(start_paused = true)]
    async fn an_expired_entry_is_not_served_when_the_backend_is_unavailable() {
        let loc = shared("k");
        let c = seeded(&loc, "v1", 60);
        c.get(&loc).await.unwrap();
        tokio::time::advance(Duration::from_secs(61)).await;
        c.inner.unavailable.store(true, Ordering::SeqCst);
        assert!(matches!(
            c.get(&loc).await,
            Err(SecretError::Unavailable(_))
        ));
    }

    #[tokio::test]
    async fn put_and_delete_invalidate_the_key() {
        let loc = shared("k");
        let c = seeded(&loc, "v1", 60);
        assert_eq!(c.get(&loc).await.unwrap().value.as_str(), "v1");
        assert_eq!(c.put(&loc, &secret("v2")).await.unwrap(), 2);
        assert_eq!(
            c.get(&loc).await.unwrap().value.as_str(),
            "v2",
            "a put is visible immediately"
        );
        c.delete(&loc).await.unwrap();
        assert!(
            matches!(c.get(&loc).await, Err(SecretError::NotFound)),
            "a delete is visible immediately"
        );
    }

    #[tokio::test]
    async fn a_put_that_lands_during_an_in_flight_get_does_not_leave_the_old_value_cached() {
        let loc = shared("k");
        let c = Arc::new(seeded(&loc, "old", 60));
        let gate = Arc::new(Notify::new());
        *c.inner.gate.lock().unwrap() = Some(gate.clone());
        let reader = {
            let (c, l) = (c.clone(), loc.clone());
            tokio::spawn(async move { c.get(&l).await })
        };
        c.inner.entered.notified().await; // the reader is inside the backend call, holding "old"
        c.put(&loc, &secret("new")).await.unwrap();
        gate.notify_one();
        assert_eq!(
            reader.await.unwrap().unwrap().value.as_str(),
            "old",
            "that read began before the write"
        );
        assert_eq!(
            c.get(&loc).await.unwrap().value.as_str(),
            "new",
            "the in-flight read must not have cached the pre-write value"
        );
    }

    #[tokio::test]
    async fn keys_do_not_collide_across_owners_or_kinds() {
        let fake = Fake::default();
        fake.data
            .lock()
            .unwrap()
            .insert(shared("k"), secret("shared-k"));
        fake.data
            .lock()
            .unwrap()
            .insert(external(), secret("external-k"));
        let c = CachedSecretStore::new(fake, Duration::from_secs(60));
        for _ in 0..2 {
            assert_eq!(
                c.get(&shared("k")).await.unwrap().value.as_str(),
                "shared-k"
            );
            assert_eq!(
                c.get(&external()).await.unwrap().value.as_str(),
                "external-k"
            );
        }
    }
}
