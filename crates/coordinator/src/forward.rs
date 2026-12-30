//! The forwarder core (HA R10): where a gateway or admin call goes when another replica owns its turn, and how it gets there.
//!
//! - [`OwnerSource`] answers "which live replica owns this turn" ([`PgOwners`] reads the store); [`Forwarder::resolve`] caches
//!   the answer by turn id (by run id for an agent run's token) for [`OWNER_CACHE_TTL`] (at most [`OWNER_CACHE_MAX`] entries).
//! - [`Forwarder::send`] replays a buffered request to a peer's gateway or admin port with the guard header [`FORWARD_HEADER`]
//!   (a second hop is refused by the receiver) and streams the response back. There is no total timeout: only the connect is
//!   bounded (`KUBECLAW_COORDINATOR_PEER_CONNECT_MS`, default 2 s).
//! - [`Forwarder::send_watched`] adds the liveness watch (controller ruling Q6): while the peer has not answered with headers,
//!   the owner instance's liveness is read every [`WATCH_EVERY`] (shared per instance); when it is not alive the attempt is abandoned as
//!   [`SendError::OwnerGone`], which the caller treats like [`SendError::Connect`] (drop the cache entry, one re-lookup and retry).
//! - [`passthrough_headers`] copies the caller's headers (credentials included) and never adds `Authorization`.
//! - [`not_owner`] (421) and [`owner_unavailable`] (503) are rendered here, in the route's [`ErrorShape`], not as `Reason`s.
//!
//! Never built in single mode.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures::FutureExt;
use kubeclaw_metrics::CounterVec;
use sqlx::PgPool;
use tokio::time::Instant;
use uuid::Uuid;

use crate::gateway::error::ErrorShape;

/// The guard header: its value is the forwarding replica's instance id. A receiver that sees it never forwards again.
pub const FORWARD_HEADER: &str = "x-kubeclaw-forwarded";
/// Names the instance a forwarded call is meant for (R11 decision 3 / ruling 2 (M7), active mode only): a receiver that is another
/// instance answers 421.
pub const FORWARD_TO_HEADER: &str = "x-kubeclaw-forward-to";
/// How long an owner answer is reused. Keyed by turn id, or by run id when the token names an agent run.
pub const OWNER_CACHE_TTL: Duration = Duration::from_secs(30);
/// The most owner answers held at once.
pub const OWNER_CACHE_MAX: usize = 4096;
/// The most instances the shared liveness watch remembers at once; the oldest read is evicted first.
pub const WATCH_MAX_INSTANCES: usize = 64;
/// How often a call still waiting for response headers re-checks that its owner is alive (ruling Q6).
pub const WATCH_EVERY: Duration = Duration::from_secs(5);
/// Header of a peer call that is not a forwarded request (the live-approval fetch): a peer token, `mint_peer` of the sending replica.
pub const PEER_HEADER: &str = "x-kubeclaw-peer";
/// The gateway route the live-approval fetch calls (HA R10 decision 9).
pub const LIVE_APPROVALS_PATH: &str = "/v1/peer/live-approvals";
/// The most ids one live-approval fetch carries; a request with more is refused `400`.
pub const LIVE_FETCH_MAX_IDS: usize = 64;
/// Hidden: the connect timeout of a forwarded call, milliseconds, `500..=10000`.
pub const PEER_CONNECT_VAR: &str = "KUBECLAW_COORDINATOR_PEER_CONNECT_MS";

/// A peer replica and where its listeners are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerAddr {
    pub instance: Uuid,
    pub ip: String,
    pub gateway_port: u16,
    pub admin_port: u16,
}

/// Which of a peer's listeners a call goes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Port {
    Gateway,
    Admin,
}

/// Who owns a turn, as the forwarder sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Owner {
    /// The row names this replica.
    Here,
    Peer(PeerAddr),
    /// No live owner (the turn ended, or its owner is dead).
    Gone,
}

/// What an owner lookup needs: a background agent run's token carries a turn id no table holds, so its run id is the key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerKey {
    pub turn_id: String,
    pub agent_run: Option<Uuid>,
}

/// What an owner lookup found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    /// A live replica owns the turn.
    Peer(PeerAddr),
    /// The turn (or run) is finished. Terminal: a turn row never leaves `ended`, so the answer may be cached.
    Ended,
    /// No live owner: missing, queued, or its owner is stopped or stale. Never cached: it can change at any moment.
    NoLiveOwner,
}

#[async_trait]
pub trait OwnerSource: Send + Sync {
    /// Who owns `key`. An error is "could not find out", never "no owner".
    async fn lookup(&self, key: &OwnerKey) -> anyhow::Result<Lookup>;
    /// Whether the replica `instance` is alive (one cheap read; the liveness watch shares it per instance, [`Forwarder::owner_alive`]).
    async fn is_alive(&self, instance: Uuid) -> anyhow::Result<bool>;
}

/// [`OwnerSource`] over the store: the agent run's owner first, then the turn's.
pub struct PgOwners(pub PgPool);

#[async_trait]
impl OwnerSource for PgOwners {
    async fn lookup(&self, key: &OwnerKey) -> anyhow::Result<Lookup> {
        use kubeclaw_store::coordinator_instance::{
            lookup_run_owner, lookup_turn_owner, OwnerLookup,
        };
        let found = match key.agent_run {
            Some(run) => match lookup_run_owner(&self.0, run).await? {
                OwnerLookup::NoLiveOwner => lookup_turn_owner(&self.0, &key.turn_id).await?,
                decided => decided,
            },
            None => lookup_turn_owner(&self.0, &key.turn_id).await?,
        };
        Ok(match found {
            OwnerLookup::Alive(row) => Lookup::Peer(PeerAddr::from_row(row)?),
            OwnerLookup::Ended => Lookup::Ended,
            OwnerLookup::NoLiveOwner => Lookup::NoLiveOwner,
        })
    }

