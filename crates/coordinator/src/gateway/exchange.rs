//! The workload-identity token exchange (docs/specs/2026-10-07-v2-workload-identity.md §7-§10): a capability in its own
//! namespace trades a projected ServiceAccount token for a short-lived SERVICE-MODE gateway delegation. This module
//! holds the pure core (pre-check, review validation, mapping classification, the exp window), the in-memory state
//! (rate-limit buckets, positive-review cache, unverified-audit limiter) and, in `handler`, the route.
//!
//! The route sits OUTSIDE the delegation pipeline (`authenticate` / `admit_session` / `admit_target`): there is no
//! delegation token yet. The unverified JWT payload is used for exactly two things -- deciding that the apiserver is
//! worth asking, and keying the limiter -- never for an authorization decision (invariant 1).

use super::credentials::{effective_with_services, plan_with_services, success_reason, Effective};
use super::error::Reason;
use super::permits::Pool;
use super::tasks::ProbeLimiter;
use super::token_review::{ReviewOutcome, TokenReviewer};
use super::wire::{has_duplicate_top_level_key, read_capped_body_with};
use super::{internal, GatewayState};
use axum::body::Body;
use axum::extract::State;
use axum::http::{header::CACHE_CONTROL, HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::Engine as _;
use kubeclaw_broker::{CredentialId, DelegationClaims, DelegationMode};
use kubeclaw_store::audit::insert_exchange_audit;
use kubeclaw_store::registry::workload_mapping;
use kubeclaw_store::registry::{
    valid_workload_namespace, valid_workload_service_account, WorkloadMappingRow,
};
use kubeclaw_store::PrincipalId;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

/// The audience a workload's projected token must carry, and the pod-bound claim the apiserver adds for a token bound
/// to a Pod (a legacy Secret token or a `kubectl create token` without `--bound-object-kind Pod` has neither).
pub const WORKLOAD_AUDIENCE: &str = "kubeclaw";
pub const POD_NAME_EXTRA: &str = "authentication.kubernetes.io/pod-name";
/// A bound ServiceAccount JWT is about 1-2 KiB; the body is `{"token": "<jwt>"}`.
pub const EXCHANGE_BODY_CAP_BYTES: usize = 16 * 1024;
pub const EXCHANGE_TOKEN_MAX_BYTES: usize = 8192;
/// The issued delegation never outlives the SA token and never exceeds this.
pub const EXCHANGE_MAX_TTL: Duration = Duration::from_secs(900);
pub const TOKEN_REVIEW_TIMEOUT: Duration = Duration::from_secs(5);
/// A token with less than this left is refused: the minted credential would be unusable (SD10, zero leeway).
pub const MIN_REMAINING_SECS: i64 = 5;
pub const REVIEW_CACHE_MAX: usize = 1024;
pub const LIMITER_MAX_KEYS: usize = 1024;
/// `(capacity, refill per second)`.
pub const FAILURE_BUCKET: (f64, f64) = (10.0, 10.0 / 60.0);
pub const SUCCESS_BUCKET: (f64, f64) = (20.0, 20.0 / 60.0);
pub const GLOBAL_BUCKET: (f64, f64) = (50.0, 10.0);

// ---------- pre-check (spec §7.4) ----------

/// What the (UNVERIFIED) payload claims. Only trustworthy once TokenReview agrees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claimed {
    pub namespace: String,
    pub service_account: String,
    pub exp: i64,
    /// The whole `sub`, `system:serviceaccount:<ns>:<sa>`.
    pub subject: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrecheckError {
    Malformed,
    Audience,
    Expired,
    Subject,
}

impl PrecheckError {
    /// The audit `reason`.
    pub fn reason(self) -> &'static str {
        match self {
            PrecheckError::Malformed => "precheck_malformed",
            PrecheckError::Audience => "precheck_audience",
            PrecheckError::Expired => "precheck_expired",
            PrecheckError::Subject => "precheck_subject",
        }
    }
}

fn decode_segment(seg: &str) -> Option<Vec<u8>> {
    if seg.is_empty() {
        return None;
    }
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(seg)
        .ok()
}

/// `system:serviceaccount:<ns>:<sa>` -> `(ns, sa)`, with both parts held to the manifest's own name rules (so the
/// later registered lookup cannot be fed an oversized or odd key). A group form (`system:serviceaccounts:<ns>`) or a
/// node user is `None`.
pub fn parse_sa_username(username: &str) -> Option<(&str, &str)> {
    let rest = username.strip_prefix("system:serviceaccount:")?;
    let (namespace, service_account) = rest.split_once(':')?;
    (valid_workload_namespace(namespace) && valid_workload_service_account(service_account))
        .then_some((namespace, service_account))
}

/// Cheap, local, no apiserver: refuses junk and decides whether TokenReview is worth asking. The signature is NOT
/// verified and `alg` is not inspected (an `alg: none` token simply fails TokenReview).
pub fn precheck(token: &str, now: i64) -> Result<Claimed, PrecheckError> {
    use PrecheckError::*;
    let mut parts = token.split('.');
    let (Some(header), Some(payload), Some(signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(Malformed);
    };
    if signature.is_empty() || decode_segment(header).is_none() {
        return Err(Malformed);
    }
    let payload = decode_segment(payload).ok_or(Malformed)?;
    let Ok(serde_json::Value::Object(claims)) =
        serde_json::from_slice::<serde_json::Value>(&payload)
    else {
        return Err(Malformed);
    };
    let audience_ok = match claims.get("aud") {
        Some(serde_json::Value::String(a)) => a == WORKLOAD_AUDIENCE,
        Some(serde_json::Value::Array(items)) => {
            let mut found = false;
            for item in items {
                match item {
                    serde_json::Value::String(a) => found |= a == WORKLOAD_AUDIENCE,
                    _ => return Err(Malformed),
                }
            }
            found
        }
        Some(_) => return Err(Malformed),
        None => false,
    };
    if !audience_ok {
        return Err(Audience);
    }
    let exp = claims
        .get("exp")
        .and_then(serde_json::Value::as_i64)
        .ok_or(Malformed)?;
    if exp.saturating_sub(now) < MIN_REMAINING_SECS {
        return Err(Expired);
    }
    let subject = claims
        .get("sub")
        .and_then(serde_json::Value::as_str)
        .ok_or(Subject)?;
    let (namespace, service_account) = parse_sa_username(subject).ok_or(Subject)?;
    Ok(Claimed {
        namespace: namespace.to_string(),
        service_account: service_account.to_string(),
        exp,
        subject: subject.to_string(),
    })
}

// ---------- TokenReview answer validation (spec §7.6) ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewFailure {
    Unauthenticated,
    Audience,
    SubjectMismatch,
    NotPodBound,
}

impl ReviewFailure {
    pub fn reason(self) -> &'static str {
        match self {
            ReviewFailure::Unauthenticated => "review_unauthenticated",
            ReviewFailure::Audience => "review_audience",
            ReviewFailure::SubjectMismatch => "review_subject_mismatch",
            ReviewFailure::NotPodBound => "review_not_pod_bound",
        }
    }
}

/// ALL four must hold; a missing claim is refused, never skipped (round-2 (g)).
pub fn validate_review(out: &ReviewOutcome, claim: &Claimed) -> Result<(), ReviewFailure> {
    if out.error.as_deref().is_some_and(|e| !e.is_empty()) || !out.authenticated {
        return Err(ReviewFailure::Unauthenticated);
    }
    // A reviewer that ignored `spec.audiences` returns an empty list: the apiserver documents that a client that sets
    // `spec.audiences` must check the echo.
    if !out.audiences.iter().any(|a| a == WORKLOAD_AUDIENCE) {
        return Err(ReviewFailure::Audience);
    }
    if out.username.as_deref() != Some(claim.subject.as_str()) {
        return Err(ReviewFailure::SubjectMismatch);
    }
    let pod_bound = out
        .extra
        .get(POD_NAME_EXTRA)
        .and_then(|v| v.first())
        .is_some_and(|name| !name.is_empty());
    if !pod_bound {
        return Err(ReviewFailure::NotPodBound);
    }
    Ok(())
}

// ---------- mapping (spec §7.7) ----------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mapping {
    /// No capability declares the pair.
    None,
    /// Two rows: the unique index was dropped. Fails closed.
    Ambiguous,
    /// The capability exists but its `svc:<name>` principal does not.
    Unprincipled {
        capability: String,
    },
    Disabled {
        capability: String,
        principal: Uuid,
    },
    Active {
        capability: String,
        principal: Uuid,
        epoch: i32,
        credentials: Vec<String>,
    },
}

