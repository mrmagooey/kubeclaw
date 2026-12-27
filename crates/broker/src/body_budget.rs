//! The broker's request-body budget: a global pool of memory, counted in KiB, that every buffered request body
//! reserves from before its first byte is read, and a per-identity share so one caller cannot take the whole pool.
//!
//! The budget is per process (the broker is a single replica). A reservation is a drop guard: it returns its global
//! units and its identity's units on every path, including an early return, a panic and a dropped connection.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::Limits;

/// Who a reservation is charged to.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum TokenKey {
    /// A request that carries an identity: its workload and principal.
    Identity { workload: String, principal: String },
    /// A request with no identity: the catalog entry and the TCP peer address of the connection.
    Entry { entry: String, peer: IpAddr },
}

impl TokenKey {
    /// The key of a decided request: its actor when it has one, else its entry and the connection's peer address.
    #[allow(dead_code)] // consumed by the proxy handler
    pub(crate) fn of(allow: &crate::decision::Allow, peer: IpAddr) -> TokenKey {
        match &allow.actor {
            Some(a) => TokenKey::Identity {
                workload: a.workload.clone(),
                principal: a.principal.clone(),
            },
            None => TokenKey::Entry {
                entry: allow.entry_id.clone(),
                peer,
            },
        }
    }
}

/// Why a reservation was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The identity already holds its whole share.
    Token,
    /// The global pool is exhausted.
    Global,
}

impl Refusal {
    /// The `reason` label of `kubeclaw_broker_body_budget_refused_total`.
    pub fn label(self) -> &'static str {
        match self {
            Refusal::Token => "token",
            Refusal::Global => "global",
        }
    }
}

struct Inner {
    global: Arc<Semaphore>,
    held: Mutex<HashMap<TokenKey, u32>>,
    share_kib: u32,
}

impl Inner {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<TokenKey, u32>> {
        self.held.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn give_back(&self, key: &TokenKey, kib: u32) {
        let mut map = self.lock();
        if let Some(held) = map.get_mut(key) {
            *held = held.saturating_sub(kib);
            if *held == 0 {
                map.remove(key);
            }
        }
    }
}

/// The pool. Cloning shares it.
#[derive(Clone)]
pub struct BodyBudget {
    inner: Arc<Inner>,
}

impl BodyBudget {
    pub fn new(limits: &Limits) -> Self {
        BodyBudget {
            inner: Arc::new(Inner {
                global: Arc::new(Semaphore::new(limits.budget_kib as usize)),
                held: Mutex::new(HashMap::new()),
                share_kib: limits.share_kib,
            }),
        }
    }

    /// Reserves `kib` for `key`: the identity's share first, then the global pool; a failure of the second undoes
    /// the first. Never waits.
    pub fn reserve(&self, key: TokenKey, kib: u32) -> Result<BodyReservation, Refusal> {
        {
            let mut map = self.inner.lock();
            let held = map.get(&key).copied().unwrap_or(0);
            if u64::from(held) + u64::from(kib) > u64::from(self.inner.share_kib) {
                return Err(Refusal::Token);
            }
            *map.entry(key.clone()).or_insert(0) += kib;
        }
        match self.inner.global.clone().try_acquire_many_owned(kib) {
            Ok(permit) => Ok(BodyReservation {
                inner: self.inner.clone(),
                key,
                kib,
                permit: Some(permit),
            }),
            Err(_) => {
                self.inner.give_back(&key, kib);
                Err(Refusal::Global)
            }
        }
    }

    /// Identities that hold something now.
    pub fn keys_in_flight(&self) -> usize {
        self.inner.lock().len()
    }

