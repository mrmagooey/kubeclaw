//! Slot wire form and the slot book (N3, spec 5.6).
//!
//! Every Allow that took a concurrency slot carries a `SlotInfo`, base64url of JSON, in ext_authz dynamic
//! metadata. The access-log stream reports it back, so the book can refresh it, release it at close and, after a
//! broker-only restart, re-adopt it. Slots are keyed by a decision-minted random id, never the client's request id.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::{Deserialize, Serialize};

use crate::connect::{TunnelConcurrency, TunnelPermit};
use crate::decision::{CapKind, CapSlot, Route};
use crate::metrics::TunnelGauge;

/// Largest encoded value `encode` produces and `decode` accepts.
pub const MAX_SLOT_BYTES: usize = 1024;

/// Why a slot value was refused. Never carries the value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SlotError {
    #[error("slot value too long")]
    TooLong,
    #[error("slot value is not base64url")]
    Base64,
    #[error("slot value is not valid json")]
    Json,
    #[error("slot id is malformed")]
    BadId,
    #[error("unknown slot route")]
    UnknownRoute,
    #[error("unknown slot kind")]
    UnknownKind,
    #[error("slot key does not match its kind")]
    KeyShape,
}

/// How many released ids `SlotBook` remembers so that a late access-log entry cannot resurrect them.
pub const RECENT_RELEASED: usize = 4096;

/// What the Rust handlers print in their audit lines besides who and which entry, carried so the access-log
/// consumer can print the same lines. All of it is operator or decision data, never request path, query or header.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SlotAudit {
    /// `AuditCtx::dest`: the dialled address, or the host of a public request.
    pub dest: String,
    /// `AuditCtx::kind`: `static`, `tunnel`, `ws`, `dynamic`, `public:<port>`, or `public` / `tcp` for CONNECT.
    pub kind: String,
    /// The requested `host:port` of a public or tcp CONNECT (the audit line's `host=`); empty otherwise.
    pub authority: String,
    /// The token's `pri` claim of a dynamic request.
    pub pri: Option<String>,
    /// The owner of a dynamic service.
    pub owner: Option<String>,
}

/// What the access-log consumer needs to know about one Allow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotInfo {
    pub id: [u8; 16],
    pub entry: String,
    pub kind: Option<CapKind>,
    pub key: String,
    pub route: Route,
    pub principal: String,
    pub workload: String,
    pub turn: Option<String>,
    /// The task scope root of a scoped token, empty when unscoped: it labels the audit lines of the stream.
    pub scope_root: String,
    pub audit: SlotAudit,
}

#[derive(Serialize, Deserialize)]
struct Wire {
    id: String,
    entry: String,
    kind: Option<String>,
    key: String,
    route: String,
    principal: String,
    workload: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    turn: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    scope_root: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    dest: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    akind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    hp: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner: Option<String>,
}

fn route_word(r: Route) -> &'static str {
    match r {
        Route::Static => "static",
        Route::Public => "public",
        Route::Dynamic => "dynamic",
        Route::Tunnel => "tunnel",
        Route::PublicConnect => "public_connect",
        Route::WebSocket => "websocket",
    }
}

fn route_from(s: &str) -> Option<Route> {
    Some(match s {
        "static" => Route::Static,
        "public" => Route::Public,
        "dynamic" => Route::Dynamic,
        "tunnel" => Route::Tunnel,
        "public_connect" => Route::PublicConnect,
        "websocket" => Route::WebSocket,
        _ => return None,
    })
}

fn kind_word(k: CapKind) -> &'static str {
    match k {
        CapKind::Tunnel => "tunnel",
        CapKind::WebSocket => "websocket",
        CapKind::PublicConnect => "public_connect",
    }
}

fn kind_from(s: &str) -> Option<CapKind> {
    Some(match s {
        "tunnel" => CapKind::Tunnel,
        "websocket" => CapKind::WebSocket,
        "public_connect" => CapKind::PublicConnect,
        _ => return None,
    })
}

/// The key shape each kind's counter uses: the entry id, or `<entry>\n<principal>` for public CONNECT.
fn key_matches(kind: CapKind, entry: &str, principal: &str, key: &str) -> bool {
    match kind {
        CapKind::Tunnel | CapKind::WebSocket => key == entry,
        CapKind::PublicConnect => {
            key.len() == entry.len() + 1 + principal.len()
                && key.starts_with(entry)
                && key[entry.len()..].strip_prefix('\n') == Some(principal)
        }
    }
}