    async fn is_alive(&self, instance: Uuid) -> anyhow::Result<bool> {
        Ok(kubeclaw_store::coordinator_instance::is_alive(&self.0, instance).await?)
    }
}

impl PeerAddr {
    /// The address of a live replica as the store reports it; a port outside `u16` is an error.
    pub fn from_row(r: kubeclaw_store::coordinator_instance::OwnerRow) -> anyhow::Result<Self> {
        Ok(Self {
            instance: r.instance,
            ip: r.pod_ip,
            gateway_port: u16::try_from(r.gateway_port).context("gateway_port out of range")?,
            admin_port: u16::try_from(r.admin_port).context("admin_port out of range")?,
        })
    }
}

/// A request replayed to a peer. The body is buffered (the single retry clones it).
#[derive(Debug, Clone)]
pub struct PeerRequest {
    pub method: Method,
    pub path_and_query: String,
    pub headers: HeaderMap,
    pub body: bytes::Bytes,
}

/// A peer's answer; the body streams.
pub struct PeerResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Body,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    /// The peer could not be connected to (refused, unreachable, or the connect timeout).
    Connect,
    /// The connection broke before response headers arrived.
    Io,
    /// The liveness watch saw the owner instance stop being alive while the call waited. Treated like `Connect`.
    OwnerGone,
}

/// Where an owner lookup goes: a source, and the cache namespace its answers live in.
struct Route<'a> {
    source: &'a dyn OwnerSource,
    prefix: &'static str,
}

impl<'a> Route<'a> {
    fn own(f: &'a Forwarder) -> Self {
        Self {
            source: &*f.source,
            prefix: "",
        }
    }

    /// A run's answer is kept apart from its turn's: a foreground run shares its parent's turn id, and its `Ended` must not answer
    /// for the still-running parent (HA R11 fix wave I1).
    fn cache_key(&self, key: &OwnerKey) -> String {
        match key.agent_run {
            Some(run) => format!("{}run:{run}", self.prefix),
            None => format!("{}{}", self.prefix, key.turn_id),
        }
    }
}

/// What the owner cache holds: a peer, or the terminal "ended".
#[derive(Clone)]
enum Known {
    Peer(PeerAddr),
    Ended,
}

struct Cached {
    at: Instant,
    known: Known,
}

type AliveRead = futures::future::Shared<futures::future::BoxFuture<'static, bool>>;

/// One instance's liveness read: when it began and its (possibly still running) single flight.
struct Watched {
    at: Instant,
    read: AliveRead,
}

pub struct Forwarder {
    source: Arc<dyn OwnerSource>,
    me: Uuid,
    connect: Duration,
    watch_every: Duration,
    client: reqwest::Client,
    cache: Mutex<HashMap<String, Cached>>,
    watch: Mutex<HashMap<Uuid, Watched>>,
}

impl Forwarder {
    pub fn new(source: Arc<dyn OwnerSource>, me: Uuid, connect: Duration) -> Arc<Self> {
        Self::with_watch(source, me, connect, WATCH_EVERY)
    }

    /// [`Forwarder::new`] with the liveness watch period set (a test runs it at milliseconds).
    pub fn with_watch(
        source: Arc<dyn OwnerSource>,
        me: Uuid,
        connect: Duration,
        watch_every: Duration,
    ) -> Arc<Self> {
        let client = reqwest::Client::builder()
            .tls_built_in_native_certs(false)
            .connect_timeout(connect)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .expect("a client with only a connect timeout builds");
        Self::with_client(source, me, connect, watch_every, client)
    }

    /// [`Forwarder::with_watch`] with the HTTP client supplied (a test gives it a short total timeout to produce a
    /// post-delivery timeout error).
    pub fn with_client(
        source: Arc<dyn OwnerSource>,
        me: Uuid,
        connect: Duration,
        watch_every: Duration,
        client: reqwest::Client,
    ) -> Arc<Self> {
        Arc::new(Self {
            source,
            me,
            connect,
            watch_every,
            client,
            cache: Mutex::new(HashMap::new()),
            watch: Mutex::new(HashMap::new()),
        })
    }

    pub fn me(&self) -> Uuid {
        self.me
    }

    pub fn connect_timeout(&self) -> Duration {
        self.connect
    }

    /// The owner of `key.turn_id`. The cache is read only when `!fresh`; a fresh lookup replaces the entry. Peers and ended turns are
    /// cached for [`OWNER_CACHE_TTL`]; "no live owner" never is.
    pub async fn resolve(&self, key: &OwnerKey, fresh: bool) -> anyhow::Result<Owner> {
        self.resolve_in(&Route::own(self), key, fresh).await
    }

    /// [`Forwarder::resolve`] through `route`: its source answers, and its answers are cached apart from every other route's.
    async fn resolve_in(
        &self,
        route: &Route<'_>,
        key: &OwnerKey,
        fresh: bool,
    ) -> anyhow::Result<Owner> {
        let ck = route.cache_key(key);
        if !fresh {
            if let Some(known) = self.cached(&ck) {
                return Ok(self.classify(known));
            }
        }
        let known = match route.source.lookup(key).await? {
            Lookup::Peer(peer) => Known::Peer(peer),
            Lookup::Ended => Known::Ended,
            Lookup::NoLiveOwner => {
                self.forget(&ck);
                return Ok(Owner::Gone);
            }
        };
        self.remember(&ck, &known);
        Ok(self.classify(known))
    }