pub fn classify_mapping(rows: &[WorkloadMappingRow]) -> Mapping {
    match rows {
        [] => Mapping::None,
        [row] => match (row.principal, row.status.as_deref(), row.token_epoch) {
            (Some(principal), Some("active"), Some(epoch)) => Mapping::Active {
                capability: row.capability.clone(),
                principal,
                epoch,
                credentials: row.credentials.clone(),
            },
            (Some(principal), Some(status), _) if status != "active" => Mapping::Disabled {
                capability: row.capability.clone(),
                principal,
            },
            _ => Mapping::Unprincipled {
                capability: row.capability.clone(),
            },
        },
        _ => Mapping::Ambiguous,
    }
}

// ---------- the issued token's window (spec §8) ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    /// Sub-second precision: what `KeyRing::mint_delegation` is given.
    pub ttl: Duration,
    /// The unix second the minted token expires at (what the response states).
    pub expires_at: i64,
    pub expires_in: u64,
}

/// `exp = min(SA exp, now + 15 min)`. The mint encodes `floor(SystemTime::now() + ttl)`; handing it
/// `target - now` at sub-second precision makes that equal `target` (the mint's clock read comes microseconds after
/// this one, never a second later), so the token can never outlive the SA token. `None` when nothing is left.
// ponytail: assumes the mint follows this call synchronously (no await in between); a stall of a whole second between
// the two would let `exp` exceed `target` by one second. Ceiling: documented, test-pinned for delays up to 100 ms.
pub fn exchange_window(now: SystemTime, sa_exp: i64) -> Option<Window> {
    let since = now.duration_since(UNIX_EPOCH).ok()?;
    let now_secs = i64::try_from(since.as_secs()).ok()?;
    let cap = now_secs.checked_add(i64::try_from(EXCHANGE_MAX_TTL.as_secs()).ok()?)?;
    let target = sa_exp.min(cap);
    let target_time = UNIX_EPOCH.checked_add(Duration::from_secs(u64::try_from(target).ok()?))?;
    let ttl = target_time.duration_since(now).ok()?;
    if ttl.is_zero() {
        return None;
    }
    Some(Window {
        ttl,
        expires_at: target,
        expires_in: u64::try_from(target - now_secs).ok()?,
    })
}

// ---------- limiters and cache (spec §10) ----------

pub type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

pub fn system_clock() -> Clock {
    Arc::new(Instant::now)
}

/// A clock a test moves by hand: no test sleeps to refill a bucket.
#[derive(Clone)]
pub struct ManualClock {
    base: Instant,
    offset: Arc<Mutex<Duration>>,
}

impl Default for ManualClock {
    fn default() -> Self {
        Self {
            base: Instant::now(),
            offset: Arc::default(),
        }
    }
}

impl ManualClock {
    pub fn advance(&self, by: Duration) {
        *self.offset.lock().unwrap_or_else(|p| p.into_inner()) += by;
    }

    pub fn clock(&self) -> Clock {
        let (base, offset) = (self.base, self.offset.clone());
        Arc::new(move || base + *offset.lock().unwrap_or_else(|p| p.into_inner()))
    }
}

#[derive(Debug)]
pub struct TokenBucket {
    capacity: f64,
    refill_per_sec: f64,
    tokens: f64,
    last: Instant,
}

impl TokenBucket {
    pub fn new(capacity: f64, refill_per_sec: f64, now: Instant) -> Self {
        Self {
            capacity,
            refill_per_sec,
            tokens: capacity,
            last: now,
        }
    }

    fn refill(&mut self, now: Instant) {
        if now > self.last {
            let dt = now.duration_since(self.last).as_secs_f64();
            self.tokens = (self.tokens + dt * self.refill_per_sec).min(self.capacity);
            self.last = now;
        }
    }

    /// `Ok` when a token exists (none is taken); `Err(wait)` is the time until one does.
    pub fn check(&mut self, now: Instant) -> Result<(), Duration> {
        self.refill(now);
        // 1e-9 of float noise: a bucket that refilled for exactly the advertised wait must pass.
        if self.tokens + 1e-9 >= 1.0 {
            Ok(())
        } else {
            Err(Duration::from_secs_f64(
                (1.0 - self.tokens) / self.refill_per_sec,
            ))
        }
    }

    /// Takes one token, saturating at zero.
    pub fn take(&mut self, now: Instant) {
        self.refill(now);
        self.tokens = (self.tokens - 1.0).max(0.0);
    }

    pub fn try_take(&mut self, now: Instant) -> Result<(), Duration> {
        self.check(now)?;
        self.take(now);
        Ok(())
    }

    /// Idle: refilled to capacity.
    pub fn is_full(&mut self, now: Instant) -> bool {
        self.refill(now);
        self.tokens + 1e-9 >= self.capacity
    }
}

/// `Retry-After`: the ceiling of the wait in whole seconds, at least 1. A microsecond of float noise (6.000000000000001
/// for the failure bucket's exact six seconds) does not tip it over.
pub fn retry_after_secs(wait: Duration) -> u64 {
    (wait.as_secs_f64() - 1e-6).ceil().max(1.0) as u64
}

pub type PairKey = (String, String);

/// Per-`(namespace, service_account)` buckets. Keys are only ever pairs that passed the registered lookup, so the map
/// is bounded by the number of registered workloads; it is additionally capped, evicts idle (full) buckets, and a
/// still-full map refuses (the `ProbeLimiter` discipline).
pub struct PairBuckets {
    spec: (f64, f64),
    max_keys: usize,
    map: Mutex<HashMap<PairKey, TokenBucket>>,
}

impl PairBuckets {
    pub fn new(spec: (f64, f64), max_keys: usize) -> Self {
        Self {
            spec,
            max_keys,
            map: Mutex::new(HashMap::new()),
        }
    }

    fn evict_idle(map: &mut HashMap<PairKey, TokenBucket>, now: Instant) {
        map.retain(|_, bucket| !bucket.is_full(now));
    }

    /// The gate: `Ok` if the pair has a token (or is unseen and there is room), never takes one.
    pub fn check(&self, key: &PairKey, now: Instant) -> Result<(), Duration> {
        let mut map = self.map.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(bucket) = map.get_mut(key) {
            return bucket.check(now);
        }
        if map.len() >= self.max_keys {
            Self::evict_idle(&mut map, now);
            if map.len() >= self.max_keys {
                return Err(Duration::from_secs(1));
            }
        }
        Ok(())
    }

    /// Takes one token for the pair (creating its bucket). Ignored when the map is full of live buckets.
    pub fn charge(&self, key: &PairKey, now: Instant) {
        let mut map = self.map.lock().unwrap_or_else(|p| p.into_inner());
        if !map.contains_key(key) {
            if map.len() >= self.max_keys {
                Self::evict_idle(&mut map, now);
                if map.len() >= self.max_keys {
                    return;
                }
            }
            map.insert(key.clone(), TokenBucket::new(self.spec.0, self.spec.1, now));
        }
        if let Some(bucket) = map.get_mut(key) {
            bucket.take(now);
        }
    }