impl SlotInfo {
    /// A fresh random slot id.
    pub fn mint_id() -> [u8; 16] {
        rand::random()
    }

    /// Whether this slot counts in `kubeclaw_broker_tunnels_active`: the Rust plane's gauge counts CONNECT tunnels
    /// (plain and public), not WebSockets.
    fn counts_in_gauge(&self) -> bool {
        matches!(self.route, Route::Tunnel | Route::PublicConnect)
    }

    fn wire(&self, with_turn: bool, with_workload: bool, with_audit: bool) -> Wire {
        let a = &self.audit;
        let keep = |on: bool, s: &str| if on { s.to_string() } else { String::new() };
        Wire {
            id: URL_SAFE_NO_PAD.encode(self.id),
            entry: self.entry.clone(),
            kind: self.kind.map(|k| kind_word(k).to_string()),
            key: self.key.clone(),
            route: route_word(self.route).to_string(),
            principal: self.principal.clone(),
            workload: if with_workload {
                self.workload.clone()
            } else {
                String::new()
            },
            turn: if with_turn { self.turn.clone() } else { None },
            // Never dropped by the size reductions: it is what ties the stream's audit lines to the engagement.
            scope_root: self.scope_root.clone(),
            dest: keep(with_audit, &a.dest),
            akind: keep(with_audit, &a.kind),
            hp: keep(with_audit, &a.authority),
            pri: a.pri.clone().filter(|_| with_audit),
            owner: a.owner.clone().filter(|_| with_audit),
        }
    }

    /// Base64url (no padding) of JSON: ASCII, at most `MAX_SLOT_BYTES`, no secret. When the full form would be
    /// longer, the turn, then the workload, then the audit facts are dropped (they only label audit lines).
    pub fn encode(&self) -> String {
        self.try_encode().unwrap_or_default()
    }

    /// `encode`, or `None` when even the reduced form overflows (an absurd entry id): the caller must refuse the
    /// request, because a slot Envoy cannot carry would silently turn the cap accounting and audit off.
    pub fn try_encode(&self) -> Option<String> {
        for (turn, workload, audit) in [
            (true, true, true),
            (false, true, true),
            (false, false, true),
            (false, false, false),
        ] {
            let json = serde_json::to_vec(&self.wire(turn, workload, audit)).unwrap_or_default();
            let text = URL_SAFE_NO_PAD.encode(json);
            if text.len() <= MAX_SLOT_BYTES {
                return Some(text);
            }
        }
        None
    }

    pub fn decode(value: &str) -> Result<SlotInfo, SlotError> {
        if value.len() > MAX_SLOT_BYTES {
            return Err(SlotError::TooLong);
        }
        let raw = URL_SAFE_NO_PAD
            .decode(value)
            .map_err(|_| SlotError::Base64)?;
        let w: Wire = serde_json::from_slice(&raw).map_err(|_| SlotError::Json)?;
        let id_bytes = URL_SAFE_NO_PAD
            .decode(&w.id)
            .map_err(|_| SlotError::BadId)?;
        let id: [u8; 16] = id_bytes.try_into().map_err(|_| SlotError::BadId)?;
        let route = route_from(&w.route).ok_or(SlotError::UnknownRoute)?;
        let kind = match w.kind.as_deref() {
            None => None,
            Some(k) => Some(kind_from(k).ok_or(SlotError::UnknownKind)?),
        };
        if let Some(kind) = kind {
            let route_ok = matches!(
                (kind, route),
                (CapKind::Tunnel, Route::Tunnel)
                    | (CapKind::WebSocket, Route::WebSocket)
                    | (CapKind::PublicConnect, Route::PublicConnect)
            );
            if !route_ok || !key_matches(kind, &w.entry, &w.principal, &w.key) {
                return Err(SlotError::KeyShape);
            }
        }
        Ok(SlotInfo {
            id,
            entry: w.entry,
            kind,
            key: w.key,
            route,
            principal: w.principal,
            workload: w.workload,
            turn: w.turn,
            scope_root: w.scope_root,
            audit: SlotAudit {
                dest: w.dest,
                kind: w.akind,
                authority: w.hp,
                pri: w.pri,
                owner: w.owner,
            },
        })
    }
}