    /// Drops the cache entry `cache_key`: a turn id, or `run:<run id>` for an agent run's token.
    pub fn forget(&self, cache_key: &str) {
        self.cache.lock().unwrap().remove(cache_key);
    }

    fn classify(&self, known: Known) -> Owner {
        match known {
            Known::Ended => Owner::Gone,
            Known::Peer(peer) if peer.instance == self.me => Owner::Here,
            Known::Peer(peer) => Owner::Peer(peer),
        }
    }

    fn cached(&self, turn_id: &str) -> Option<Known> {
        let cache = self.cache.lock().unwrap();
        let hit = cache.get(turn_id)?;
        (hit.at.elapsed() < OWNER_CACHE_TTL).then(|| hit.known.clone())
    }

    fn remember(&self, turn_id: &str, known: &Known) {
        let mut cache = self.cache.lock().unwrap();
        if cache.len() >= OWNER_CACHE_MAX && !cache.contains_key(turn_id) {
            cache.retain(|_, c| c.at.elapsed() < OWNER_CACHE_TTL);
        }
        if cache.len() >= OWNER_CACHE_MAX && !cache.contains_key(turn_id) {
            let oldest = cache
                .iter()
                .min_by_key(|(_, c)| c.at)
                .map(|(k, _)| k.clone());
            if let Some(k) = oldest {
                cache.remove(&k);
            }
        }
        cache.insert(
            turn_id.to_owned(),
            Cached {
                at: Instant::now(),
                known: known.clone(),
            },
        );
    }

    /// Whether `instance` is alive, shared by every call waiting on it (decision 13): one `is_alive` read per instance per
    /// `watch_every`, single flight (callers inside the period join or reuse the read). A failed or timed-out (`watch_every`) read counts as alive: only a
    /// definite "not alive" abandons a call. At most [`WATCH_MAX_INSTANCES`] instances are remembered; the oldest read is evicted.
    pub async fn owner_alive(&self, instance: Uuid) -> bool {
        let read = {
            let mut watch = self.watch.lock().unwrap();
            match watch.get(&instance) {
                Some(w) if w.at.elapsed() < self.watch_every => w.read.clone(),
                _ => {
                    if watch.len() >= WATCH_MAX_INSTANCES && !watch.contains_key(&instance) {
                        let oldest = watch.iter().min_by_key(|(_, w)| w.at).map(|(k, _)| *k);
                        if let Some(k) = oldest {
                            watch.remove(&k);
                        }
                    }
                    let source = self.source.clone();
                    let period = self.watch_every;
                    let read: AliveRead = async move {
                        match tokio::time::timeout(period, source.is_alive(instance)).await {
                            Ok(Ok(alive)) => alive,
                            Ok(Err(e)) => {
                                tracing::debug!(error = %e, %instance, "owner liveness read failed; still waiting");
                                true
                            }
                            Err(_) => {
                                tracing::debug!(%instance, "owner liveness read timed out; still waiting");
                                true
                            }
                        }
                    }
                    .boxed()
                    .shared();
                    watch.insert(
                        instance,
                        Watched {
                            at: Instant::now(),
                            read: read.clone(),
                        },
                    );
                    read
                }
            }
        };
        read.await
    }

    /// Sends `req` to `peer`'s `port` with the guard header; resolves at the response head, the body streams.
    pub async fn send(
        &self,
        peer: &PeerAddr,
        port: Port,
        req: PeerRequest,
    ) -> Result<PeerResponse, SendError> {
        let url = peer_url(peer, port, &req.path_and_query);
        let mut headers = req.headers;
        headers.insert(
            HeaderName::from_static(FORWARD_HEADER),
            HeaderValue::from_str(&self.me.to_string()).expect("a uuid is a header value"),
        );
        // A caller's own value is replaced: the call names the instance it is really sent to.
        headers.insert(
            HeaderName::from_static(FORWARD_TO_HEADER),
            HeaderValue::from_str(&peer.instance.to_string()).expect("a uuid is a header value"),
        );
        let resp = self
            .client
            .request(req.method, url)
            .headers(headers)
            .body(req.body)
            .send()
            .await
            .map_err(|e| {
                // Only a connect error (which includes the connect timeout: hyper wraps every connector error) proves the request
                // never reached the peer. Any other error, a timeout after the request was written included (TCP user timeout,
                // keepalive), may follow delivery and is never resent to the same instance.
                if e.is_connect() {
                    SendError::Connect
                } else {
                    SendError::Io
                }
            })?;
        Ok(PeerResponse {
            status: resp.status(),
            headers: passthrough_headers(resp.headers()),
            body: Body::from_stream(resp.bytes_stream()),
        })
    }