    /// Global units not reserved now.
    pub fn available_kib(&self) -> usize {
        self.inner.global.available_permits()
    }
}

/// A held reservation. Dropping it returns the global units and the identity's units.
pub struct BodyReservation {
    inner: Arc<Inner>,
    key: TokenKey,
    kib: u32,
    permit: Option<OwnedSemaphorePermit>,
}

impl BodyReservation {
    /// The explicit early drop.
    pub fn release(self) {}
}

impl Drop for BodyReservation {
    fn drop(&mut self) {
        self.permit.take();
        self.inner.give_back(&self.key, self.kib);
    }
}

/// The units to reserve for a body: the declared length rounded up to whole KiB, at least 1; a chunked or unknown
/// length reserves `limits.chunked_reserve_kib`.
pub fn reserve_kib(declared: Option<u64>, limits: &Limits) -> u32 {
    match declared {
        None => limits.chunked_reserve_kib,
        Some(n) => u32::try_from(n.div_ceil(1024).max(1)).unwrap_or(u32::MAX),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(budget: u32, share: u32) -> Limits {
        Limits {
            budget_kib: budget,
            share_kib: share,
            ..Limits::default()
        }
    }

    fn ident(w: &str) -> TokenKey {
        TokenKey::Identity {
            workload: w.into(),
            principal: "p".into(),
        }
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn acquire_release_and_exhaustion() {
        let b = BodyBudget::new(&limits(100, 100));
        let first = b.reserve(ident("a"), 60).unwrap();
        assert_eq!(b.reserve(ident("b"), 60).err(), Some(Refusal::Global));
        drop(first);
        assert!(b.reserve(ident("b"), 60).is_ok());
    }

    #[test]
    fn one_identity_cannot_take_more_than_its_share_while_another_is_served() {
        let b = BodyBudget::new(&limits(1000, 100));
        let _a = b.reserve(ident("a"), 100).unwrap();
        assert_eq!(b.reserve(ident("a"), 1).err(), Some(Refusal::Token));
        let _b = b.reserve(ident("b"), 100).unwrap();
        assert_eq!(b.available_kib(), 800);
    }

    #[test]
    fn a_global_failure_returns_the_identitys_units() {
        let b = BodyBudget::new(&limits(100, 115));
        let _a1 = b.reserve(ident("a"), 90).unwrap();
        let others = b.reserve(ident("o"), 10).unwrap();
        // Global is full; A's refusal must not leave its 20 counted.
        assert_eq!(b.reserve(ident("a"), 20).err(), Some(Refusal::Global));
        drop(others);
        // A holds 90; had the 20 leaked, 10 more would break its share of 115.
        assert!(b.reserve(ident("a"), 10).is_ok());
    }

    #[test]
    fn a_tokenless_entry_is_keyed_by_entry_and_peer() {
        let b = BodyBudget::new(&limits(1000, 100));
        let k = |e: &str, p: &str| TokenKey::Entry {
            entry: e.into(),
            peer: ip(p),
        };
        let _first = b.reserve(k("e1", "10.0.0.1"), 100).unwrap();
        assert_eq!(
            b.reserve(k("e1", "10.0.0.1"), 1).err(),
            Some(Refusal::Token)
        );
        assert!(b.reserve(k("e1", "10.0.0.2"), 100).is_ok());
        assert!(b.reserve(k("e2", "10.0.0.1"), 100).is_ok());
        let same_text = TokenKey::Identity {
            workload: "e1".into(),
            principal: "10.0.0.1".into(),
        };
        assert!(b.reserve(same_text, 100).is_ok());
    }

    #[test]
    fn of_keys_by_actor_or_by_entry_and_peer() {
        let mut allow = crate::decision::sample_allow();
        allow.actor = Some(crate::egress_report::Actor {
            principal: "p".into(),
            workload: "w".into(),
            ..Default::default()
        });
        assert_eq!(TokenKey::of(&allow, ip("10.0.0.9")), ident("w"));
        allow.actor = None;
        assert_eq!(
            TokenKey::of(&allow, ip("10.0.0.9")),
            TokenKey::Entry {
                entry: "e".into(),
                peer: ip("10.0.0.9")
            }
        );
    }

    #[tokio::test]
    async fn the_guard_releases_on_drop_on_every_path() {
        let b = BodyBudget::new(&limits(100, 100));
        b.reserve(ident("a"), 40).unwrap().release();
        assert_eq!(b.available_kib(), 100);
        drop(b.reserve(ident("a"), 40).unwrap());
        assert_eq!(b.available_kib(), 100);
        let held = b.reserve(ident("a"), 40).unwrap();
        let task = tokio::spawn(async move {
            let _held = held;
            panic!("boom");
        });
        assert!(task.await.unwrap_err().is_panic());
        assert_eq!(b.available_kib(), 100);
        assert_eq!(b.keys_in_flight(), 0);
    }

    #[test]
    fn the_token_map_is_empty_when_nothing_is_in_flight() {
        let b = BodyBudget::new(&limits(100, 50));
        let r1 = b.reserve(ident("a"), 10).unwrap();
        let r2 = b.reserve(ident("b"), 10).unwrap();
        assert_eq!(b.keys_in_flight(), 2);
        drop(r1);
        drop(r2);
        assert_eq!(b.keys_in_flight(), 0);
        let _ = b.reserve(ident("a"), 60).err();
        assert_eq!(b.keys_in_flight(), 0);
    }

    #[test]
    fn reserve_kib_rounds_up_and_chunked_reserves_the_cap() {
        let l = Limits::default();
        assert_eq!(reserve_kib(Some(0), &l), 1);
        assert_eq!(reserve_kib(Some(1), &l), 1);
        assert_eq!(reserve_kib(Some(1024), &l), 1);
        assert_eq!(reserve_kib(Some(1025), &l), 2);
        assert_eq!(reserve_kib(None, &l), 8192);
        // A length that does not fit saturates and is then refused by the share, never overflowing the counters.
        let huge = reserve_kib(Some(u64::MAX), &l);
        assert_eq!(huge, u32::MAX);
        let b = BodyBudget::new(&l);
        assert_eq!(b.reserve(ident("a"), huge).err(), Some(Refusal::Token));
        assert_eq!(b.keys_in_flight(), 0);
    }

    #[test]
    fn concurrent_reserve_and_drop_lose_no_units() {
        const BUDGET: u32 = 64;
        const SHARE: u32 = 24;
        let b = BodyBudget::new(&limits(BUDGET, SHARE));
        let keys: Vec<TokenKey> = (0..3).map(|i| ident(&format!("k{i}"))).collect();
        let handles: Vec<_> = (0..8u64)
            .map(|t| {
                let (b, keys) = (b.clone(), keys.clone());
                std::thread::spawn(move || {
                    let mut x =
                        0x9E37_79B9_7F4A_7C15u64 ^ (t + 1).wrapping_mul(0xD1B5_4A32_D192_ED03);
                    let mut next = move || {
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        x
                    };
                    let mut held = Vec::new();
                    for _ in 0..4000 {
                        let key = keys[(next() % 3) as usize].clone();
                        let kib = (next() % 30 + 1) as u32;
                        if let Ok(r) = b.reserve(key.clone(), kib) {
                            held.push(r);
                        }
                        assert!(b.available_kib() <= BUDGET as usize);
                        for k in &keys {
                            let h = b.inner.lock().get(k).copied().unwrap_or(0);
                            assert!(h <= SHARE, "{k:?} holds {h}");
                        }
                        if held.len() > 3 || next() % 2 == 0 {
                            let i = (next() as usize) % held.len().max(1);
                            if i < held.len() {
                                held.swap_remove(i);
                            }
                        }
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(b.available_kib(), BUDGET as usize);
        assert_eq!(b.keys_in_flight(), 0);
    }

    #[test]
    fn defaults_are_the_documented_numbers() {
        let l = Limits::default();
        assert_eq!(l.budget_kib, 196_608);
        assert_eq!(l.share_kib, 32_768);
        assert_eq!(l.chunked_reserve_kib, 8_192);
        assert_eq!(l.body_max_bytes, 8 * 1024 * 1024);
        assert_eq!(l.body_max_bytes, crate::proxy::PROXY_MAX_BODY_BYTES);
        assert_eq!(l.body_deadline, std::time::Duration::from_secs(60));
        assert_eq!(l.rate_floor_bytes_per_s, 65_536);
        assert_eq!(l.rate_floor_after, std::time::Duration::from_secs(5));
        assert_eq!(l.header_timeout, std::time::Duration::from_secs(10));
        assert_eq!(l.idle_timeout, std::time::Duration::from_secs(60));
        assert_eq!(l.conn_cap, 4096);
    }
}