struct Slot {
    opened: Instant,
    last_seen: Instant,
    stream: Option<u64>,
    // Held only for their Drop.
    _permit: TunnelPermit,
    _gauge: Option<TunnelGauge>,
}

/// Per-slot permits with expiry. One lock, no await inside it.
pub struct SlotBook {
    clock: Box<dyn Fn() -> Instant + Send + Sync>,
    ttl: Duration,
    state: Mutex<BookState>,
}

#[derive(Default)]
struct BookState {
    slots: HashMap<[u8; 16], Slot>,
    /// Ids freed in this process (closed, expired or stream-released), newest last, bounded by `RECENT_RELEASED`.
    recent: VecDeque<[u8; 16]>,
    recent_set: HashSet<[u8; 16]>,
}

impl BookState {
    fn remember(&mut self, id: [u8; 16]) {
        if self.recent_set.insert(id) {
            self.recent.push_back(id);
            while self.recent.len() > RECENT_RELEASED {
                if let Some(old) = self.recent.pop_front() {
                    self.recent_set.remove(&old);
                }
            }
        }
    }

    /// Removes `ids` and remembers them as released.
    fn free(&mut self, ids: &[[u8; 16]]) -> Vec<Slot> {
        let freed: Vec<Slot> = ids.iter().filter_map(|id| self.slots.remove(id)).collect();
        for id in ids {
            self.remember(*id);
        }
        freed
    }
}