    /// [`Forwarder::send`] with the liveness watch: every `watch_every` until the response head arrives, `peer` is checked alive
    /// ([`Forwarder::owner_alive`], shared by every call waiting on it); if it is not alive, the attempt is dropped (the connection closes)
    /// and `OwnerGone` returned.
    /// The aborted instance is `peer.instance`. The send keeps being polled while the liveness read runs, and a head that is ready
    /// when the read says "not alive" wins. A failed or timed-out read does not abort. Once the head has arrived the body streams with no
    /// watch and no total timeout. Not retry-safe on `OwnerGone`: the request may have been delivered ([`Forwarder::forward`]).
    pub async fn send_watched(
        &self,
        peer: &PeerAddr,
        port: Port,
        req: PeerRequest,
    ) -> Result<PeerResponse, SendError> {
        let mut sending = std::pin::pin!(self.send(peer, port, req));
        let mut tick =
            tokio::time::interval_at(Instant::now() + self.watch_every, self.watch_every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                answered = &mut sending => return answered,
                _ = tick.tick() => {
                    let mut check = std::pin::pin!(self.owner_alive(peer.instance));
                    let alive = tokio::select! {
                        biased;
                        answered = &mut sending => return answered,
                        alive = &mut check => alive,
                    };
                    if !alive {
                        if let std::task::Poll::Ready(answered) = futures::poll!(sending.as_mut()) {
                            return answered;
                        }
                        return Err(SendError::OwnerGone);
                    }
                }
            }
        }
    }

    /// The whole forwarding sequence (HA-D11 rule 0) for a call whose request body is already buffered.
    ///
    /// 1. resolve (cached); `Here` and `Gone` answer at once;
    /// 2. send with the liveness watch;
    /// 3. a 421 or a connect failure happened before delivery: drop the cache entry, look up afresh and retry once on any peer;
    /// 4. `OwnerGone` may follow delivery: after a fresh lookup, retry only on a DIFFERENT instance than the aborted one; the same
    ///    instance answers `Unavailable` without resending;
    /// 5. a second 421 answers `TurnEnded`; any other second failure answers `Unavailable`, or `TurnEnded` when a fresh lookup finds no live owner;
    /// 6. `Io` (a reset mid-call, possibly applied) answers `Unavailable`, never `TurnEnded`, and never retries.
    ///
    /// An `Err` is a failed first lookup (not "no owner").
    pub async fn forward(
        &self,
        key: &OwnerKey,
        port: Port,
        req: PeerRequest,
    ) -> anyhow::Result<ForwardOutcome> {
        self.forward_in(&Route::own(self), key, port, req).await
    }

    /// [`Forwarder::forward`] with the owner found by `source` instead of the forwarder's own (the activity routes also follow ended
    /// turns and background runs, HA R11 task 10). Liveness watching still reads the forwarder's own source. The owner cache keeps
    /// `source`'s answers apart from the forwarder's own, so a gateway call's `Ended` never hides an activity owner.
    pub async fn forward_via(
        &self,
        source: &dyn OwnerSource,
        key: &OwnerKey,
        port: Port,
        req: PeerRequest,
    ) -> anyhow::Result<ForwardOutcome> {
        let route = Route {
            source,
            prefix: "via:",
        };
        self.forward_in(&route, key, port, req).await
    }

    async fn forward_in(
        &self,
        route: &Route<'_>,
        key: &OwnerKey,
        port: Port,
        req: PeerRequest,
    ) -> anyhow::Result<ForwardOutcome> {
        let first = match self.resolve_in(route, key, false).await? {
            Owner::Here => return Ok(ForwardOutcome::Here { changed: false }),
            Owner::Gone => return Ok(ForwardOutcome::TurnEnded),
            Owner::Peer(p) => p,
        };
        let failure = match self.attempt(&first, port, req.clone()).await {
            Ok(response) => {
                return Ok(ForwardOutcome::Response {
                    response,
                    retried: false,
                    owner: first.instance,
                })
            }
            Err(f) => f,
        };
        if failure == Failure::Io {
            self.forget(&route.cache_key(key));
            return Ok(ForwardOutcome::Unavailable);
        }
        self.forget(&route.cache_key(key));
        let second = match self.resolve_in(route, key, true).await {
            Ok(Owner::Peer(p)) => p,
            Ok(Owner::Here) => return Ok(ForwardOutcome::Here { changed: true }),
            Ok(Owner::Gone) => return Ok(ForwardOutcome::TurnEnded),
            Err(_) => return Ok(ForwardOutcome::Unavailable),
        };
        if failure == Failure::Aborted && second.instance == first.instance {
            return Ok(ForwardOutcome::Unavailable);
        }
        match self.attempt(&second, port, req).await {
            Ok(response) => Ok(ForwardOutcome::Response {
                response,
                retried: true,
                owner: second.instance,
            }),
            Err(Failure::Io) => {
                self.forget(&route.cache_key(key));
                Ok(ForwardOutcome::Unavailable)
            }
            // A second 421: the turn is not where the fresh lookup said (HA-D11).
            Err(Failure::Misdirected) => {
                self.forget(&route.cache_key(key));
                Ok(ForwardOutcome::TurnEnded)
            }
            Err(_) => {
                self.forget(&route.cache_key(key));
                Ok(match self.resolve_in(route, key, true).await {
                    Ok(Owner::Gone) => ForwardOutcome::TurnEnded,
                    _ => ForwardOutcome::Unavailable,
                })
            }
        }
    }

    async fn attempt(
        &self,
        peer: &PeerAddr,
        port: Port,
        req: PeerRequest,
    ) -> Result<PeerResponse, Failure> {
        match self.send_watched(peer, port, req).await {
            Ok(r) if r.status == StatusCode::MISDIRECTED_REQUEST => Err(Failure::Misdirected),
            Ok(r) => Ok(r),
            Err(SendError::Connect) => Err(Failure::NotDelivered),
            Err(SendError::OwnerGone) => Err(Failure::Aborted),
            Err(SendError::Io) => Err(Failure::Io),
        }
    }
}

