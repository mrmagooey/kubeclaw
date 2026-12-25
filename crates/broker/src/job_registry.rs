//! The broker's client of the coordinator's Job registry (`GET /v1/broker/jobs/:jid`): a per-`jid` cache with single-flight
//! fetches, a bounded stale grace for a `jid` last seen live, and a short re-fetch loop for answers that are not yet usable
//! when a pod address must be compared. Everything fails closed: nothing here turns an error into "ended" or into a pass
//! except the grace, which only ever serves a `jid` that was live a moment ago and never softens an authoritative answer.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::future::{FutureExt, Shared};
use rand::Rng;
use tokio::time::Instant;
use uuid::Uuid;

use crate::catalog::CatalogEntry;
use crate::token::KeyRing;

/// The whole registry step of one request (first attempt included) stays under the 2 s ext_authz timeout.
pub const REGISTRY_STEP_BUDGET: Duration = Duration::from_millis(1500);
/// Timeout of the first attempt of a step.
pub const FIRST_TIMEOUT: Duration = Duration::from_secs(1);
/// Timeout of each re-fetch attempt.
pub const REFETCH_TIMEOUT: Duration = Duration::from_millis(500);
/// Pause between the end of one attempt and the start of the next.
pub const REFETCH_SPACING: Duration = Duration::from_millis(250);
/// Most `jid`s held; the least recently used is evicted.
pub const MAX_ENTRIES: usize = 10_000;
/// Lifetime of a live-without-address or unknown answer.
pub const SHORT_TTL: Duration = Duration::from_secs(1);
/// Lifetime of an unavailable answer.
pub const UNAVAILABLE_TTL: Duration = Duration::from_secs(2);
/// Default of `KUBECLAW_BROKER_JOB_REGISTRY_GRACE_SECONDS`.
pub const DEFAULT_GRACE_SECS: u64 = 60;
/// Largest accepted grace.
pub const MAX_GRACE_SECS: u64 = 900;

const GRACE_VAR: &str = "KUBECLAW_BROKER_JOB_REGISTRY_GRACE_SECONDS";
/// A token never lives longer than this, so a longer remaining lifetime is clamped (and keeps `Instant` arithmetic small).
const MAX_REMAINING: Duration = Duration::from_secs(10 * 24 * 3600);
const MAX_BODY: usize = 4096;

/// One answer of the registry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fetch {
    /// The Job is live; the address is absent while the coordinator has not recorded one.
    Live(Option<IpAddr>),
    /// The Job has ended (an explicit answer).
    Ended,
    /// The registry has no row for the id.
    NotFound,
    /// No usable answer: a transport error, timeout, 429, 5xx, an unexpected status or an unparsable body.
    Unavailable,
}

/// Where answers come from.
pub trait RegistryTransport: Send + Sync {
    fn fetch(
        &self,
        jid: Uuid,
        timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = Fetch> + Send + '_>>;
}

/// The production transport: `GET <base>/<jid>` with a fresh query token.
pub struct HttpTransport {
    client: reqwest::Client,
    base: String,
    keyring: KeyRing,
}

impl HttpTransport {
    pub fn new(base: String, keyring: KeyRing) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .connect_timeout(FIRST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            // The coordinator is reached directly, never through an environment proxy.
            .no_proxy()
            .build()?;
        Ok(Self {
            client,
            base: base.trim_end_matches('/').to_string(),
            keyring,
        })
    }