    pub fn len(&self) -> usize {
        self.map.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The cache key: SHA-256 of the token (the token itself is never stored).
pub fn token_key(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

struct CacheEntry {
    username: String,
    exp: i64,
    last_used: u64,
}

#[derive(Default)]
struct CacheInner {
    map: HashMap<[u8; 32], CacheEntry>,
    tick: u64,
}

/// POSITIVE, fully-validated reviews only (never a failure: a negative cache would let an attacker pin a legitimate
/// pod's token as bad). It stores the authenticity of the TOKEN; the mapping, the principal status and the epoch are
/// evaluated after it on every exchange (spec §7.8). Bounded, least-recently-used.
pub struct ReviewCache {
    max: usize,
    inner: Mutex<CacheInner>,
}

impl ReviewCache {
    pub fn new(max: usize) -> Self {
        Self {
            max,
            inner: Mutex::new(CacheInner::default()),
        }
    }

    /// The verified username for `key` while `exp > now`; an expired entry is removed.
    pub fn get(&self, key: &[u8; 32], now: i64) -> Option<String> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.tick += 1;
        let tick = inner.tick;
        let expired = match inner.map.get_mut(key) {
            Some(entry) if entry.exp > now => {
                entry.last_used = tick;
                return Some(entry.username.clone());
            }
            Some(_) => true,
            None => false,
        };
        if expired {
            inner.map.remove(key);
        }
        None
    }

    /// The expiry the cache holds for `key` (no LRU touch, no removal): lets a test pin the lifetime cap.
    #[doc(hidden)]
    pub fn expiry_of(&self, key: &[u8; 32]) -> Option<i64> {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.map.get(key).map(|entry| entry.exp)
    }

    pub fn insert(&self, key: [u8; 32], username: String, exp: i64, now: i64) {
        if exp <= now {
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.tick += 1;
        let tick = inner.tick;
        if !inner.map.contains_key(&key) && inner.map.len() >= self.max {
            inner.map.retain(|_, entry| entry.exp > now);
            if inner.map.len() >= self.max {
                // O(n) scan at the bound: n is 1024 and inserts are rate-limited by the global bucket.
                let oldest = inner
                    .map
                    .iter()
                    .min_by_key(|(_, entry)| entry.last_used)
                    .map(|(k, _)| *k);
                if let Some(oldest) = oldest {
                    inner.map.remove(&oldest);
                }
            }
        }
        inner.map.insert(
            key,
            CacheEntry {
                username,
                exp,
                last_used: tick,
            },
        );
    }

    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .map
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

pub enum AuditAdmit {
    /// Write the row; `suppressed` rows of the same `(resource, reason)` were skipped since the last write.
    Write {
        suppressed: u64,
    },
    Skip,
}

/// SD9: a row written with an UNVERIFIED claim (its `via` is NULL) is written at most once a minute per
/// `(resource, reason)`, so a flood costs a mutex, not a table scan or unbounded audit growth. Rows after a verified
/// TokenReview never come through here.
#[derive(Default)]
pub struct UnverifiedAuditLimiter {
    slots: ProbeLimiter,
    // ponytail: keys are `service-token:<registered capability>|unknown` x a fixed reason set, so this map is bounded
    // by (registered capabilities + 1) x 16; it is not separately capped.
    suppressed: Mutex<HashMap<String, u64>>,
}

impl UnverifiedAuditLimiter {
    fn key(resource: &str, reason: &str) -> String {
        format!("{resource}\u{0}{reason}")
    }

    pub fn admit(&self, resource: &str, reason: &str, now: Instant) -> AuditAdmit {
        let key = Self::key(resource, reason);
        let mut suppressed = self.suppressed.lock().unwrap_or_else(|p| p.into_inner());
        if self.slots.try_take(&key, now) {
            AuditAdmit::Write {
                suppressed: suppressed.remove(&key).unwrap_or(0),
            }
        } else {
            *suppressed.entry(key).or_insert(0) += 1;
            AuditAdmit::Skip
        }
    }

    /// Gives the slot back (the row could not be written).
    pub fn release(&self, resource: &str, reason: &str) {
        self.slots.release(&Self::key(resource, reason));
    }
}

/// Everything the exchange keeps in memory (single coordinator replica is an existing invariant; a restart resets it,
/// R218). Built by `GatewayState::try_new`; a test replaces the clock or the reviewer with the `with_*` hooks.
pub struct ExchangeState {
    pub reviewer: Option<Arc<dyn TokenReviewer>>,
    pub failure: PairBuckets,
    pub success: PairBuckets,
    pub global: Mutex<TokenBucket>,
    pub cache: ReviewCache,
    pub audit: UnverifiedAuditLimiter,
    pub clock: Clock,
    pub review_timeout: Duration,
    /// G6b SD3: the coordinator's startup catalog (the file the broker is also started with). Empty unless
    /// `GatewayState::with_catalog` was called: an unwired gateway withholds EVERY declared credential (`not_in_catalog`).
    pub catalog: Arc<kubeclaw_broker::Catalog>,
}

impl ExchangeState {
    pub fn new(clock: Clock) -> Self {
        let now = clock();
        Self {
            reviewer: None,
            failure: PairBuckets::new(FAILURE_BUCKET, LIMITER_MAX_KEYS),
            success: PairBuckets::new(SUCCESS_BUCKET, LIMITER_MAX_KEYS),
            global: Mutex::new(TokenBucket::new(GLOBAL_BUCKET.0, GLOBAL_BUCKET.1, now)),
            cache: ReviewCache::new(REVIEW_CACHE_MAX),
            audit: UnverifiedAuditLimiter::default(),
            clock,
            review_timeout: TOKEN_REVIEW_TIMEOUT,
            catalog: Arc::new(kubeclaw_broker::Catalog::default()),
        }
    }
}

// ---------- a ServiceAccount identity for another route (E3: the Hubble flow reader) ----------

/// The claim of a ServiceAccount token that carries the workload audience, unverified (`precheck`, with the real clock). `None` for
/// anything that is not one.
pub(crate) fn service_account_claim(token: &str) -> Option<Claimed> {
    precheck(token, unix_secs(SystemTime::now())).ok()
}

/// Verifies that `token` is a valid, pod-bound, `kubeclaw`-audience ServiceAccount token of the user `expected`
/// (`system:serviceaccount:<ns>:<sa>`), through the same TokenReview seam, positive-review cache and global review bucket as the
/// workload exchange. An identity other than `expected` is `NotPermitted` and costs no TokenReview; a token the apiserver does not
/// vouch for is `BadToken`; no answer is `TokenReviewUnavailable` (503, retried). Nothing is written to the exchange audit.
pub(crate) async fn review_service_account(
    state: &GatewayState,
    token: &str,
    expected: &str,
) -> Result<(), Reason> {
    let ex = &state.exchange;
    let now = unix_secs(SystemTime::now());
    let claim = precheck(token, now).map_err(|_| Reason::BadToken)?;
    if claim.subject != expected {
        return Err(Reason::NotPermitted);
    }
    let hash = token_key(token);
    if ex.cache.get(&hash, now).as_deref() == Some(expected) {
        return Ok(());
    }
    let Some(reviewer) = ex.reviewer.clone() else {
        return Err(Reason::TokenReviewUnavailable);
    };
    let t = (ex.clock)();
    let taken = ex
        .global
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .try_take(t);
    if let Err(wait) = taken {
        return Err(Reason::ExchangeRateLimited {
            retry_after_secs: retry_after_secs(wait),
        });
    }
    let outcome = match tokio::time::timeout(ex.review_timeout, reviewer.review(token)).await {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(e)) => {
            tracing::warn!(error = %scrub(&format!("{e:#}"), token), "TokenReview failed");
            return Err(Reason::TokenReviewUnavailable);
        }
        Err(_elapsed) => {
            tracing::warn!("TokenReview timed out");
            return Err(Reason::TokenReviewUnavailable);
        }
    };
    if let Err(failure) = validate_review(&outcome, &claim) {
        tracing::warn!(reason = failure.reason(), "service account token refused");
        return Err(Reason::BadToken);
    }
    // `validate_review` pinned the reviewed username to the claimed subject; the exact comparison is the gate.
    if outcome.username.as_deref() != Some(expected) {
        return Err(Reason::BadToken);
    }
    ex.cache.insert(
        hash,
        expected.to_string(),
        review_cache_exp(claim.exp, now),
        now,
    );
    Ok(())
}

// ---------- the route (spec §7.1-7.3) ----------

const BODY_MESSAGE: &str =
    "invalid_request_error: the body must be {\"token\": \"<service account token>\"}";
const UNKNOWN_RESOURCE: &str = "service-token:unknown";
/// The audit `reason` of the refusal row for an authorizer error; it is also the wire code of the 503.
const CREDENTIAL_CHECK_REASON: &str = "credential_check_unavailable";

/// The 200 body (spec §7): G6a's three fields, plus the broker pair iff a broker token was minted. Nothing here may name
/// a withheld id (the audit row is the operator's explanation, the capability gets no probe oracle).
pub fn exchange_body(
    delegation: &str,
    window: &Window,
    broker_token: Option<&str>,
) -> serde_json::Value {
    let mut body = serde_json::json!({
        "token": delegation,
        "expires_in": window.expires_in,
        "expires_at": window.expires_at,
    });
    if let Some(broker_token) = broker_token {
        body["broker_token"] = serde_json::json!(broker_token);
        body["broker_expires_at"] = serde_json::json!(window.expires_at);
    }
    body
}

/// `exchange_body` plus, when any operator service was granted, `broker_services`: `{ "<name>": "<broker origin>/s/<uuid>" }`
/// (only the GRANTED names; a withheld id is never named, so the response is no probe oracle).
pub fn exchange_body_with_services(
    delegation: &str,
    window: &Window,
    broker_token: Option<&str>,
    services: &[(String, String)],
) -> serde_json::Value {
    let mut body = exchange_body(delegation, window, broker_token);
    if !services.is_empty() {
        let map: serde_json::Map<String, serde_json::Value> = services
            .iter()
            .map(|(name, url)| (name.clone(), serde_json::json!(url)))
            .collect();
        body["broker_services"] = serde_json::Value::Object(map);
    }
    body
}

/// The body must be a JSON object with EXACTLY the key `token` (a string, 1..=8192 bytes): a duplicate (also
/// case-folded) key, an extra key, a non-object or a non-string `token` is a 400.
pub fn parse_exchange_body(body: &[u8]) -> Result<String, Reason> {
    let bad = Reason::InvalidRequest(BODY_MESSAGE);
    if has_duplicate_top_level_key(body) {
        return Err(bad);
    }
    let Ok(serde_json::Value::Object(map)) = serde_json::from_slice::<serde_json::Value>(body)
    else {
        return Err(bad);
    };
    match (map.len(), map.get("token")) {
        (1, Some(serde_json::Value::String(t)))
            if !t.is_empty() && t.len() <= EXCHANGE_TOKEN_MAX_BYTES =>
        {
            Ok(t.clone())
        }
        _ => Err(bad),
    }
}

/// How long a positive review may be served from the cache: never past the SA token's own `exp`, and never longer than
/// the issued delegation's own maximum (a token with an extended expiry must not stay exchangeable for hours).
pub fn review_cache_exp(sa_exp: i64, now: i64) -> i64 {
    sa_exp.min(now.saturating_add(EXCHANGE_MAX_TTL.as_secs() as i64))
}

/// `text` with the token and each of its dot-separated segments removed: an error from the apiserver client must
/// never put token material (the request body carries it) into a log line.
fn scrub(text: &str, token: &str) -> String {
    let mut out = text.replace(token, "[redacted]");
    for segment in token.split('.').filter(|s| s.len() >= 8) {
        out = out.replace(segment, "[redacted]");
    }
    out
}

fn unix_secs(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0)
}

/// A refusal row written with an UNVERIFIED claim (`via` NULL): at most once a minute per `(resource, reason)`.
async fn record_unverified(
    state: &GatewayState,
    principal: Option<Uuid>,
    resource: &str,
    reason: &str,
) {
    let ex = &state.exchange;
    match ex.audit.admit(resource, reason, (ex.clock)()) {
        AuditAdmit::Skip => {}
        AuditAdmit::Write { suppressed } => {
            if suppressed > 0 {
                tracing::warn!(resource = ?resource, reason, suppressed, "unverified exchange refusals suppressed since the last audit row");
            }
            if let Err(e) =
                insert_exchange_audit(&state.pool, principal, resource, "deny", reason, None).await
            {
                ex.audit.release(resource, reason);
                tracing::error!(error = ?e, "writing an exchange refusal audit row failed");
            }
        }
    }
}

/// A row after a VERIFIED TokenReview: always written (bounded by the failure bucket and the success allowance).
async fn record_verified(
    state: &GatewayState,
    principal: Option<Uuid>,
    resource: &str,
    allow: bool,
    reason: &str,
    via: &str,
) -> Result<(), ()> {
    let verdict = if allow { "allow" } else { "deny" };
    insert_exchange_audit(&state.pool, principal, resource, verdict, reason, Some(via))
        .await
        .map_err(|e| tracing::error!(error = ?e, "writing an exchange audit row failed"))
}

async fn limited(state: &GatewayState, resource: &str, reason: &str, wait: Duration) -> Reason {
    record_unverified(state, None, resource, reason).await;
    Reason::ExchangeRateLimited {
        retry_after_secs: retry_after_secs(wait),
    }
}

pub(crate) async fn handler(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    match run(&state, &headers, body).await {
        Ok(resp) => resp,
        Err(reason) => reason.into_response(),
    }
}

/// Step 10b (G6b, spec §4/§5): the credential set, recomputed on EVERY exchange (cache hits included) from the live
/// mapping row. Skipped ENTIRELY for a manifest that declares none: no catalog read, no authorizer call, so an
/// authorizer or database failure cannot affect such a capability. An authorizer ERROR fails the whole exchange
/// closed (SD10): a failed measurement is neither "granted" nor "not granted". It charges neither the failure
/// bucket nor the success allowance, and a retry hits the review cache.
async fn credential_set(
    state: &GatewayState,
    principal: Uuid,
    capability: &str,
    manifest_credentials: &[String],
    via: &str,
) -> Result<Effective, Reason> {
    if manifest_credentials.is_empty() {
        return Ok(Effective::default());
    }
    let granted = async {
        let (plan, services) =
            plan_with_services(&state.pool, manifest_credentials, &state.exchange.catalog).await?;
        effective_with_services(
            state.policy.as_ref(),
            PrincipalId(principal),
            capability,
            plan,
            services,
        )
        .await
    }
    .await;
    match granted {
        Ok(effective) => Ok(effective),
        Err(e) => {
            tracing::error!(error = ?e, capability = ?capability, "credential check failed; refusing the exchange");
            let refusal = format!("service-token:{capability}");
            // The 503 is returned either way; a missing refusal row is only worth a warning.
            if record_verified(
                state,
                Some(principal),
                &refusal,
                false,
                CREDENTIAL_CHECK_REASON,
                via,
            )
            .await
            .is_err()
            {
                tracing::warn!(capability = ?capability, "the credential_check_unavailable refusal row was not written");
            }
            Err(Reason::CredentialCheckUnavailable)
        }
    }
}

/// The broker token, only for a non-empty effective set (never an empty-creds token). `exp` is the integer the
/// response states. A failure is a 500 with nothing returned (SD8).
fn mint_broker_token(
    state: &GatewayState,
    effective: &Effective,
    capability: &str,
    principal: Uuid,
    exp: i64,
) -> Result<Option<String>, Reason> {
    if effective.creds.is_empty() && effective.services.is_empty() {
        return Ok(None);
    }
    let creds: Vec<CredentialId> = effective.creds.iter().cloned().map(CredentialId).collect();
    let svc: Vec<kubeclaw_broker::token::SvcDescriptor> = effective
        .services
        .iter()
        .map(|s| s.descriptor.clone())
        .collect();
    // `pri` names the capability's service principal only when descriptors are signed in (the broker's owner check input).
    let pri = if svc.is_empty() {
        String::new()
    } else {
        principal.to_string()
    };
    state
        .keyring
        .mint_with_services_until(
            &format!("capability:{capability}"),
            &principal.to_string(),
            &creds,
            &pri,
            &svc,
            exp,
            // unscoped: capability pod egress
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .map(Some)
        .map_err(|e| {
            tracing::error!(error = ?e, "minting the broker token failed");
            Reason::Internal
        })
}

/// The service-mode delegation an exchange mints (no turn, channel, conversation or task).
fn exchanged_claims(principal: Uuid, capability: &str, epoch: i32) -> DelegationClaims {
    DelegationClaims {
        // A service-mode token never carries a tree (the shape rule refuses it).
        tree: None,
        cid: None,
        agent_run: None,
        guard_hops: None,
        sub: principal.to_string(),
        via: format!("capability:{capability}"),
        mode: DelegationMode::Service,
        turn_id: None,
        channel_instance: None,
        conversation_ref: None,
        depth: 1,
        epoch: Some(epoch),
        task_id: None,
        // unscoped: service mode
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    }
}

async fn run(
    state: &Arc<GatewayState>,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, Reason> {
    let ex = &state.exchange;
    // 0. Not wired (a test or a stripped build).
    let Some(reviewer) = ex.reviewer.clone() else {
        return Err(Reason::OperationNotConfigured);
    };
    // 1-3. The pre-auth permit, held across the capped body read (its own deadline); strict shape.
    let pre_auth = state.take_pre_auth()?;
    let bytes = read_capped_body_with(state, headers, body, EXCHANGE_BODY_CAP_BYTES).await?;
    let token = parse_exchange_body(&bytes)?;
    // 4. Pre-check: no apiserver call.
    let now = unix_secs(SystemTime::now());
    let claim = match precheck(&token, now) {
        Ok(claim) => claim,
        Err(e) => {
            record_unverified(state, None, UNKNOWN_RESOURCE, e.reason()).await;
            return Err(Reason::InvalidWorkloadToken);
        }
    };
    // 5. Registered lookup (indexed point query). A pair nobody declares never costs a TokenReview or a limiter key.
    let pair: PairKey = (claim.namespace.clone(), claim.service_account.clone());
    let rows = workload_mapping(&state.pool, &pair.0, &pair.1)
        .await
        .map_err(internal("exchange registered lookup failed"))?;
    let Some(first) = rows.first() else {
        record_unverified(
            state,
            None,
            UNKNOWN_RESOURCE,
            "precheck_unregistered_workload",
        )
        .await;
        return Err(Reason::InvalidWorkloadToken);
    };
    let resource = format!("service-token:{}", first.capability);
    let t = (ex.clock)();
    let hash = token_key(&token);
    // Peeked once: a cache hit is exempt from the failure gate.
    let cached = ex.cache.get(&hash, now);
    // 6. Rate limits. The failure bucket is charged ONLY by failed reviews (clarification (b)).
    if let Err(wait) = ex.success.check(&pair, t) {
        return Err(limited(state, &resource, "rate_limited_success", wait).await);
    }
    if cached.is_none() {
        if let Err(wait) = ex.failure.check(&pair, t) {
            return Err(limited(state, &resource, "rate_limited_failure", wait).await);
        }
    }
    // 7-9. The cache, else the global bucket + TokenReview.
    let username = match cached {
        Some(username) => username,
        None => {
            let global = ex
                .global
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .try_take(t);
            if let Err(wait) = global {
                return Err(limited(state, &resource, "rate_limited_global", wait).await);
            }
            let outcome = match tokio::time::timeout(ex.review_timeout, reviewer.review(&token))
                .await
            {
                Ok(Ok(outcome)) => outcome,
                // An error or a timeout is a failed MEASUREMENT: 503, never cached, never charged.
                Ok(Err(e)) => {
                    tracing::warn!(error = %scrub(&format!("{e:#}"), &token), "TokenReview failed");
                    record_unverified(state, None, &resource, "review_unavailable").await;
                    return Err(Reason::TokenReviewUnavailable);
                }
                Err(_elapsed) => {
                    tracing::warn!("TokenReview timed out");
                    record_unverified(state, None, &resource, "review_unavailable").await;
                    return Err(Reason::TokenReviewUnavailable);
                }
            };
            if let Err(failure) = validate_review(&outcome, &claim) {
                ex.failure.charge(&pair, t);
                tracing::warn!(ns = ?pair.0, sa = ?pair.1, reason = failure.reason(), "workload exchange refused");
                let reason = format!("{} (unverified claim)", failure.reason());
                // principal NULL: the claim is unverified, so per-principal audit queries must not show it.
                record_unverified(state, None, &resource, &reason).await;
                return Err(Reason::InvalidWorkloadToken);
            }
            let username = outcome.username.unwrap_or_default();
            ex.cache.insert(
                hash,
                username.clone(),
                review_cache_exp(claim.exp, now),
                now,
            );
            username
        }
    };
    let _route = state.promote(pre_auth, Pool::Other, &resource)?;
    // 10. The credential is verified, so the request left the pre-auth pool for `other` above. Mapping against the LIVE database with
    // the VERIFIED pair (equal to the claim by validate_review): a disabled principal or a removed `workload` is honoured on the very next exchange, cached review or not (spec §7.8).
    let Some((ns, sa)) = parse_sa_username(&username) else {
        tracing::error!("a verified username did not parse; failing closed");
        return Err(Reason::Internal);
    };
    let via = format!("workload:{ns}/{sa}");
    let rows = workload_mapping(&state.pool, ns, sa)
        .await
        .map_err(internal("exchange mapping failed"))?;
    let (capability, principal, epoch, manifest_credentials) = match classify_mapping(&rows) {
        Mapping::Active {
            capability,
            principal,
            epoch,
            credentials,
        } => (capability, principal, epoch, credentials),
        Mapping::None => {
            ex.failure.charge(&pair, t);
            let _ = record_verified(
                state,
                None,
                UNKNOWN_RESOURCE,
                false,
                "mapping_missing",
                &via,
            )
            .await;
            return Err(Reason::InvalidWorkloadToken);
        }
        Mapping::Ambiguous => {
            tracing::error!(ns = ?ns, sa = ?sa, "a workload pair maps to more than one capability; failing closed");
            let _ = record_verified(
                state,
                None,
                UNKNOWN_RESOURCE,
                false,
                "mapping_ambiguous",
                &via,
            )
            .await;
            return Err(Reason::Internal);
        }
        Mapping::Unprincipled { capability } => {
            ex.failure.charge(&pair, t);
            let resource = format!("service-token:{capability}");
            let _ =
                record_verified(state, None, &resource, false, "principal_disabled", &via).await;
            return Err(Reason::PrincipalDisabled);
        }
        Mapping::Disabled {
            capability,
            principal,
        } => {
            ex.failure.charge(&pair, t);
            let resource = format!("service-token:{capability}");
            let _ = record_verified(
                state,
                Some(principal),
                &resource,
                false,
                "principal_disabled",
                &via,
            )
            .await;
            return Err(Reason::PrincipalDisabled);
        }
    };
    // 10b. The credential set, recomputed on every exchange (see `credential_set`).
    let effective =
        credential_set(state, principal, &capability, &manifest_credentials, &via).await?;
    let granted = effective.creds.len() + effective.services.len();
    // 11. Mint exactly what `service_token_routes::mint` mints, bounded by the SA token's own exp. The window is taken HERE, after 10b's awaits: `exchange_window` assumes the mint follows it synchronously.
    let Some(window) = exchange_window(SystemTime::now(), claim.exp) else {
        record_unverified(state, Some(principal), &resource, "precheck_expired").await;
        return Err(Reason::InvalidWorkloadToken);
    };
    let delegation = state
        .keyring
        .mint_delegation(&exchanged_claims(principal, &capability, epoch), window.ttl)
        .map_err(|e| {
            tracing::error!(error = ?e, "minting the exchanged delegation failed");
            Reason::Internal
        })?;
    // The broker token's `exp` is the SAME integer the response states (SD7): no second clock read.
    // Token and `broker_services` must agree: a granted service that cannot be pointed at (no broker origin configured) fails the
    // exchange closed rather than signing a descriptor the capability is never told about.
    let mut service_urls: Vec<(String, String)> = Vec::new();
    for s in &effective.services {
        match state.services.service_url(s.descriptor.id) {
            Some(url) => service_urls.push((s.name.clone(), url)),
            None => {
                tracing::error!(capability = ?capability, "a granted service has no broker origin to point at; refusing the exchange");
                return Err(Reason::Internal);
            }
        }
    }
    let broker_token =
        mint_broker_token(state, &effective, &capability, principal, window.expires_at)?;
    // The credential-issuing path is never unaudited: no audit row, no token. ONE row per exchange (SD9); it is
    // written after both tokens exist and before the allowance is charged and the response is built.
    let resource = format!("service-token:{capability}");
    let reason = success_reason(&effective);
    let audited = record_verified(state, Some(principal), &resource, true, &reason, &via).await;
    if audited.is_err() {
        return Err(Reason::Internal);
    }
    ex.success.charge(&pair, t);
    // (never log either token, the SA token or their hashes; only counts.)
    tracing::info!(ns = ?ns, sa = ?sa, capability = ?capability, outcome = "exchanged", granted, withheld = effective.withheld.len(), "workload token exchanged");
    let mut resp = Json(exchange_body_with_services(
        &delegation,
        &window,
        broker_token.as_deref(),
        &service_urls,
    ))
    .into_response();
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    const NOW: i64 = 1_790_000_000;

    fn b64(v: &[u8]) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v)
    }

    /// An (unsigned) SA-token-shaped JWT: the pre-check never verifies the signature.
    fn jwt(payload: Value) -> String {
        format!(
            "{}.{}.{}",
            b64(br#"{"alg":"RS256","kid":"k"}"#),
            b64(payload.to_string().as_bytes()),
            b64(b"sig")
        )
    }

    fn good() -> Value {
        json!({"aud": ["kubeclaw"], "exp": NOW + 600, "sub": "system:serviceaccount:acme-docs:docs-index"})
    }

    fn with(key: &str, v: Value) -> Value {
        let mut p = good();
        p[key] = v;
        p
    }

    fn without(key: &str) -> Value {
        let mut p = good();
        p.as_object_mut().unwrap().remove(key);
        p
    }

    #[test]
    fn review_cache_exp_caps_the_lifetime() {
        assert_eq!(
            review_cache_exp(NOW + 600, NOW),
            NOW + 600,
            "a short token keeps its own exp"
        );
        assert_eq!(review_cache_exp(NOW + 900, NOW), NOW + 900);
        assert_eq!(
            review_cache_exp(NOW + 6 * 3600, NOW),
            NOW + 900,
            "an extended-expiry token is capped at 15 min"
        );
        assert_eq!(
            review_cache_exp(i64::MAX, i64::MAX - 5),
            i64::MAX,
            "no overflow"
        );
    }

    #[test]
    fn scrub_removes_the_token_and_its_segments() {
        let t = "aaaaaaaaaa.bbbbbbbbbb.cc";
        let out = scrub(&format!("bad {t}; payload bbbbbbbbbb; short cc"), t);
        assert!(
            !out.contains("aaaaaaaaaa") && !out.contains("bbbbbbbbbb"),
            "{out}"
        );
        assert!(
            out.contains("short cc"),
            "segments under 8 bytes are left (they carry nothing): {out}"
        );
    }

    #[test]
    fn precheck_table() {
        let ok = precheck(&jwt(good()), NOW).unwrap();
        assert_eq!(
            (
                ok.namespace.as_str(),
                ok.service_account.as_str(),
                ok.exp,
                ok.subject.as_str()
            ),
            (
                "acme-docs",
                "docs-index",
                NOW + 600,
                "system:serviceaccount:acme-docs:docs-index"
            )
        );
        use PrecheckError::*;
        let cases: Vec<(&str, String, Result<(), PrecheckError>)> = vec![
            (
                "aud as a string",
                jwt(with("aud", json!("kubeclaw"))),
                Ok(()),
            ),
            (
                "aud array with others",
                jwt(with("aud", json!(["https://k8s", "kubeclaw"]))),
                Ok(()),
            ),
            ("aud missing", jwt(without("aud")), Err(Audience)),
            (
                "aud other string",
                jwt(with("aud", json!("other"))),
                Err(Audience),
            ),
            (
                "aud kubeclaw-gateway",
                jwt(with("aud", json!("kubeclaw-gateway"))),
                Err(Audience),
            ),
            (
                "aud array without it",
                jwt(with("aud", json!(["other"]))),
                Err(Audience),
            ),
            (
                "aud empty array",
                jwt(with("aud", json!([]))),
                Err(Audience),
            ),
            (
                "aud array with a non-string",
                jwt(with("aud", json!(["kubeclaw", 1]))),
                Err(Malformed),
            ),
            ("aud a number", jwt(with("aud", json!(5))), Err(Malformed)),
            ("exp missing", jwt(without("exp")), Err(Malformed)),
            (
                "exp a string",
                jwt(with("exp", json!("1790000600"))),
                Err(Malformed),
            ),
            (
                "exp a float",
                jwt(with("exp", json!(1790000600.5))),
                Err(Malformed),
            ),
            (
                "exp above i64",
                jwt(with("exp", json!(u64::MAX))),
                Err(Malformed),
            ),
            (
                "exp in the past",
                jwt(with("exp", json!(NOW - 1))),
                Err(Expired),
            ),
            ("exp equals now", jwt(with("exp", json!(NOW))), Err(Expired)),
            (
                "exp now+4 (SD10)",
                jwt(with("exp", json!(NOW + 4))),
                Err(Expired),
            ),
            ("exp now+5", jwt(with("exp", json!(NOW + 5))), Ok(())),
            (
                "exp i64::MIN",
                jwt(with("exp", json!(i64::MIN))),
                Err(Expired),
            ),
            ("exp negative", jwt(with("exp", json!(-1))), Err(Expired)),
            ("exp i64::MAX", jwt(with("exp", json!(i64::MAX))), Ok(())),
            ("sub missing", jwt(without("sub")), Err(Subject)),
            ("sub a number", jwt(with("sub", json!(7))), Err(Subject)),
            (
                "sub wrong prefix",
                jwt(with("sub", json!("system:node:n1"))),
                Err(Subject),
            ),
            (
                "sub group form",
                jwt(with("sub", json!("system:serviceaccounts:acme"))),
                Err(Subject),
            ),
            (
                "sub three parts",
                jwt(with("sub", json!("system:serviceaccount:acme"))),
                Err(Subject),
            ),
            (
                "sub five parts",
                jwt(with("sub", json!("system:serviceaccount:a:b:c"))),
                Err(Subject),
            ),
            (
                "sub empty ns",
                jwt(with("sub", json!("system:serviceaccount::sa"))),
                Err(Subject),
            ),
            (
                "sub empty sa",
                jwt(with("sub", json!("system:serviceaccount:ns:"))),
                Err(Subject),
            ),
            (
                "sub uppercase ns",
                jwt(with("sub", json!("system:serviceaccount:Acme:sa"))),
                Err(Subject),
            ),
            (
                "sub 64-char ns",
                jwt(with(
                    "sub",
                    json!(format!("system:serviceaccount:{}:sa", "a".repeat(64))),
                )),
                Err(Subject),
            ),
            (
                "sub 254-char sa",
                jwt(with(
                    "sub",
                    json!(format!("system:serviceaccount:ns:{}", "a".repeat(254))),
                )),
                Err(Subject),
            ),
            (
                "sub 253-char sa",
                jwt(with(
                    "sub",
                    json!(format!("system:serviceaccount:ns:{}", "a".repeat(253))),
                )),
                Ok(()),
            ),
            (
                "sub 63-char ns",
                jwt(with(
                    "sub",
                    json!(format!("system:serviceaccount:{}:sa", "a".repeat(63))),
                )),
                Ok(()),
            ),
        ];
        for (what, token, want) in cases {
            assert_eq!(precheck(&token, NOW).map(|_| ()), want, "{what}");
        }
        // Structure.
        let (h, p, s) = (
            b64(br#"{"alg":"none"}"#),
            b64(good().to_string().as_bytes()),
            b64(b"sig"),
        );
        for (what, token) in [
            ("two segments", format!("{h}.{p}")),
            ("four segments", format!("{h}.{p}.{s}.x")),
            ("empty signature", format!("{h}.{p}.")),
            ("empty header", format!(".{p}.{s}")),
            ("empty payload", format!("{h}..{s}")),
            ("bad base64 payload", format!("{h}.!!!.{s}")),
            ("padded base64 payload", format!("{h}.{p}==.{s}")),
            (
                "payload with whitespace",
                format!("{h}.{} {}.{s}", &p[..4], &p[4..]),
            ),
            (
                "payload not an object",
                format!("{h}.{}.{s}", b64(b"[1,2]")),
            ),
            ("payload not json", format!("{h}.{}.{s}", b64(b"nope"))),
            ("header not base64", format!("***.{p}.{s}")),
            ("empty string", String::new()),
            ("a delegation-shaped junk token", "not.a.jwt".to_string()),
        ] {
            assert_eq!(precheck(&token, NOW), Err(Malformed), "{what}");
        }
        // The header is decoded but never interpreted: `alg: none` and a non-JSON header BYTE string both pass the
        // pre-check (TokenReview is the authority; the fake reviewer in token_review.rs rejects alg none).
        assert!(precheck(&format!("{h}.{p}.{s}"), NOW).is_ok());
        assert!(precheck(&format!("{}.{p}.{s}", b64(b"not json at all")), NOW).is_ok());
        // reason strings are the audit vocabulary.
        assert_eq!(
            [Malformed, Audience, Expired, Subject].map(PrecheckError::reason),
            [
                "precheck_malformed",
                "precheck_audience",
                "precheck_expired",
                "precheck_subject"
            ]
        );
    }

    #[test]
    fn parse_sa_username_table() {
        assert_eq!(
            parse_sa_username("system:serviceaccount:ns:sa"),
            Some(("ns", "sa"))
        );
        assert_eq!(
            parse_sa_username("system:serviceaccount:a-b:c.d-e"),
            Some(("a-b", "c.d-e"))
        );
        for bad in [
            "",
            "system:serviceaccount:",
            "system:serviceaccount:ns",
            "system:serviceaccount:ns:",
            "system:serviceaccount::sa",
            "system:serviceaccount:ns:sa:extra",
            "system:node:ns:sa",
            "system:serviceaccounts:ns",
            "System:serviceaccount:ns:sa",
            "system:serviceaccount:NS:sa",
            "system:serviceaccount:ns:SA",
            "system:serviceaccount:ns:s a",
        ] {
            assert_eq!(parse_sa_username(bad), None, "{bad:?}");
        }
    }

    fn claimed() -> Claimed {
        precheck(&jwt(good()), NOW).unwrap()
    }

    #[test]
    fn validate_review_table() {
        use ReviewFailure::*;
        let claim = claimed();
        let ok = ReviewOutcome::pod_bound(&claim.subject);
        assert_eq!(validate_review(&ok, &claim), Ok(()));
        let mutate = |f: &dyn Fn(&mut ReviewOutcome)| {
            let mut o = ok.clone();
            f(&mut o);
            o
        };
        for (what, out, want) in [
            (
                "authenticated false",
                mutate(&|o| o.authenticated = false),
                Unauthenticated,
            ),
            (
                "error set on an authenticated answer",
                mutate(&|o| o.error = Some("boom".into())),
                Unauthenticated,
            ),
            (
                "audiences empty (a reviewer that ignored spec.audiences)",
                mutate(&|o| o.audiences.clear()),
                Audience,
            ),
            (
                "audiences lack kubeclaw",
                mutate(&|o| o.audiences = vec!["https://k8s".into()]),
                Audience,
            ),
            (
                "username missing",
                mutate(&|o| o.username = None),
                SubjectMismatch,
            ),
            (
                "username is ANOTHER registered pair (confused deputy)",
                mutate(&|o| o.username = Some("system:serviceaccount:acme-docs:other".into())),
                SubjectMismatch,
            ),
            ("extra missing", mutate(&|o| o.extra.clear()), NotPodBound),
            (
                "pod-name key absent among others",
                mutate(&|o| {
                    o.extra.clear();
                    o.extra.insert(
                        "authentication.kubernetes.io/pod-uid".into(),
                        vec!["u".into()],
                    );
                }),
                NotPodBound,
            ),
            (
                "pod-name empty list",
                mutate(&|o| {
                    o.extra.insert(POD_NAME_EXTRA.into(), vec![]);
                }),
                NotPodBound,
            ),
            (
                "pod-name [\"\"]",
                mutate(&|o| {
                    o.extra.insert(POD_NAME_EXTRA.into(), vec![String::new()]);
                }),
                NotPodBound,
            ),
        ] {
            assert_eq!(validate_review(&out, &claim), Err(want), "{what}");
        }
        // An empty `error` string is "no error" (the apiserver omits it, a client may send "").
        assert_eq!(
            validate_review(&mutate(&|o| o.error = Some(String::new())), &claim),
            Ok(())
        );
        // Checks run in the documented order: unauthenticated beats everything.
        let all_wrong = ReviewOutcome::default();
        assert_eq!(validate_review(&all_wrong, &claim), Err(Unauthenticated));
        assert_eq!(
            [Unauthenticated, Audience, SubjectMismatch, NotPodBound].map(ReviewFailure::reason),
            [
                "review_unauthenticated",
                "review_audience",
                "review_subject_mismatch",
                "review_not_pod_bound"
            ]
        );
    }

    fn row(
        cap: &str,
        principal: Option<u128>,
        status: Option<&str>,
        epoch: Option<i32>,
    ) -> WorkloadMappingRow {
        WorkloadMappingRow {
            capability: cap.into(),
            principal: principal.map(Uuid::from_u128),
            status: status.map(str::to_string),
            token_epoch: epoch,
            credentials: vec!["b".to_string(), "a".to_string()],
        }
    }

    #[test]
    fn classify_mapping_table() {
        assert_eq!(classify_mapping(&[]), Mapping::None);
        assert_eq!(
            classify_mapping(&[row("docs", Some(1), Some("active"), Some(3))]),
            Mapping::Active {
                capability: "docs".into(),
                principal: Uuid::from_u128(1),
                epoch: 3,
                credentials: vec!["b".into(), "a".into()]
            }
        );
        assert_eq!(
            classify_mapping(&[row("docs", Some(1), Some("disabled"), Some(3))]),
            Mapping::Disabled {
                capability: "docs".into(),
                principal: Uuid::from_u128(1)
            }
        );
        assert_eq!(
            classify_mapping(&[row("docs", Some(1), Some("anything-else"), Some(3))]),
            Mapping::Disabled {
                capability: "docs".into(),
                principal: Uuid::from_u128(1)
            },
            "only the exact status 'active' admits"
        );
        // R11: a pending (not-yet-approved) user is never an active mapping.
        assert_eq!(
            classify_mapping(&[row("docs", Some(1), Some("pending"), Some(3))]),
            Mapping::Disabled {
                capability: "docs".into(),
                principal: Uuid::from_u128(1)
            },
            "a pending status must classify as Disabled, never Active"
        );
        assert_eq!(
            classify_mapping(&[row("docs", None, None, None)]),
            Mapping::Unprincipled {
                capability: "docs".into()
            }
        );
        assert_eq!(
            classify_mapping(&[
                row("a", Some(1), Some("active"), Some(0)),
                row("b", Some(2), Some("active"), Some(0))
            ]),
            Mapping::Ambiguous
        );
        // A row that claims 'active' without a principal id or epoch cannot be trusted either.
        assert_eq!(
            classify_mapping(&[row("docs", None, Some("active"), Some(1))]),
            Mapping::Unprincipled {
                capability: "docs".into()
            }
        );
        assert_eq!(
            classify_mapping(&[row("docs", Some(1), Some("active"), None)]),
            Mapping::Unprincipled {
                capability: "docs".into()
            }
        );
    }

    #[test]
    fn exchange_window_table() {
        // 1_790_000_000.25 s past the epoch.
        let now = UNIX_EPOCH + Duration::from_millis(1_790_000_000_250);
        let w = exchange_window(now, NOW + 3600).unwrap();
        assert_eq!(
            (w.expires_at, w.expires_in),
            (NOW + 900, 900),
            "capped at 15 minutes"
        );
        assert_eq!(w.ttl, Duration::from_millis(899_750));
        let w = exchange_window(now, NOW + 600).unwrap();
        assert_eq!(
            (w.expires_at, w.expires_in),
            (NOW + 600, 600),
            "capped at the SA token's own exp"
        );
        let w = exchange_window(now, NOW + 5).unwrap();
        assert_eq!(
            (w.expires_at, w.expires_in, w.ttl),
            (NOW + 5, 5, Duration::from_millis(4_750))
        );
        let w = exchange_window(now, NOW + 900).unwrap();
        assert_eq!(w.expires_at, NOW + 900, "exp exactly on the clamp");
        for gone in [NOW, NOW - 1, -5, i64::MIN] {
            assert!(
                exchange_window(now, gone).is_none(),
                "{gone}: nothing left of the SA token"
            );
        }
        assert_eq!(
            exchange_window(now, i64::MAX).unwrap().expires_at,
            NOW + 900
        );
        // The property that matters: the mint encodes floor(now' + ttl) with now' a hair after `now` (a synchronous
        // call), and that never exceeds the SA token's exp.
        for sa_exp in [
            NOW + 1,
            NOW + 5,
            NOW + 899,
            NOW + 900,
            NOW + 901,
            NOW + 86_400,
        ] {
            for frac_ms in [0u64, 1, 250, 500, 999] {
                for delay_ms in [0u64, 1, 10, 100] {
                    let now = UNIX_EPOCH + Duration::from_millis(1_790_000_000_000 + frac_ms);
                    let Some(w) = exchange_window(now, sa_exp) else {
                        continue;
                    };
                    let minted_exp = (now + Duration::from_millis(delay_ms) + w.ttl)
                        .duration_since(UNIX_EPOCH)
                        .unwrap()
                        .as_secs() as i64;
                    assert!(
                        minted_exp <= sa_exp,
                        "sa_exp {sa_exp} frac {frac_ms} delay {delay_ms}: minted {minted_exp}"
                    );
                    assert!(minted_exp <= NOW + 900 + 1);
                    assert_eq!(
                        minted_exp, w.expires_at,
                        "the response states the instant the mint encodes"
                    );
                }
            }
        }
    }

    #[test]
    fn token_bucket_refills_by_the_clock_and_reports_the_wait() {
        let t0 = Instant::now();
        let mut b = TokenBucket::new(2.0, 1.0, t0);
        assert!(b.try_take(t0).is_ok());
        assert!(b.try_take(t0).is_ok());
        let wait = b.try_take(t0).unwrap_err();
        assert_eq!(retry_after_secs(wait), 1);
        assert!(b.try_take(t0 + Duration::from_millis(999)).is_err());
        assert!(
            b.try_take(t0 + Duration::from_secs(1)).is_ok(),
            "one token per second"
        );
        // A long idle period refills to capacity and no further.
        let later = t0 + Duration::from_secs(3600);
        assert!(b.is_full(later));
        assert!(
            b.try_take(later).is_ok() && b.try_take(later).is_ok() && b.try_take(later).is_err()
        );
        // `check` never takes.
        let mut c = TokenBucket::new(1.0, 1.0, t0);
        for _ in 0..5 {
            assert!(c.check(t0).is_ok());
        }
        c.take(t0);
        c.take(t0); // taking from an empty bucket saturates at zero, it does not go negative
        assert!(
            c.check(t0 + Duration::from_secs(1)).is_ok(),
            "one second of refill from zero, not from -1"
        );
    }

    #[test]
    fn retry_after_is_the_ceiling_of_the_wait_and_at_least_one() {
        for (ms, want) in [
            (0u64, 1u64),
            (1, 1),
            (999, 1),
            (1000, 1),
            (1001, 2),
            (5999, 6),
            (6000, 6),
            (6001, 7),
        ] {
            assert_eq!(retry_after_secs(Duration::from_millis(ms)), want, "{ms} ms");
        }
        // The failure bucket's exact refill (10/min) yields a six-second hint, not seven (float noise is tolerated).
        let t0 = Instant::now();
        let mut b = TokenBucket::new(FAILURE_BUCKET.0, FAILURE_BUCKET.1, t0);
        for _ in 0..10 {
            b.take(t0);
        }
        assert_eq!(retry_after_secs(b.check(t0).unwrap_err()), 6);
    }

    #[test]
    fn pair_buckets_charge_only_on_charge_and_gate_on_check() {
        let t0 = Instant::now();
        let key = ("acme".to_string(), "sa".to_string());
        let b = PairBuckets::new(FAILURE_BUCKET, LIMITER_MAX_KEYS);
        for _ in 0..50 {
            assert!(b.check(&key, t0).is_ok(), "checks never charge");
        }
        assert_eq!(b.len(), 0, "an unseen key creates no entry");
        for i in 0..10 {
            assert!(b.check(&key, t0).is_ok(), "charge {i}");
            b.charge(&key, t0);
        }
        let wait = b.check(&key, t0).unwrap_err();
        assert_eq!(retry_after_secs(wait), 6);
        let other = ("acme".to_string(), "other".to_string());
        assert!(b.check(&other, t0).is_ok(), "buckets are per pair");
        assert!(
            b.check(&key, t0 + Duration::from_secs(6)).is_ok(),
            "10 per minute: one token after six seconds"
        );
    }

    #[test]
    fn pair_buckets_are_bounded_evict_idle_entries_and_a_full_map_refuses() {
        let t0 = Instant::now();
        let b = PairBuckets::new(FAILURE_BUCKET, 4);
        for i in 0..4 {
            b.charge(&("ns".to_string(), format!("sa{i}")), t0);
        }
        assert_eq!(b.len(), 4);
        let fifth = ("ns".to_string(), "sa4".to_string());
        assert_eq!(
            b.check(&fifth, t0).map_err(retry_after_secs),
            Err(1),
            "a map full of live buckets refuses, it does not grow"
        );
        b.charge(&fifth, t0); // ignored: still full
        assert_eq!(b.len(), 4);
        // An hour later every bucket has refilled (idle) and is evicted to make room.
        let later = t0 + Duration::from_secs(3600);
        assert!(b.check(&fifth, later).is_ok());
        b.charge(&fifth, later);
        assert!(b.len() <= 4);
        // Existing keys are never refused by the bound.
        assert!(b.check(&fifth, later).is_ok());
    }

    #[test]
    fn token_key_is_the_sha256_and_never_the_token() {
        let k = token_key("abc");
        assert_eq!(
            k.iter().map(|b| format!("{b:02x}")).collect::<String>(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_ne!(token_key("abc"), token_key("abd"));
    }

    #[test]
    fn review_cache_hits_expires_and_evicts_least_recently_used() {
        let c = ReviewCache::new(3);
        let (a, b, d, e) = (
            token_key("a"),
            token_key("b"),
            token_key("d"),
            token_key("e"),
        );
        assert_eq!(c.get(&a, NOW), None, "miss");
        c.insert(a, "user-a".into(), NOW + 100, NOW);
        assert_eq!(c.get(&a, NOW).as_deref(), Some("user-a"));
        assert_eq!(c.get(&b, NOW), None, "a different token misses");
        // exp is the SA token's own exp: valid while exp > now; an expired entry is removed on lookup.
        assert_eq!(c.get(&a, NOW + 99).as_deref(), Some("user-a"));
        assert_eq!(c.get(&a, NOW + 100), None, "exp == now is expired");
        assert_eq!(c.len(), 0, "and was removed");
        // An already-expired entry is never stored.
        c.insert(a, "stale".into(), NOW, NOW);
        assert_eq!(c.len(), 0);
        // LRU: fill to the bound, touch `a`, insert a 4th: the least recently used (`b`) leaves, nothing else.
        c.insert(a, "ua".into(), NOW + 100, NOW);
        c.insert(b, "ub".into(), NOW + 100, NOW);
        c.insert(d, "ud".into(), NOW + 100, NOW);
        assert_eq!(c.len(), 3);
        assert_eq!(c.get(&a, NOW).as_deref(), Some("ua"));
        c.insert(e, "ue".into(), NOW + 100, NOW);
        assert_eq!(c.len(), 3, "the bound holds");
        assert_eq!(c.get(&b, NOW), None, "least recently used was evicted");
        for k in [&a, &d, &e] {
            assert!(c.get(k, NOW).is_some());
        }
        // Re-inserting an existing key at the bound evicts nothing.
        c.insert(a, "ua2".into(), NOW + 200, NOW);
        assert_eq!(c.len(), 3);
        assert_eq!(c.get(&d, NOW).as_deref(), Some("ud"));
        // Expired entries are dropped before a live one is evicted.
        let c = ReviewCache::new(2);
        c.insert(a, "ua".into(), NOW + 10, NOW);
        c.insert(b, "ub".into(), NOW + 1000, NOW);
        c.insert(d, "ud".into(), NOW + 1000, NOW + 20);
        assert_eq!(
            c.get(&b, NOW + 20).as_deref(),
            Some("ub"),
            "the live entry survived: the expired one made room"
        );
    }

    #[test]
    fn the_audit_limiter_admits_one_unverified_row_per_resource_and_reason_per_minute_and_counts_the_rest(
    ) {
        let l = UnverifiedAuditLimiter::default();
        let t0 = Instant::now();
        assert!(matches!(
            l.admit("service-token:unknown", "precheck_malformed", t0),
            AuditAdmit::Write { suppressed: 0 }
        ));
        assert!(matches!(
            l.admit(
                "service-token:unknown",
                "precheck_malformed",
                t0 + Duration::from_secs(1)
            ),
            AuditAdmit::Skip
        ));
        assert!(matches!(
            l.admit(
                "service-token:unknown",
                "precheck_malformed",
                t0 + Duration::from_secs(59)
            ),
            AuditAdmit::Skip
        ));
        assert!(
            matches!(
                l.admit("service-token:unknown", "precheck_audience", t0),
                AuditAdmit::Write { suppressed: 0 }
            ),
            "another reason has its own slot"
        );
        assert!(
            matches!(
                l.admit("service-token:docs", "precheck_malformed", t0),
                AuditAdmit::Write { suppressed: 0 }
            ),
            "another resource has its own slot"
        );
        assert!(
            matches!(
                l.admit(
                    "service-token:unknown",
                    "precheck_malformed",
                    t0 + Duration::from_secs(60)
                ),
                AuditAdmit::Write { suppressed: 2 }
            ),
            "a minute later the slot reopens and reports how many rows were suppressed"
        );
        l.release("service-token:unknown", "precheck_malformed");
        assert!(
            matches!(
                l.admit(
                    "service-token:unknown",
                    "precheck_malformed",
                    t0 + Duration::from_secs(61)
                ),
                AuditAdmit::Write { .. }
            ),
            "a released slot is free"
        );
    }

    #[test]
    fn the_manual_clock_only_moves_when_advanced() {
        let m = ManualClock::default();
        let c = m.clock();
        let (a, b) = (c(), c());
        assert_eq!(a, b);
        m.advance(Duration::from_secs(6));
        assert_eq!(c().duration_since(a), Duration::from_secs(6));
    }

    #[test]
    fn exchange_body_adds_the_broker_pair_only_when_a_broker_token_exists() {
        let w = Window {
            ttl: Duration::from_secs(600),
            expires_at: 1_790_000_600,
            expires_in: 600,
        };
        let plain = exchange_body("D", &w, None);
        assert_eq!(
            plain,
            json!({"token": "D", "expires_in": 600, "expires_at": 1_790_000_600}),
            "byte-for-byte G6a's body: no empty-creds token, no null fields"
        );
        assert_eq!(plain.as_object().unwrap().len(), 3);
        let with = exchange_body("D", &w, Some("B"));
        assert_eq!(
            with,
            json!({"token": "D", "expires_in": 600, "expires_at": 1_790_000_600,
                   "broker_token": "B", "broker_expires_at": 1_790_000_600})
        );
        assert_eq!(with["broker_expires_at"], with["expires_at"]);
    }

    #[test]
    fn the_credential_audit_vocabulary_is_pinned() {
        use super::super::credentials::{success_reason, Effective, WithheldReason};
        // The refusal row's reason IS the wire code of the 503.
        assert_eq!(
            CREDENTIAL_CHECK_REASON,
            Reason::CredentialCheckUnavailable.code()
        );
        assert_eq!(CREDENTIAL_CHECK_REASON, "credential_check_unavailable");
        assert_eq!(
            success_reason(&Effective::default()),
            "exchanged",
            "G6a's reason is untouched"
        );
        let e = Effective {
            services: Vec::new(),
            creds: vec!["a".into()],
            withheld: vec![
                ("b".into(), WithheldReason::NotGranted),
                ("c".into(), WithheldReason::NotInCatalog),
                ("d".into(), WithheldReason::ModeNotUsable),
                ("*".into(), WithheldReason::OverCap),
            ],
        };
        assert_eq!(
            success_reason(&e),
            "exchanged;creds=a;withheld=*:over_cap,b:not_granted,c:not_in_catalog,d:mode_not_usable"
        );
    }
}