/// Why one attempt failed: before delivery (421, connect), aborted by the watch (maybe delivered), or broken mid-call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    /// A 421 (before delivery).
    Misdirected,
    /// A connect failure (before delivery).
    NotDelivered,
    Aborted,
    Io,
}

/// What [`Forwarder::forward`] decided; the caller renders it.
pub enum ForwardOutcome {
    /// A peer answered (head only; the body streams). `retried`: it took the one retry.
    Response {
        response: PeerResponse,
        retried: bool,
        /// The instance that answered.
        owner: Uuid,
    },
    /// This replica owns the turn: serve locally. `changed`: a fresh lookup after a failure named it.
    Here { changed: bool },
    /// No live owner: answer `turn_ended`.
    TurnEnded,
    /// The owner could not be reached, or may have applied the call: answer 503 `owner_unavailable`.
    Unavailable,
}

fn peer_url(peer: &PeerAddr, port: Port, path_and_query: &str) -> String {
    let port = match port {
        Port::Gateway => peer.gateway_port,
        Port::Admin => peer.admin_port,
    };
    if peer.ip.contains(':') {
        format!("http://[{}]:{port}{path_and_query}", peer.ip)
    } else {
        format!("http://{}:{port}{path_and_query}", peer.ip)
    }
}

/// The Forwarder of this process, its connect timeout read from [`PEER_CONNECT_VAR`] (a bad value is an error naming it).
pub fn from_env(source: Arc<dyn OwnerSource>, me: Uuid) -> anyhow::Result<Arc<Forwarder>> {
    let raw = std::env::var_os(PEER_CONNECT_VAR);
    let connect = crate::config::parse_peer_connect(raw.as_deref())?;
    Ok(Forwarder::new(source, me, connect))
}

const DROPPED_HEADERS: [&str; 10] = [
    "connection",
    "keep-alive",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "host",
    "content-length",
    "proxy-authenticate",
    "proxy-authorization",
];

/// The caller's headers as a peer should see them: everything but hop-by-hop headers (`proxy-*` included), `host` and
/// `content-length` (the client sets those). Credential headers pass unchanged; no `Authorization` is ever added.
pub fn passthrough_headers(incoming: &HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in incoming {
        let n = name.as_str();
        if DROPPED_HEADERS.contains(&n) || n.starts_with("proxy-") {
            continue;
        }
        out.append(name.clone(), value.clone());
    }
    out
}

/// Whether a call names an instance other than `me` in [`FORWARD_TO_HEADER`]. Absent is not elsewhere (a client call carries no
/// header); a value that is not a uuid, or a second value, counts as elsewhere. Active mode only: single mode never asks.
pub fn addressed_elsewhere(headers: &HeaderMap, me: Uuid) -> bool {
    let mut values = headers.get_all(FORWARD_TO_HEADER).iter();
    let Some(first) = values.next() else {
        return false;
    };
    values.next().is_some()
        || first
            .to_str()
            .ok()
            .and_then(|v| Uuid::parse_str(v).ok())
            .is_none_or(|to| to != me)
}

/// A refusal of the forwarder in the route's error shape; `message` is `"{code}: {text}"`.
pub fn refusal(
    shape: ErrorShape,
    status: StatusCode,
    code: &'static str,
    text: &'static str,
) -> Response {
    let message = format!("{code}: {text}");
    let server = status.is_server_error();
    let mut resp = match shape {
        ErrorShape::Anthropic => {
            let kind = if server {
                "api_error"
            } else {
                "invalid_request_error"
            };
            (status, Json(serde_json::json!({"type": "error", "error": {"type": kind, "message": message}}))).into_response()
        }
        ErrorShape::OpenAi => {
            let kind = if server {
                "server_error"
            } else {
                "invalid_request_error"
            };
            (
                status,
                Json(
                    serde_json::json!({"error": {"message": message, "type": kind, "code": code}}),
                ),
            )
                .into_response()
        }
    };
    resp.extensions_mut()
        .insert(crate::gateway::metrics::GatewayOutcome(code));
    resp
}

/// 421: this replica does not own the turn (a guarded call that arrived at the wrong place).
pub fn not_owner(shape: ErrorShape) -> Response {
    refusal(
        shape,
        StatusCode::MISDIRECTED_REQUEST,
        "not_owner",
        "this coordinator does not own the turn this token was issued for",
    )
}

/// 503: the owner could not be reached after a re-lookup; the lease has not lapsed, so the caller may retry.
pub fn owner_unavailable(shape: ErrorShape) -> Response {
    refusal(
        shape,
        StatusCode::SERVICE_UNAVAILABLE,
        "owner_unavailable",
        "the coordinator that owns the turn this token was issued for could not be reached",
    )
}

static ADMIN_FORWARDED: CounterVec = CounterVec::new(
    "kubeclaw_admin_forwarded_total",
    "Admin calls this coordinator forwarded to the replica that owns the turn they name, by result: ok, no_owner (no live owner to forward to) or unreachable (the owner could not be reached after a re-lookup).",
    &["result"],
);

/// Counts one forwarded admin call; `result` is `ok`, `no_owner` or `unreachable`.
pub fn record_admin_forwarded(result: &'static str) {
    ADMIN_FORWARDED.inc(&[result]);
}