    async fn get(&self, jid: Uuid, timeout: Duration) -> Fetch {
        let Ok(token) = self.keyring.mint_job_query(jid) else {
            return Fetch::Unavailable;
        };
        let url = format!("{}/{jid}", self.base);
        let Ok(resp) = self
            .client
            .get(url)
            .bearer_auth(token)
            .timeout(timeout)
            .send()
            .await
        else {
            return Fetch::Unavailable;
        };
        match resp.status().as_u16() {
            200 => read_capped(resp).await,
            404 => Fetch::NotFound,
            _ => Fetch::Unavailable,
        }
    }
}

impl RegistryTransport for HttpTransport {
    fn fetch(
        &self,
        jid: Uuid,
        timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = Fetch> + Send + '_>> {
        Box::pin(self.get(jid, timeout))
    }
}

/// Reads the body incrementally and gives up (unavailable) once it passes the cap.
async fn read_capped(mut resp: reqwest::Response) -> Fetch {
    if resp.content_length().is_some_and(|n| n > MAX_BODY as u64) {
        return Fetch::Unavailable;
    }
    let mut body = Vec::new();
    loop {
        match resp.chunk().await {
            Ok(Some(c)) => {
                if body.len() + c.len() > MAX_BODY {
                    return Fetch::Unavailable;
                }
                body.extend_from_slice(&c);
            }
            Ok(None) => return parse_body(&body),
            Err(_) => return Fetch::Unavailable,
        }
    }
}

/// `{"live": bool, "pod_ip": "<ip>"?}`; anything else is unusable.
fn parse_body(body: &[u8]) -> Fetch {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else {
        return Fetch::Unavailable;
    };
    match v.get("live").and_then(|l| l.as_bool()) {
        Some(false) => Fetch::Ended,
        Some(true) => match v.get("pod_ip") {
            None | Some(serde_json::Value::Null) => Fetch::Live(None),
            Some(serde_json::Value::String(s)) => s
                .parse()
                .map_or(Fetch::Unavailable, |ip| Fetch::Live(Some(ip))),
            Some(_) => Fetch::Unavailable,
        },
        None => Fetch::Unavailable,
    }
}

/// What the gate gets to decide on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lookup {
    Live { pod_ip: Option<IpAddr> },
    Ended,
    Unknown,
    Unavailable,
}

type FetchFuture = Shared<Pin<Box<dyn Future<Output = Fetch> + Send>>>;

struct Inflight {
    id: u64,
    fut: FetchFuture,
    waiters: usize,
}

struct Settled {
    fetch: Fetch,
    until: Instant,
}

#[derive(Default)]
struct Entry {
    settled: Option<Settled>,
    inflight: Option<Inflight>,
    /// When the registry last said live, and with which address. Survives every state change.
    last_live: Option<(Instant, Option<IpAddr>)>,
    tick: u64,
}

#[derive(Default)]
struct Cache {
    map: HashMap<Uuid, Entry>,
    order: BTreeMap<u64, Uuid>,
    tick: u64,
    next_id: u64,
}

impl Cache {
    /// The entry of `jid` (created when absent), marked most recently used; the oldest other entry goes when full.
    fn touch(&mut self, jid: Uuid) -> &mut Entry {
        self.tick += 1;
        let tick = self.tick;
        if let Some(old) = self.map.get(&jid).map(|e| e.tick) {
            self.order.remove(&old);
        } else {
            while self.map.len() >= MAX_ENTRIES {
                let Some((&t, &victim)) = self.order.iter().next() else {
                    break;
                };
                self.order.remove(&t);
                self.map.remove(&victim);
            }
            self.map.insert(jid, Entry::default());
        }
        self.order.insert(tick, jid);
        let e = self.map.get_mut(&jid).expect("just inserted");
        e.tick = tick;
        e
    }
}

/// The cache and its fetch discipline.
pub struct JobRegistry {
    transport: Arc<dyn RegistryTransport>,
    grace: Duration,
    cache: Mutex<Cache>,
}

/// Seconds of the token's remaining life, clamped; zero when it is over.
fn remaining_life(token_exp: i64) -> Duration {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let left = token_exp.saturating_sub(now);
    if left <= 0 {
        Duration::ZERO
    } else {
        Duration::from_secs(left as u64).min(MAX_REMAINING)
    }
}

/// Answers that must be asked again when a pod address is compared.
fn is_short(f: Fetch) -> bool {
    matches!(f, Fetch::Live(None) | Fetch::NotFound)
}

/// Removes a fetch nobody is waiting for any more (cancelled) or that panicked, so the next lookup starts afresh.
struct FlightGuard<'a> {
    registry: &'a JobRegistry,
    jid: Uuid,
    id: u64,
    done: bool,
}

impl Drop for FlightGuard<'_> {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let panicking = std::thread::panicking();
        let mut c = self.registry.lock();
        if let Some(e) = c.map.get_mut(&self.jid) {
            if let Some(f) = e.inflight.as_mut().filter(|f| f.id == self.id) {
                f.waiters = f.waiters.saturating_sub(1);
                if panicking || f.waiters == 0 {
                    e.inflight = None;
                }
            }
        }
    }
}