impl SlotBook {
    /// Production `ttl` is three access-log flush intervals (3 x 2 s).
    pub fn new(clock: impl Fn() -> Instant + Send + Sync + 'static, ttl: Duration) -> Self {
        SlotBook {
            clock: Box::new(clock),
            ttl,
            state: Mutex::new(BookState::default()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BookState> {
        self.state.lock().unwrap()
    }

    /// Holds the decision's permit until release, expiry or stream end. `None` (a route without a cap) is a no-op.
    pub fn take(&self, info: &SlotInfo, slot: Option<CapSlot>) {
        let Some(slot) = slot else { return };
        let gauge = info.counts_in_gauge().then(TunnelGauge::open);
        let now = (self.clock)();
        let entry = Slot {
            opened: now,
            last_seen: now,
            stream: None,
            _permit: slot.permit,
            _gauge: gauge,
        };
        let old = self.lock().slots.insert(info.id, entry);
        drop(old);
    }

    /// An access-log entry for slot `id` on `stream`: extends its life and binds it to the stream. False when the
    /// slot is unknown (never taken, expired or released).
    pub fn refresh(&self, id: &[u8; 16], stream: u64) -> bool {
        let now = (self.clock)();
        match self.lock().slots.get_mut(id) {
            Some(s) => {
                s.last_seen = now;
                s.stream = Some(stream);
                true
            }
            None => false,
        }
    }

    /// The stream closed (final log entry): frees the slot. True when it was held.
    pub fn release(&self, id: &[u8; 16]) -> bool {
        self.close(id).is_some()
    }

    /// Like `release`, and says how long the slot was open. `None` when it was not held. The id is remembered as
    /// released either way, so a late entry cannot re-adopt it.
    pub fn close(&self, id: &[u8; 16]) -> Option<Duration> {
        let now = (self.clock)();
        let old = self.lock().free(&[*id]).pop();
        old.map(|s| now.saturating_duration_since(s.opened))
    }

    /// Whether `id` is held now.
    pub fn holds(&self, id: &[u8; 16]) -> bool {
        self.lock().slots.contains_key(id)
    }

    /// The log stream broke: frees every slot last reported on `stream`. The ids are NOT remembered as released,
    /// so a live Envoy that re-reports its still-open tunnels on a new stream gets them re-adopted.
    pub fn release_stream(&self, stream: u64) -> usize {
        let freed: Vec<Slot> = {
            let mut st = self.lock();
            let ids: Vec<[u8; 16]> = st
                .slots
                .iter()
                .filter(|(_, s)| s.stream == Some(stream))
                .map(|(id, _)| *id)
                .collect();
            // Not remembered: Envoy may be alive and re-report these tunnels on its next stream.
            ids.iter().filter_map(|id| st.slots.remove(id)).collect()
        };
        freed.len()
    }

    /// Re-adoption after a broker-only restart: an entry for an unknown slot rebuilds its count (no cap check, so
    /// the count may exceed the cap) and binds it to `stream`. A known id is only refreshed. True when newly
    /// adopted. A slot without a cap kind is not adopted. The access-log consumer gates this call (`als.rs`).
    pub fn adopt(
        &self,
        info: &SlotInfo,
        concurrency: &Arc<TunnelConcurrency>,
        stream: u64,
    ) -> bool {
        self.adopt_bounded(info, concurrency, stream, usize::MAX, usize::MAX)
    }

    /// `adopt` with two bounds checked under the book's lock: at most `max_total` slots in the book, and at most
    /// `key_cap` permits already held for the slot's key. An id released in this process is never adopted.
    pub fn adopt_bounded(
        &self,
        info: &SlotInfo,
        concurrency: &Arc<TunnelConcurrency>,
        stream: u64,
        max_total: usize,
        key_cap: usize,
    ) -> bool {
        if info.kind.is_none() {
            return false;
        }
        let now = (self.clock)();
        let mut st = self.lock();
        if let Some(s) = st.slots.get_mut(&info.id) {
            s.last_seen = now;
            s.stream = Some(stream);
            return false;
        }
        if st.recent_set.contains(&info.id)
            || st.slots.len() >= max_total
            || concurrency.held(&info.key) >= key_cap
        {
            return false;
        }
        st.slots.insert(
            info.id,
            Slot {
                opened: now,
                last_seen: now,
                stream: Some(stream),
                _permit: TunnelConcurrency::adopt(concurrency, &info.key),
                _gauge: info.counts_in_gauge().then(TunnelGauge::open),
            },
        );
        true
    }

    /// Frees every slot not refreshed for `ttl`. Returns how many.
    pub fn expire(&self) -> usize {
        let now = (self.clock)();
        let dead: Vec<Slot> = {
            let mut st = self.lock();
            let ids: Vec<[u8; 16]> = st
                .slots
                .iter()
                .filter(|(_, s)| now.saturating_duration_since(s.last_seen) >= self.ttl)
                .map(|(id, _)| *id)
                .collect();
            st.free(&ids)
        };
        dead.len()
    }

    pub fn open_count(&self) -> usize {
        self.lock().slots.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Clock = Arc<Mutex<Instant>>;

    fn book(ttl_secs: u64) -> (SlotBook, Clock) {
        let now: Clock = Arc::new(Mutex::new(Instant::now()));
        let c = now.clone();
        (
            SlotBook::new(move || *c.lock().unwrap(), Duration::from_secs(ttl_secs)),
            now,
        )
    }

    fn advance(c: &Clock, secs: u64) {
        let mut g = c.lock().unwrap();
        *g += Duration::from_secs(secs);
    }

    fn info(kind: Option<CapKind>, route: Route, n: u8) -> SlotInfo {
        let (entry, principal) = ("ent-1".to_string(), "alice".to_string());
        let key = match kind {
            Some(CapKind::PublicConnect) => format!("{entry}\n{principal}"),
            _ => entry.clone(),
        };
        SlotInfo {
            id: [n; 16],
            entry,
            kind,
            key,
            route,
            principal,
            workload: "wl".into(),
            turn: Some("turn-1".into()),
            scope_root: String::new(),
            audit: SlotAudit {
                dest: "10.1.2.3:5432".into(),
                kind: "tunnel".into(),
                authority: String::new(),
                pri: Some("pri-1".into()),
                owner: None,
            },
        }
    }

    fn tunnel(n: u8) -> SlotInfo {
        info(Some(CapKind::Tunnel), Route::Tunnel, n)
    }

    fn slot_for(i: &SlotInfo, c: &Arc<TunnelConcurrency>, cap: usize) -> CapSlot {
        CapSlot {
            kind: i.kind.unwrap(),
            key: i.key.clone(),
            permit: TunnelConcurrency::try_acquire_capped(c, &i.key, cap).unwrap(),
        }
    }

    fn b64(v: &serde_json::Value) -> String {
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(v).unwrap())
    }

    #[test]
    fn round_trips_every_route_and_kind() {
        let cases = [
            info(None, Route::Static, 1),
            info(None, Route::Public, 2),
            info(None, Route::Dynamic, 3),
            info(Some(CapKind::Tunnel), Route::Tunnel, 4),
            info(Some(CapKind::WebSocket), Route::WebSocket, 5),
            info(Some(CapKind::PublicConnect), Route::PublicConnect, 6),
        ];
        for c in cases {
            let text = c.encode();
            assert!(text.len() <= MAX_SLOT_BYTES && text.is_ascii());
            assert_eq!(SlotInfo::decode(&text).unwrap(), c);
        }
        let no_turn = SlotInfo {
            turn: None,
            ..tunnel(7)
        };
        assert_eq!(SlotInfo::decode(&no_turn.encode()).unwrap(), no_turn);
    }

    #[test]
    fn oversized_info_sheds_labels_but_stays_within_the_limit() {
        let big = SlotInfo {
            turn: Some("t".repeat(600)),
            workload: "w".repeat(600),
            ..tunnel(8)
        };
        let text = big.encode();
        assert!(!text.is_empty() && text.len() <= MAX_SLOT_BYTES);
        let back = SlotInfo::decode(&text).unwrap();
        assert_eq!((back.id, back.turn), (big.id, None));
    }

    #[test]
    fn decode_rejects_forged_values_without_panicking() {
        let good = serde_json::json!({
            "id": URL_SAFE_NO_PAD.encode([1u8; 16]), "entry": "e", "kind": "websocket",
            "key": "e", "route": "websocket", "principal": "p", "workload": "w"
        });
        assert!(SlotInfo::decode(&b64(&good)).is_ok());
        let with = |k: &str, v: serde_json::Value| {
            let mut g = good.clone();
            g[k] = v;
            b64(&g)
        };
        let forged = [
            URL_SAFE_NO_PAD.encode([0xffu8, 0, 1, 2, 3, 250, 99]),
            "A".repeat(2048),
            b64(&good)[..b64(&good).len() - 3].to_string(),
            with("route", "public_connect".into()),
            with("key", "e\np".into()),
            with("kind", "bogus".into()),
            with("route", "bogus".into()),
            with("id", "AAAA".into()),
            "!!!".into(),
            String::new(),
        ];
        for f in forged {
            assert!(SlotInfo::decode(&f).is_err(), "accepted a forged value");
        }
        // A public-connect kind needs the entry+principal key.
        let mut pc = good.clone();
        pc["kind"] = "public_connect".into();
        pc["route"] = "public_connect".into();
        assert_eq!(SlotInfo::decode(&b64(&pc)), Err(SlotError::KeyShape));
        pc["key"] = "e\np".into();
        assert!(SlotInfo::decode(&b64(&pc)).is_ok());
    }

    #[test]
    fn take_then_release_frees_the_cap() {
        let (b, _) = book(6);
        let c = Arc::new(TunnelConcurrency::default());
        let i = tunnel(1);
        b.take(&i, Some(slot_for(&i, &c, 1)));
        assert_eq!(b.open_count(), 1);
        assert!(TunnelConcurrency::try_acquire_capped(&c, &i.key, 1).is_none());
        assert!(b.release(&i.id));
        assert!(!b.release(&i.id));
        assert_eq!(c.tracked_keys(), 0);
        assert!(TunnelConcurrency::try_acquire_capped(&c, &i.key, 1).is_some());
    }

    #[test]
    fn a_slot_envoy_never_logs_expires_and_refresh_extends() {
        let (b, clock) = book(6);
        let c = Arc::new(TunnelConcurrency::default());
        let (lost, live) = (tunnel(1), tunnel(2));
        b.take(&lost, Some(slot_for(&lost, &c, 4)));
        b.take(&live, Some(slot_for(&live, &c, 4)));
        advance(&clock, 5);
        assert!(b.refresh(&live.id, 9));
        assert!(!b.refresh(&[0xee; 16], 9));
        assert_eq!(b.expire(), 0);
        advance(&clock, 1);
        assert_eq!(b.expire(), 1);
        assert_eq!(b.open_count(), 1);
        advance(&clock, 4);
        assert_eq!(b.expire(), 0, "refreshed at 5 s lives to 11 s");
        advance(&clock, 1);
        assert_eq!(b.expire(), 1);
        assert_eq!(c.tracked_keys(), 0);
    }

    #[test]
    fn release_stream_frees_only_that_streams_slots() {
        let (b, _) = book(6);
        let c = Arc::new(TunnelConcurrency::default());
        let all: Vec<SlotInfo> = (1..=3).map(tunnel).collect();
        for i in &all {
            b.take(i, Some(slot_for(i, &c, 4)));
        }
        b.refresh(&all[0].id, 1);
        b.refresh(&all[1].id, 1);
        b.refresh(&all[2].id, 2);
        assert_eq!(b.release_stream(1), 2);
        assert_eq!(b.open_count(), 1);
        assert_eq!(b.release_stream(1), 0);
        assert!(b.release(&all[2].id));
    }

    #[test]
    fn adopt_rebuilds_counts_past_the_cap_and_counts_an_id_once() {
        let (b, _) = book(6);
        let c = Arc::new(TunnelConcurrency::default());
        let held = tunnel(1);
        b.take(&held, Some(slot_for(&held, &c, 1)));
        let stranger = tunnel(2);
        assert!(b.adopt(&stranger, &c, 5));
        assert!(!b.adopt(&stranger, &c, 5), "same id counts once");
        assert_eq!(b.open_count(), 2);
        assert!(TunnelConcurrency::try_acquire_capped(&c, &stranger.key, 1).is_none());
        assert!(b.release(&stranger.id));
        assert!(b.release(&held.id));
        assert_eq!(c.tracked_keys(), 0);
        assert!(!b.adopt(&info(None, Route::Static, 3), &c, 5));
    }

    #[test]
    fn a_stream_released_slot_is_readopted_when_reported_again() {
        let (b, _) = book(6);
        let c = Arc::new(TunnelConcurrency::default());
        let all: Vec<SlotInfo> = (1..=8).map(tunnel).collect();
        for i in &all {
            b.take(i, Some(slot_for(i, &c, 8)));
            b.refresh(&i.id, 1);
        }
        assert_eq!(b.release_stream(1), 8);
        for i in &all {
            assert!(
                b.adopt_bounded(i, &c, 2, 4096, 8),
                "re-adopted on the new stream"
            );
        }
        assert_eq!(b.open_count(), 8);
        assert!(!b.adopt_bounded(&tunnel(9), &c, 2, 4096, 8), "9th refused");
    }

    #[test]
    fn adopted_slot_is_bound_to_its_stream_and_expires() {
        let (b, clock) = book(6);
        let c = Arc::new(TunnelConcurrency::default());
        assert!(b.adopt(&tunnel(1), &c, 7));
        assert!(b.adopt(&tunnel(2), &c, 8));
        assert_eq!(b.release_stream(7), 1);
        advance(&clock, 6);
        assert_eq!(b.expire(), 1);
        assert_eq!(c.tracked_keys(), 0);
    }

    #[test]
    fn a_released_id_is_never_adopted_and_bounds_hold() {
        let (b, clock) = book(6);
        let c = Arc::new(TunnelConcurrency::default());
        let held = tunnel(1);
        b.take(&held, Some(slot_for(&held, &c, 4)));
        advance(&clock, 3);
        assert_eq!(b.close(&held.id), Some(Duration::from_secs(3)));
        assert_eq!(b.close(&held.id), None);
        assert!(!b.adopt(&held, &c, 1), "closed id is not resurrected");
        // Total and per-key bounds.
        assert!(b.adopt_bounded(&tunnel(2), &c, 1, 2, 8));
        assert!(!b.adopt_bounded(&tunnel(2), &c, 1, 2, 8), "already held");
        assert!(b.adopt_bounded(&tunnel(3), &c, 1, 2, 8));
        assert!(!b.adopt_bounded(&tunnel(4), &c, 1, 2, 8), "total reached");
        assert!(
            !b.adopt_bounded(&tunnel(5), &c, 1, 9, 2),
            "key already holds 2"
        );
        // The recently-released set is bounded.
        for n in 0..=255u8 {
            b.close(&[n; 16]);
        }
        assert!(b.lock().recent.len() <= RECENT_RELEASED);
    }
}