/// Appends the admin forwarding family (every result present from the start).
pub fn render(out: &mut String) {
    for result in ["ok", "no_owner", "unreachable"] {
        ADMIN_FORWARDED.with(&[result]);
    }
    ADMIN_FORWARDED.render(out);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fake {
        calls: AtomicUsize,
        alive_reads: AtomicUsize,
        alive: Mutex<bool>,
        gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
        answer: Mutex<anyhow::Result<Lookup>>,
    }

    impl Fake {
        fn new(answer: Option<PeerAddr>) -> Arc<Self> {
            Arc::new(Self {
                calls: AtomicUsize::new(0),
                alive_reads: AtomicUsize::new(0),
                alive: Mutex::new(true),
                gate: Mutex::new(None),
                answer: Mutex::new(Ok(answer.map_or(Lookup::NoLiveOwner, Lookup::Peer))),
            })
        }
        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
        fn alive_reads(&self) -> usize {
            self.alive_reads.load(Ordering::SeqCst)
        }
        fn say(&self, l: Lookup) {
            *self.answer.lock().unwrap() = Ok(l);
        }
    }

    #[async_trait]
    impl OwnerSource for Fake {
        async fn lookup(&self, _: &OwnerKey) -> anyhow::Result<Lookup> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            match &*self.answer.lock().unwrap() {
                Ok(a) => Ok(a.clone()),
                Err(e) => Err(anyhow::anyhow!("{e}")),
            }
        }
        async fn is_alive(&self, _: Uuid) -> anyhow::Result<bool> {
            self.alive_reads.fetch_add(1, Ordering::SeqCst);
            let gate = self.gate.lock().unwrap().clone();
            if let Some(g) = gate {
                g.notified().await;
            }
            Ok(*self.alive.lock().unwrap())
        }
    }

    fn peer() -> PeerAddr {
        PeerAddr {
            instance: Uuid::new_v4(),
            ip: "10.0.0.7".into(),
            gateway_port: 9002,
            admin_port: 9003,
        }
    }

    fn key(turn: &str) -> OwnerKey {
        OwnerKey {
            turn_id: turn.into(),
            agent_run: None,
        }
    }

    fn forwarder(source: &Arc<Fake>) -> Arc<Forwarder> {
        let source: Arc<dyn OwnerSource> = source.clone();
        Forwarder::new(source, Uuid::new_v4(), Duration::from_secs(2))
    }

    #[tokio::test]
    async fn resolve_serves_the_second_call_from_the_cache() {
        let src = Fake::new(Some(peer()));
        let f = forwarder(&src);
        let a = f.resolve(&key("t1"), false).await.unwrap();
        let b = f.resolve(&key("t1"), false).await.unwrap();
        assert_eq!(a, b);
        assert!(matches!(a, Owner::Peer(_)));
        assert_eq!(src.calls(), 1);
    }

    #[tokio::test]
    async fn a_finished_runs_ended_is_cached_apart_from_its_parent_turn() {
        // A foreground run shares its parent's turn id: its `Ended` must not answer for the parent (HA R11 fix wave I1).
        let src = Fake::new(None);
        let f = forwarder(&src);
        let run = OwnerKey {
            turn_id: "t1".into(),
            agent_run: Some(Uuid::new_v4()),
        };
        src.say(Lookup::Ended);
        assert_eq!(f.resolve(&run, false).await.unwrap(), Owner::Gone);
        let owner = peer();
        src.say(Lookup::Peer(owner.clone()));
        assert_eq!(
            f.resolve(&key("t1"), false).await.unwrap(),
            Owner::Peer(owner.clone())
        );
        assert_eq!(src.calls(), 2, "the parent turn was looked up");
        assert_eq!(f.resolve(&run, false).await.unwrap(), Owner::Gone);
        assert_eq!(src.calls(), 2, "the run's answer is cached under the run");
        f.forget(&format!("run:{}", run.agent_run.unwrap()));
        assert_eq!(f.resolve(&run, false).await.unwrap(), Owner::Peer(owner));
        assert_eq!(src.calls(), 3, "forget takes the run's key");
    }

    #[tokio::test]
    async fn forget_drops_the_entry() {
        let src = Fake::new(Some(peer()));
        let f = forwarder(&src);
        f.resolve(&key("t1"), false).await.unwrap();
        f.forget("t1");
        f.resolve(&key("t1"), false).await.unwrap();
        assert_eq!(src.calls(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_cache_entry_expires_after_30_seconds() {
        let src = Fake::new(Some(peer()));
        let f = forwarder(&src);
        f.resolve(&key("t1"), false).await.unwrap();
        tokio::time::advance(Duration::from_secs(29)).await;
        f.resolve(&key("t1"), false).await.unwrap();
        assert_eq!(src.calls(), 1, "29 s: a hit");
        tokio::time::advance(Duration::from_secs(2)).await;
        f.resolve(&key("t1"), false).await.unwrap();
        assert_eq!(src.calls(), 2, "31 s after the first lookup: a miss");
    }

    #[tokio::test]
    async fn fresh_true_bypasses_and_replaces_the_cache() {
        let first = peer();
        let src = Fake::new(Some(first.clone()));
        let f = forwarder(&src);
        f.resolve(&key("t1"), false).await.unwrap();
        let second = peer();
        src.say(Lookup::Peer(second.clone()));
        assert_eq!(
            f.resolve(&key("t1"), true).await.unwrap(),
            Owner::Peer(second.clone())
        );
        assert_eq!(src.calls(), 2);
        assert_eq!(
            f.resolve(&key("t1"), false).await.unwrap(),
            Owner::Peer(second)
        );
        assert_eq!(src.calls(), 2, "the fresh answer replaced the entry");
    }

    #[tokio::test]
    async fn a_lookup_naming_this_replica_is_here() {
        let src = Fake::new(None);
        let f = forwarder(&src);
        src.say(Lookup::Peer(PeerAddr {
            instance: f.me(),
            ..peer()
        }));
        assert_eq!(f.resolve(&key("t1"), false).await.unwrap(), Owner::Here);
    }

    #[tokio::test]
    async fn no_owner_is_gone_and_clears_the_entry() {
        let src = Fake::new(Some(peer()));
        let f = forwarder(&src);
        f.resolve(&key("t1"), false).await.unwrap();
        src.say(Lookup::NoLiveOwner);
        assert_eq!(f.resolve(&key("t1"), true).await.unwrap(), Owner::Gone);
        assert_eq!(f.resolve(&key("t1"), false).await.unwrap(), Owner::Gone);
        assert_eq!(src.calls(), 3, "a Gone answer is not cached");
    }

    #[tokio::test(start_paused = true)]
    async fn an_ended_turn_costs_one_lookup_per_30_seconds() {
        let src = Fake::new(None);
        src.say(Lookup::Ended);
        let f = forwarder(&src);
        for _ in 0..20 {
            assert_eq!(f.resolve(&key("t1"), false).await.unwrap(), Owner::Gone);
        }
        assert_eq!(src.calls(), 1, "an ended turn is served from the cache");
        tokio::time::advance(Duration::from_secs(29)).await;
        f.resolve(&key("t1"), false).await.unwrap();
        assert_eq!(src.calls(), 1, "29 s: still a hit");
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(f.resolve(&key("t1"), false).await.unwrap(), Owner::Gone);
        assert_eq!(src.calls(), 2, "31 s: one more lookup");
        assert_eq!(
            f.resolve(&key("t1"), true).await.unwrap(),
            Owner::Gone,
            "a fresh lookup still reads the source"
        );
        assert_eq!(src.calls(), 3);
    }

    #[tokio::test]
    async fn a_turn_with_no_live_owner_is_never_cached() {
        let src = Fake::new(None);
        let f = forwarder(&src);
        for n in 1..=5 {
            assert_eq!(f.resolve(&key("t1"), false).await.unwrap(), Owner::Gone);
            assert_eq!(src.calls(), n, "every call reads the source");
        }
        assert!(f.cache.lock().unwrap().is_empty());
        let p = peer();
        src.say(Lookup::Peer(p.clone()));
        assert_eq!(f.resolve(&key("t1"), false).await.unwrap(), Owner::Peer(p));
    }

    #[tokio::test]
    async fn a_fresh_lookup_that_finds_an_owner_replaces_an_ended_entry() {
        let src = Fake::new(None);
        src.say(Lookup::Ended);
        let f = forwarder(&src);
        f.resolve(&key("t1"), false).await.unwrap();
        let p = peer();
        src.say(Lookup::Peer(p.clone()));
        assert_eq!(
            f.resolve(&key("t1"), true).await.unwrap(),
            Owner::Peer(p.clone())
        );
        assert_eq!(f.resolve(&key("t1"), false).await.unwrap(), Owner::Peer(p));
    }

    #[tokio::test(start_paused = true)]
    async fn ten_waiting_calls_to_one_owner_cost_one_liveness_read_per_period() {
        let src = Fake::new(None);
        let gate = Arc::new(tokio::sync::Notify::new());
        *src.gate.lock().unwrap() = Some(gate.clone());
        let f = forwarder(&src);
        let owner = Uuid::new_v4();
        // Ten calls start while the first read is still in flight: they join it.
        let calls: Vec<_> = (0..10)
            .map(|_| {
                let f = f.clone();
                tokio::spawn(async move { f.owner_alive(owner).await })
            })
            .collect();
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert_eq!(src.alive_reads(), 1, "ten callers, one read in flight");
        assert!(calls.iter().all(|c| !c.is_finished()), "all wait on it");
        gate.notify_waiters();
        for c in calls {
            assert!(c.await.unwrap());
        }
        assert_eq!(src.alive_reads(), 1);
        *src.gate.lock().unwrap() = None;
        let ten = |f: Arc<Forwarder>| async move {
            futures::future::join_all((0..10).map(|_| f.owner_alive(owner))).await
        };
        tokio::time::advance(WATCH_EVERY - Duration::from_millis(1)).await;
        ten(f.clone()).await;
        assert_eq!(src.alive_reads(), 1, "inside the period: still one read");
        tokio::time::advance(Duration::from_millis(2)).await;
        ten(f.clone()).await;
        assert_eq!(src.alive_reads(), 2, "the next period reads once more");
    }

    #[tokio::test(start_paused = true)]
    async fn a_hung_liveness_read_times_out_as_alive_after_one_period() {
        let src = Fake::new(None);
        *src.gate.lock().unwrap() = Some(Arc::new(tokio::sync::Notify::new())); // never released
        *src.alive.lock().unwrap() = false;
        let f = forwarder(&src);
        let owner = Uuid::new_v4();
        let started = Instant::now();
        let all = futures::future::join_all((0..3).map(|_| f.owner_alive(owner))).await;
        assert!(all.into_iter().all(|a| a), "a timed-out read is alive");
        assert_eq!(started.elapsed(), WATCH_EVERY);
        assert_eq!(src.alive_reads(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_dead_owner_is_reported_dead_to_every_caller_of_the_period() {
        let src = Fake::new(None);
        *src.alive.lock().unwrap() = false;
        let f = forwarder(&src);
        let owner = Uuid::new_v4();
        let all = futures::future::join_all((0..4).map(|_| f.owner_alive(owner))).await;
        assert!(all.into_iter().all(|a| !a));
        assert_eq!(src.alive_reads(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn the_watch_map_is_bounded_at_64_instances() {
        let src = Fake::new(None);
        let f = forwarder(&src);
        let first = Uuid::new_v4();
        f.owner_alive(first).await;
        for _ in 0..WATCH_MAX_INSTANCES + 20 {
            tokio::time::advance(Duration::from_millis(1)).await;
            f.owner_alive(Uuid::new_v4()).await;
        }
        assert_eq!(f.watch.lock().unwrap().len(), WATCH_MAX_INSTANCES);
        assert!(
            !f.watch.lock().unwrap().contains_key(&first),
            "the oldest entry went first"
        );
    }

    #[tokio::test]
    async fn a_lookup_error_is_an_error_not_gone() {
        let src = Fake::new(None);
        *src.answer.lock().unwrap() = Err(anyhow::anyhow!("db down"));
        let f = forwarder(&src);
        assert!(f.resolve(&key("t1"), false).await.is_err());
    }

    #[tokio::test]
    async fn the_cache_is_bounded_at_4096_entries() {
        let src = Fake::new(Some(peer()));
        let f = forwarder(&src);
        for i in 0..OWNER_CACHE_MAX + 10 {
            f.resolve(&key(&format!("t{i}")), false).await.unwrap();
        }
        assert_eq!(f.cache.lock().unwrap().len(), OWNER_CACHE_MAX);
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(
                HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    #[test]
    fn passthrough_headers_keeps_the_credential_headers_and_adds_no_authorization() {
        let incoming = headers(&[
            ("x-kubeclaw-delegation", "d"),
            ("x-api-key", "k"),
            ("x-kubeclaw-token", "t"),
            ("content-type", "application/json"),
            ("anthropic-version", "2023-06-01"),
        ]);
        let out = passthrough_headers(&incoming);
        assert_eq!(out, incoming);
        assert!(out.get("authorization").is_none());
        let with = passthrough_headers(&headers(&[("authorization", "Bearer x")]));
        assert_eq!(
            with.get("authorization").unwrap(),
            "Bearer x",
            "the caller's own value is kept, never invented"
        );
    }

    #[test]
    fn addressed_elsewhere_is_false_only_for_no_header_or_this_instance() {
        let me = Uuid::new_v4();
        assert!(!addressed_elsewhere(&HeaderMap::new(), me));
        let named = |v: &str| headers(&[(FORWARD_TO_HEADER, v)]);
        assert!(!addressed_elsewhere(&named(&me.to_string()), me));
        assert!(addressed_elsewhere(&named(&Uuid::new_v4().to_string()), me));
        assert!(addressed_elsewhere(&named("not-a-uuid"), me));
        assert!(addressed_elsewhere(&named(""), me));
        let mut two = named(&me.to_string());
        two.append(FORWARD_TO_HEADER, me.to_string().parse().unwrap());
        assert!(addressed_elsewhere(&two, me), "two values are ambiguous");
    }

    #[test]
    fn passthrough_headers_drops_hop_by_hop_host_and_content_length() {
        let incoming = headers(&[
            ("connection", "keep-alive"),
            ("keep-alive", "timeout=5"),
            ("proxy-authorization", "x"),
            ("proxy-connection", "x"),
            ("te", "trailers"),
            ("trailer", "x"),
            ("transfer-encoding", "chunked"),
            ("upgrade", "websocket"),
            ("host", "gateway"),
            ("content-length", "3"),
            ("x-api-key", "k"),
        ]);
        let out = passthrough_headers(&incoming);
        assert_eq!(out.len(), 1);
        assert_eq!(out.get("x-api-key").unwrap(), "k");
    }

    #[tokio::test]
    async fn refusals_render_both_error_shapes_and_start_their_message_with_the_code() {
        async fn json(r: Response) -> (StatusCode, serde_json::Value) {
            let status = r.status();
            let b = axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap();
            (status, serde_json::from_slice(&b).unwrap())
        }
        let (s, v) = json(not_owner(ErrorShape::Anthropic)).await;
        assert_eq!(s, StatusCode::MISDIRECTED_REQUEST);
        assert_eq!(v["type"], "error");
        assert!(v["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("not_owner: "));
        assert!(v["error"]["type"].is_string());
        let (s, v) = json(not_owner(ErrorShape::OpenAi)).await;
        assert_eq!(s, StatusCode::MISDIRECTED_REQUEST);
        assert_eq!(v["error"]["code"], "not_owner");
        assert!(v["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("not_owner: "));
        let (s, v) = json(owner_unavailable(ErrorShape::Anthropic)).await;
        assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
        assert!(v["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("owner_unavailable: "));
        let (s, v) = json(owner_unavailable(ErrorShape::OpenAi)).await;
        assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(v["error"]["code"], "owner_unavailable");
        assert_eq!(v["error"]["type"], "server_error");
    }

    #[test]
    fn the_default_connect_timeout_is_two_seconds() {
        assert_eq!(
            crate::config::parse_peer_connect(None).unwrap(),
            Duration::from_secs(2)
        );
        let src = Fake::new(None);
        assert_eq!(forwarder(&src).connect_timeout(), Duration::from_secs(2));
    }
}