impl JobRegistry {
    pub fn new(transport: Arc<dyn RegistryTransport>, grace: Duration) -> Self {
        Self {
            transport,
            grace,
            cache: Mutex::new(Cache::default()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A live entry's lifetime: 10 s less a random 0 to 2 s.
    pub fn live_ttl(&self) -> Duration {
        Duration::from_millis(10_000 - rand::thread_rng().gen_range(0..=2_000))
    }

    /// One cache read or single-flight fetch, with the grace applied to an unavailable registry.
    pub async fn lookup(&self, jid: Uuid, token_exp: i64) -> Lookup {
        let f = self.get(jid, token_exp, FIRST_TIMEOUT, false).await;
        self.resolve(jid, token_exp, f)
    }

    /// As [`lookup`], and a live answer without an address or a not-found answer is asked again (each attempt bypassing the
    /// one-second cache) until the step budget is spent. The caller decides what a final `Live{pod_ip: None}` means; a final
    /// not-found is `Unknown`.
    pub async fn lookup_bound(&self, jid: Uuid, token_exp: i64) -> Lookup {
        let start = Instant::now();
        let mut f = self
            .attempt(jid, token_exp, FIRST_TIMEOUT, false, REGISTRY_STEP_BUDGET)
            .await;
        while is_short(f) {
            let spent = start.elapsed();
            if spent + REFETCH_SPACING >= REGISTRY_STEP_BUDGET {
                break;
            }
            tokio::time::sleep(REFETCH_SPACING).await;
            let left = REGISTRY_STEP_BUDGET.saturating_sub(start.elapsed());
            if left.is_zero() {
                break;
            }
            f = self
                .attempt(jid, token_exp, REFETCH_TIMEOUT.min(left), true, left)
                .await;
        }
        self.resolve(jid, token_exp, f)
    }

    /// One attempt that cannot run past `limit` even if the transport ignores its timeout.
    async fn attempt(
        &self,
        jid: Uuid,
        exp: i64,
        timeout: Duration,
        fresh: bool,
        limit: Duration,
    ) -> Fetch {
        tokio::time::timeout(limit, self.get(jid, exp, timeout, fresh))
            .await
            .unwrap_or(Fetch::Unavailable)
    }

    /// The cached answer when usable, else the shared in-flight fetch, else a new one.
    async fn get(&self, jid: Uuid, exp: i64, timeout: Duration, fresh: bool) -> Fetch {
        let now = Instant::now();
        let (fut, id) = {
            let mut c = self.lock();
            let next = c.next_id;
            let e = c.touch(jid);
            if let Some(s) = &e.settled {
                if now < s.until && !(fresh && is_short(s.fetch)) {
                    return s.fetch;
                }
            }
            if let Some(f) = e.inflight.as_mut() {
                f.waiters += 1;
                (f.fut.clone(), f.id)
            } else {
                let transport = self.transport.clone();
                let fut: Pin<Box<dyn Future<Output = Fetch> + Send>> =
                    Box::pin(async move { transport.fetch(jid, timeout).await });
                let fut = fut.shared();
                e.inflight = Some(Inflight {
                    id: next,
                    fut: fut.clone(),
                    waiters: 1,
                });
                c.next_id = next + 1;
                (fut, next)
            }
        };
        let mut guard = FlightGuard {
            registry: self,
            jid,
            id,
            done: false,
        };
        let fetch = fut.await;
        guard.done = true;
        self.finish(jid, id, fetch, exp);
        fetch
    }

    /// The first waiter to see the answer records it; later ones find the flight gone.
    fn finish(&self, jid: Uuid, id: u64, fetch: Fetch, exp: i64) {
        let now = Instant::now();
        let mut c = self.lock();
        let Some(e) = c.map.get_mut(&jid) else { return };
        if !e.inflight.as_ref().is_some_and(|f| f.id == id) {
            return;
        }
        e.inflight = None;
        e.settled = None;
        if matches!(fetch, Fetch::Ended | Fetch::NotFound) {
            // An authoritative answer ends any grace, whether or not it can be cached.
            e.last_live = None;
        }
        let ttl = match fetch {
            Fetch::Live(ip) => {
                let known = e.last_live.and_then(|(_, old)| old);
                e.last_live = Some((now, ip.or(known)));
                if ip.is_some() {
                    self.live_ttl()
                } else {
                    SHORT_TTL
                }
            }
            Fetch::Ended => MAX_REMAINING,
            Fetch::NotFound => SHORT_TTL,
            Fetch::Unavailable => UNAVAILABLE_TTL,
        };
        let ttl = ttl.min(remaining_life(exp));
        if let Some(until) = now.checked_add(ttl).filter(|_| !ttl.is_zero()) {
            e.settled = Some(Settled { fetch, until });
        }
    }

    /// Maps an answer to a decision input; the grace only ever applies to `Unavailable`.
    fn resolve(&self, jid: Uuid, exp: i64, f: Fetch) -> Lookup {
        match f {
            Fetch::Live(pod_ip) => Lookup::Live { pod_ip },
            Fetch::Ended => Lookup::Ended,
            Fetch::NotFound => Lookup::Unknown,
            Fetch::Unavailable => self.graced(jid, exp),
        }
    }

    fn graced(&self, jid: Uuid, exp: i64) -> Lookup {
        if self.grace.is_zero() || remaining_life(exp).is_zero() {
            return Lookup::Unavailable;
        }
        let c = self.lock();
        match c.map.get(&jid).and_then(|e| e.last_live) {
            Some((at, pod_ip)) if at.elapsed() <= self.grace => Lookup::Live { pod_ip },
            _ => Lookup::Unavailable,
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.lock().map.len()
    }
}

/// `KUBECLAW_BROKER_JOB_REGISTRY_GRACE_SECONDS`: ASCII digits only, `0..=900`, default 60.
pub fn parse_grace(raw: Option<&str>) -> anyhow::Result<Duration> {
    let Some(s) = raw else {
        return Ok(Duration::from_secs(DEFAULT_GRACE_SECS));
    };
    let secs = (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse::<u64>().ok())
        .flatten()
        .filter(|n| *n <= MAX_GRACE_SECS);
    secs.map(Duration::from_secs)
        .ok_or_else(|| anyhow::anyhow!("{GRACE_VAR} must be an integer from 0 to {MAX_GRACE_SECS} (ASCII digits only), got {s:?}"))
}

/// `<scheme>://<host>:<port>/v1/broker/jobs` from the `kubeclaw-gateway` catalog entry.
pub fn registry_url_base(entries: &[CatalogEntry]) -> Option<String> {
    crate::egress_report::gateway_base(entries).map(|b| format!("{b}/v1/broker/jobs"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::net::Ipv4Addr;

    const IP: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 1, 2, 3));

    fn jid() -> Uuid {
        Uuid::from_u128(7)
    }

    fn exp_in(secs: i64) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            + secs
    }

    /// Scripted transport: each call pops `(delay, answer)`, else answers `default` at once. A delay over the timeout is
    /// a timeout (`Unavailable`).
    struct Fake {
        script: Mutex<VecDeque<(Duration, Fetch)>>,
        default: Mutex<Fetch>,
        calls: Mutex<Vec<(Instant, Duration)>>,
    }

    impl Fake {
        fn new(default: Fetch) -> Arc<Self> {
            Arc::new(Self {
                script: Mutex::new(VecDeque::new()),
                default: Mutex::new(default),
                calls: Mutex::new(Vec::new()),
            })
        }
        fn push(&self, delay: Duration, f: Fetch) {
            self.script.lock().unwrap().push_back((delay, f));
        }
        fn set(&self, f: Fetch) {
            *self.default.lock().unwrap() = f;
        }
        fn count(&self) -> usize {
            self.calls.lock().unwrap().len()
        }
    }

    impl RegistryTransport for Fake {
        fn fetch(
            &self,
            _: Uuid,
            timeout: Duration,
        ) -> Pin<Box<dyn Future<Output = Fetch> + Send + '_>> {
            self.calls.lock().unwrap().push((Instant::now(), timeout));
            let (delay, f) = self
                .script
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or((Duration::ZERO, *self.default.lock().unwrap()));
            Box::pin(async move {
                if delay > timeout {
                    tokio::time::sleep(timeout).await;
                    return Fetch::Unavailable;
                }
                tokio::time::sleep(delay).await;
                f
            })
        }
    }

    fn registry(f: &Arc<Fake>, grace_secs: u64) -> JobRegistry {
        JobRegistry::new(f.clone(), Duration::from_secs(grace_secs))
    }

    async fn advance(ms: u64) {
        tokio::time::advance(Duration::from_millis(ms)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn live_entry_lifetime_is_eight_to_ten_seconds() {
        let r = registry(&Fake::new(Fetch::Live(Some(IP))), 60);
        for _ in 0..200 {
            let t = r.live_ttl();
            assert!(
                (Duration::from_secs(8)..=Duration::from_secs(10)).contains(&t),
                "{t:?}"
            );
        }
        let f = Fake::new(Fetch::Live(Some(IP)));
        let r = registry(&f, 60);
        let exp = exp_in(3600);
        assert_eq!(
            r.lookup(jid(), exp).await,
            Lookup::Live { pod_ip: Some(IP) }
        );
        advance(7_900).await;
        r.lookup(jid(), exp).await;
        assert_eq!(f.count(), 1, "still cached before 8 s");
        advance(2_200).await;
        r.lookup(jid(), exp).await;
        assert_eq!(f.count(), 2, "gone after 10 s");
    }

    #[tokio::test(start_paused = true)]
    async fn ended_is_cached_until_the_token_exp_and_no_longer() {
        let f = Fake::new(Fetch::Ended);
        let r = registry(&f, 60);
        let exp = exp_in(60);
        assert_eq!(r.lookup(jid(), exp).await, Lookup::Ended);
        advance(58_000).await;
        assert_eq!(r.lookup(jid(), exp).await, Lookup::Ended);
        assert_eq!(f.count(), 1);
        advance(3_000).await;
        assert_eq!(r.lookup(jid(), exp).await, Lookup::Ended);
        assert_eq!(f.count(), 2, "not served past the token's exp");
    }

    #[tokio::test(start_paused = true)]
    async fn unknown_and_live_without_ip_are_cached_one_second() {
        for answer in [Fetch::NotFound, Fetch::Live(None)] {
            let f = Fake::new(answer);
            let r = registry(&f, 60);
            let exp = exp_in(3600);
            r.lookup(jid(), exp).await;
            advance(900).await;
            r.lookup(jid(), exp).await;
            assert_eq!(f.count(), 1, "{answer:?} cached");
            advance(200).await;
            r.lookup(jid(), exp).await;
            assert_eq!(f.count(), 2, "{answer:?} expired after 1 s");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn unavailable_is_cached_two_seconds() {
        let f = Fake::new(Fetch::Unavailable);
        let r = registry(&f, 0);
        let exp = exp_in(3600);
        assert_eq!(r.lookup(jid(), exp).await, Lookup::Unavailable);
        advance(1_900).await;
        r.lookup(jid(), exp).await;
        assert_eq!(f.count(), 1);
        advance(200).await;
        r.lookup(jid(), exp).await;
        assert_eq!(f.count(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn single_flight_makes_one_request_for_a_burst() {
        let f = Fake::new(Fetch::Live(Some(IP)));
        f.push(Duration::from_millis(300), Fetch::Live(Some(IP)));
        let r = Arc::new(registry(&f, 60));
        let exp = exp_in(3600);
        let tasks: Vec<_> = (0..50)
            .map(|_| {
                let r = r.clone();
                tokio::spawn(async move { r.lookup(jid(), exp).await })
            })
            .collect();
        for t in tasks {
            assert_eq!(t.await.unwrap(), Lookup::Live { pod_ip: Some(IP) });
        }
        assert_eq!(f.count(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn grace_serves_a_recent_live_jid_and_refuses_an_old_one() {
        let f = Fake::new(Fetch::Live(Some(IP)));
        let r = registry(&f, 60);
        let exp = exp_in(3600);
        r.lookup(jid(), exp).await;
        f.set(Fetch::Unavailable);
        advance(11_000).await;
        assert_eq!(
            r.lookup(jid(), exp).await,
            Lookup::Live { pod_ip: Some(IP) }
        );
        advance(50_000).await;
        assert_eq!(
            r.lookup(jid(), exp).await,
            Lookup::Unavailable,
            "61 s after the last live answer"
        );
        let other = Uuid::from_u128(8);
        assert_eq!(
            r.lookup(other, exp).await,
            Lookup::Unavailable,
            "never seen live"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn grace_never_softens_ended_or_unknown() {
        for (answer, want) in [
            (Fetch::Ended, Lookup::Ended),
            (Fetch::NotFound, Lookup::Unknown),
        ] {
            let f = Fake::new(Fetch::Live(Some(IP)));
            let r = registry(&f, 900);
            let exp = exp_in(3600);
            r.lookup(jid(), exp).await;
            advance(11_000).await;
            f.set(answer);
            assert_eq!(r.lookup(jid(), exp).await, want);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_authoritative_answer_ends_the_grace_even_when_uncached() {
        for (answer, exp_secs) in [
            (Fetch::Ended, 1),
            (Fetch::Ended, -5),
            (Fetch::NotFound, 1),
            (Fetch::NotFound, -5),
        ] {
            let f = Fake::new(Fetch::Live(Some(IP)));
            let r = registry(&f, 900);
            let long = exp_in(3600);
            r.lookup(jid(), long).await;
            advance(11_000).await;
            f.set(answer);
            r.lookup(jid(), exp_in(exp_secs)).await;
            advance(11_000).await;
            f.set(Fetch::Unavailable);
            assert_eq!(
                r.lookup(jid(), long).await,
                Lookup::Unavailable,
                "{answer:?} {exp_secs}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_live_answer_without_an_address_keeps_the_known_one_for_the_grace() {
        let f = Fake::new(Fetch::Live(Some(IP)));
        let r = registry(&f, 60);
        let exp = exp_in(3600);
        r.lookup(jid(), exp).await;
        advance(11_000).await;
        f.set(Fetch::Live(None));
        assert_eq!(
            r.lookup(jid(), exp).await,
            Lookup::Live { pod_ip: None },
            "fresh answer is used"
        );
        advance(2_000).await;
        f.set(Fetch::Unavailable);
        assert_eq!(
            r.lookup(jid(), exp).await,
            Lookup::Live { pod_ip: Some(IP) }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn grace_zero_refuses_at_once() {
        let f = Fake::new(Fetch::Live(Some(IP)));
        let r = registry(&f, 0);
        let exp = exp_in(3600);
        r.lookup(jid(), exp).await;
        f.set(Fetch::Unavailable);
        advance(11_000).await;
        assert_eq!(r.lookup(jid(), exp).await, Lookup::Unavailable);
    }

    #[test]
    fn grace_variable_range_and_garbage() {
        assert_eq!(parse_grace(None).unwrap(), Duration::from_secs(60));
        assert_eq!(parse_grace(Some("0")).unwrap(), Duration::ZERO);
        assert_eq!(parse_grace(Some("900")).unwrap(), Duration::from_secs(900));
        for bad in [
            "901",
            "-1",
            "6o",
            "",
            " 5",
            "5 ",
            "+5",
            "\u{ff15}",
            "99999999999999999999999",
        ] {
            let e = parse_grace(Some(bad)).unwrap_err().to_string();
            assert!(
                e.contains("KUBECLAW_BROKER_JOB_REGISTRY_GRACE_SECONDS"),
                "{bad:?}: {e}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn lru_holds_ten_thousand_and_refetches_an_evicted_jid() {
        let f = Fake::new(Fetch::Live(Some(IP)));
        let r = registry(&f, 60);
        let exp = exp_in(3600);
        for n in 0..=MAX_ENTRIES as u128 {
            r.lookup(Uuid::from_u128(n + 1), exp).await;
        }
        assert_eq!(r.len(), MAX_ENTRIES);
        assert_eq!(f.count(), MAX_ENTRIES + 1);
        r.lookup(Uuid::from_u128(1), exp).await;
        assert_eq!(
            f.count(),
            MAX_ENTRIES + 2,
            "the oldest was evicted and is fetched again"
        );
        r.lookup(Uuid::from_u128(MAX_ENTRIES as u128 + 1), exp)
            .await;
        assert_eq!(f.count(), MAX_ENTRIES + 2, "a recent one is still cached");
        assert_eq!(r.len(), MAX_ENTRIES);
    }

    #[tokio::test(start_paused = true)]
    async fn refetch_budget_is_one_and_a_half_seconds() {
        // every attempt hangs until its own timeout, then the registry answers 404 only after that
        let f = Fake::new(Fetch::NotFound);
        for _ in 0..20 {
            f.push(Duration::from_secs(30), Fetch::NotFound);
        }
        let r = registry(&f, 60);
        let start = Instant::now();
        // a timed-out first attempt is unavailable, not a short answer: no loop
        assert_eq!(
            r.lookup_bound(jid(), exp_in(3600)).await,
            Lookup::Unavailable
        );
        assert_eq!(start.elapsed(), FIRST_TIMEOUT);

        // an immediate 404 is asked again, bypassing the cache, until the budget is spent
        let f = Fake::new(Fetch::NotFound);
        let r = registry(&f, 60);
        let start = Instant::now();
        assert_eq!(r.lookup_bound(jid(), exp_in(3600)).await, Lookup::Unknown);
        assert!(
            start.elapsed() <= REGISTRY_STEP_BUDGET,
            "{:?}",
            start.elapsed()
        );
        let calls = f.calls.lock().unwrap().clone();
        assert!(calls.len() >= 5, "{} attempts", calls.len());
        assert_eq!(calls[0].1, FIRST_TIMEOUT);
        assert!(calls[1..].iter().all(|c| c.1 <= REFETCH_TIMEOUT));
        for w in calls.windows(2) {
            assert!(w[1].0 - w[0].0 >= REFETCH_SPACING);
        }
        assert!(calls.iter().all(|c| c.0 - start <= REGISTRY_STEP_BUDGET));
    }

    #[tokio::test(start_paused = true)]
    async fn refetch_resolves_a_late_address_and_a_late_row() {
        let f = Fake::new(Fetch::Live(Some(IP)));
        f.push(Duration::ZERO, Fetch::Live(None));
        let r = registry(&f, 60);
        assert_eq!(
            r.lookup_bound(jid(), exp_in(3600)).await,
            Lookup::Live { pod_ip: Some(IP) }
        );
        assert_eq!(f.count(), 2);

        let f = Fake::new(Fetch::Live(Some(IP)));
        f.push(Duration::ZERO, Fetch::NotFound);
        f.push(Duration::ZERO, Fetch::NotFound);
        let r = registry(&f, 60);
        assert_eq!(
            r.lookup_bound(jid(), exp_in(3600)).await,
            Lookup::Live { pod_ip: Some(IP) }
        );

        let f = Fake::new(Fetch::Live(None));
        let r = registry(&f, 60);
        assert_eq!(
            r.lookup_bound(jid(), exp_in(3600)).await,
            Lookup::Live { pod_ip: None }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_5xx_is_never_read_as_ended() {
        let f = Fake::new(Fetch::Unavailable);
        let r = registry(&f, 0);
        let exp = exp_in(3600);
        assert_eq!(r.lookup(jid(), exp).await, Lookup::Unavailable);
        assert_eq!(r.lookup_bound(jid(), exp).await, Lookup::Unavailable);
    }

    #[tokio::test(start_paused = true)]
    async fn exp_in_the_past_or_far_future_never_panics_or_outlives_exp() {
        for exp in [exp_in(-1), exp_in(0), exp_in(604_800), i64::MAX, i64::MIN] {
            let f = Fake::new(Fetch::Ended);
            let r = registry(&f, 60);
            assert_eq!(r.lookup(jid(), exp).await, Lookup::Ended);
            assert_eq!(r.lookup(jid(), exp).await, Lookup::Ended);
            let expect_cached = exp > exp_in(0) + 1;
            assert_eq!(f.count(), if expect_cached { 1 } else { 2 }, "exp {exp}");
        }
        // a live answer is never cached past an exp two seconds away
        let f = Fake::new(Fetch::Live(Some(IP)));
        let r = registry(&f, 60);
        let exp = exp_in(2);
        r.lookup(jid(), exp).await;
        advance(2_500).await;
        r.lookup(jid(), exp).await;
        assert_eq!(f.count(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_fetch_does_not_wedge_the_entry() {
        let f = Fake::new(Fetch::Live(Some(IP)));
        f.push(Duration::from_secs(100), Fetch::Live(Some(IP)));
        let r = registry(&f, 60);
        let exp = exp_in(3600);
        let dropped = tokio::time::timeout(Duration::from_millis(100), r.lookup(jid(), exp)).await;
        assert!(dropped.is_err());
        assert_eq!(
            r.lookup(jid(), exp).await,
            Lookup::Live { pod_ip: Some(IP) }
        );
        assert_eq!(f.count(), 2, "the abandoned fetch was replaced");
    }

    struct Panics(Mutex<bool>);

    impl RegistryTransport for Panics {
        fn fetch(&self, _: Uuid, _: Duration) -> Pin<Box<dyn Future<Output = Fetch> + Send + '_>> {
            let first = std::mem::replace(&mut *self.0.lock().unwrap(), false);
            Box::pin(async move {
                assert!(!first, "transport blew up");
                Fetch::Live(Some(IP))
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_panicking_fetch_does_not_wedge_the_entry() {
        let r = Arc::new(JobRegistry::new(
            Arc::new(Panics(Mutex::new(true))),
            Duration::from_secs(60),
        ));
        let exp = exp_in(3600);
        let r2 = r.clone();
        let res = tokio::spawn(async move { r2.lookup(jid(), exp).await }).await;
        assert!(res.unwrap_err().is_panic());
        assert_eq!(
            r.lookup(jid(), exp).await,
            Lookup::Live { pod_ip: Some(IP) }
        );
    }

    fn gateway(scheme: &str) -> Vec<CatalogEntry> {
        serde_json::from_value(serde_json::json!([
            {"id": "other", "host": "x.test", "port": 1},
            {"id": "kubeclaw-gateway", "host": "gw.ns.svc", "port": 8081, "scheme": scheme}
        ]))
        .unwrap()
    }

    #[test]
    fn registry_url_is_derived_from_the_gateway_entry() {
        assert_eq!(
            registry_url_base(&gateway("http")).as_deref(),
            Some("http://gw.ns.svc:8081/v1/broker/jobs")
        );
        assert_eq!(
            registry_url_base(&gateway("https")).as_deref(),
            Some("https://gw.ns.svc:8081/v1/broker/jobs")
        );
    }

    #[test]
    fn no_gateway_entry_gives_no_url() {
        assert_eq!(registry_url_base(&[]), None);
        let only_other: Vec<CatalogEntry> = serde_json::from_value(
            serde_json::json!([{"id": "other", "host": "x.test", "port": 1}]),
        )
        .unwrap();
        assert_eq!(registry_url_base(&only_other), None);
    }

    #[test]
    fn bodies_parse_strictly() {
        assert_eq!(
            parse_body(br#"{"live":true,"pod_ip":"10.1.2.3"}"#),
            Fetch::Live(Some(IP))
        );
        assert_eq!(parse_body(br#"{"live":true}"#), Fetch::Live(None));
        assert_eq!(parse_body(br#"{"live":false}"#), Fetch::Ended);
        for bad in [
            &b""[..],
            b"{}",
            b"[]",
            b"null",
            br#"{"live":"yes"}"#,
            br#"{"live":true,"pod_ip":"nope"}"#,
            br#"{"live":true,"pod_ip":4}"#,
            b"<html>",
        ] {
            assert_eq!(
                parse_body(bad),
                Fetch::Unavailable,
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    mod http {
        use super::*;
        use axum::http::{header, HeaderMap, StatusCode};
        use axum::routing::get;
        use axum::Router;

        async fn serve(
            status: u16,
            body: &'static str,
        ) -> (HttpTransport, Arc<Mutex<Vec<String>>>) {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let s2 = seen.clone();
            let app = Router::new().route(
                "/v1/broker/jobs/:jid",
                get(move |h: HeaderMap| async move {
                    let a = h
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    s2.lock().unwrap().push(a);
                    (StatusCode::from_u16(status).unwrap(), body)
                }),
            );
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = l.local_addr().unwrap().port();
            tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
            let t = HttpTransport::new(
                format!("http://127.0.0.1:{port}/v1/broker/jobs/"),
                KeyRing::generate("k1"),
            )
            .unwrap();
            (t, seen)
        }

        #[tokio::test]
        async fn statuses_map_and_a_5xx_is_never_ended() {
            let cases: [(u16, &str, Fetch); 10] = [
                (
                    200,
                    r#"{"live":true,"pod_ip":"10.1.2.3"}"#,
                    Fetch::Live(Some(IP)),
                ),
                (200, r#"{"live":true}"#, Fetch::Live(None)),
                (200, r#"{"live":false}"#, Fetch::Ended),
                (200, "not json", Fetch::Unavailable),
                (404, "{}", Fetch::NotFound),
                (429, "{}", Fetch::Unavailable),
                (500, r#"{"live":false}"#, Fetch::Unavailable),
                (503, "", Fetch::Unavailable),
                (302, "", Fetch::Unavailable),
                (403, "", Fetch::Unavailable),
            ];
            for (status, body, want) in cases {
                let (t, seen) = serve(status, body).await;
                assert_eq!(
                    t.fetch(jid(), Duration::from_secs(1)).await,
                    want,
                    "{status} {body}"
                );
                let auth = seen.lock().unwrap()[0].clone();
                assert!(auth.starts_with("Bearer ") && auth.len() > 20, "{auth}");
            }
        }

        #[tokio::test]
        async fn an_oversized_body_is_unavailable() {
            let big: &'static str = Box::leak(
                format!(r#"{{"live":true,"pad":"{}"}}"#, "a".repeat(10_000)).into_boxed_str(),
            );
            let (t, _) = serve(200, big).await;
            assert_eq!(
                t.fetch(jid(), Duration::from_secs(1)).await,
                Fetch::Unavailable
            );
        }

        #[tokio::test]
        async fn connect_errors_and_timeouts_are_unavailable() {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = l.local_addr().unwrap().port();
            drop(l);
            let t = HttpTransport::new(
                format!("http://127.0.0.1:{port}/v1/broker/jobs"),
                KeyRing::generate("k1"),
            )
            .unwrap();
            assert_eq!(
                t.fetch(jid(), Duration::from_secs(1)).await,
                Fetch::Unavailable
            );

            let slow = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = slow.local_addr().unwrap().port();
            tokio::spawn(async move {
                let _held = slow.accept().await;
                std::future::pending::<()>().await
            });
            let t = HttpTransport::new(
                format!("http://127.0.0.1:{port}/v1/broker/jobs"),
                KeyRing::generate("k1"),
            )
            .unwrap();
            assert_eq!(
                t.fetch(jid(), Duration::from_millis(100)).await,
                Fetch::Unavailable
            );
        }
    }
}
