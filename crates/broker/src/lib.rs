//! kubeclaw-broker: the credential broker. The only component in the
//! system that ever holds a plaintext secret (spec §5).

use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::extract::Request;
use axum::response::Response;
use axum::Router;
use tower::{Service, ServiceExt};

pub mod body_budget;
pub mod body_read;
pub mod catalog;
pub mod connect;
pub mod decision;
pub mod dns_filter;
pub mod dynamic;
pub mod egress_report;
pub mod envoy;
pub mod internal;
pub mod job_registry;
pub mod metrics;
pub mod peer_token;
pub mod position;
pub mod proxy;
pub mod public;
pub mod scope;
pub mod secrets;
pub mod serve;
pub mod service_policy;
pub mod shutdown;
pub mod token;
pub mod websocket;

pub use catalog::{
    Catalog, CatalogEntry, CredentialId, CredentialPosition, Destination, PublicError,
    PublicPolicy, RangeError, SecretRef, ServableCatalog, TcpError, TcpPolicy, UpstreamScheme,
};
pub use dns_filter::cluster_local_service_parts;
pub use dynamic::DynamicEgress;
pub use internal::{
    build_internal_router, InternalSecretWrite, InternalSecretWriteResponse, InternalState,
    INTERNAL_TOKEN_HEADER,
};
pub use proxy::{build_router, AppState};
pub use public::PublicEgress;
pub use scope::{ScopeClaim, ScopeError, TargetScope};
pub use secrets::{
    CachedSecretStore, ExternalRef, FileSecretStore, HostBinding, SecretBackendKind, SecretError,
    SecretLocator, SecretOwner, SecretStore, StoredSecret,
};
pub use service_policy::ServicePolicy;
pub use token::{
    secret_admin_op_hash, within_token_budget, BrokerJobQueryClaims, BrokerJobQueryVerify, Claims,
    DelegationClaims, DelegationMode, ExportAnchorClaim, ExportReadClaims, GroupClaim,
    IdentityClaims, IdentityClaimsTooLarge, JobTokenKind, KeyRing, PrincipalClaims,
    ScopedTokenTooLarge, SecretAdminClaims, SecretAdminVerify, ServicePosition, SvcDescriptor,
    SvcSecret, TaskScopeClaim, VerifyingKeyRing, BROKER_INTERNAL_AUDIENCE,
    BROKER_JOB_QUERY_AUDIENCE, BROKER_JOB_QUERY_TTL_SECS, EXPORT_AUDIENCE,
    EXPORT_READ_MAX_LIFETIME_SECS, GATEWAY_AUDIENCE, IDENTITY_CLAIMS_TOO_LARGE, LIFECYCLE_PURPOSE,
    LIFECYCLE_SUBJECT, MAX_SVC_DESCRIPTORS, PROBE_PURPOSE, PROBE_SUBJECT, SCOPED_TOKEN_MAX_BYTES,
    SERVICE_TOKEN_MAX_TTL, TASK_EVENT_PURPOSE, TYP_BROKER, TYP_BROKER_JOB, TYP_BROKER_JOB_QUERY,
    TYP_BROKER_SCOPED, TYP_DELEGATION, TYP_DELEGATION_SCOPED, TYP_EXPORT_READ, TYP_IDENTITY,
    TYP_SECRET_ADMIN, TYP_TUNNEL, USER_CREDENTIAL_TTL,
};
pub use websocket::production_client_config;

/// Every limit the Rust data plane applies to a request, per process. `Default` is the shipped value of each.
#[derive(Clone, Debug)]
pub struct Limits {
    /// The global body budget, in KiB.
    pub budget_kib: u32,
    /// The most of the budget one identity may hold, in KiB.
    pub share_kib: u32,
    /// What a body of unknown length reserves, in KiB.
    pub chunked_reserve_kib: u32,
    /// The largest request body read, in bytes.
    pub body_max_bytes: usize,
    /// The total time allowed to read one body.
    pub body_deadline: Duration,
    /// The slowest accepted body transfer rate.
    pub rate_floor_bytes_per_s: u64,
    /// How long a body transfer runs before the rate floor applies.
    pub rate_floor_after: Duration,
    /// The time a connection has to send its request headers.
    pub header_timeout: Duration,
    /// How long an idle connection is kept.
    pub idle_timeout: Duration,
    /// The most connections served at once.
    pub conn_cap: usize,
    /// The most connections served at once for one peer IP address.
    pub peer_cap: usize,
    /// How often an HTTP/2 connection is pinged to find a vanished peer.
    pub h2_keepalive_interval: Duration,
    /// How long an HTTP/2 ping may go unanswered before the connection is closed.
    pub h2_keepalive_timeout: Duration,
    /// The most concurrent streams one HTTP/2 connection may open.
    pub h2_max_streams: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            budget_kib: 196_608,
            share_kib: 32_768,
            chunked_reserve_kib: 8_192,
            body_max_bytes: proxy::PROXY_MAX_BODY_BYTES,
            body_deadline: Duration::from_secs(60),
            rate_floor_bytes_per_s: 65_536,
            rate_floor_after: Duration::from_secs(5),
            header_timeout: Duration::from_secs(10),
            idle_timeout: Duration::from_secs(60),
            conn_cap: 4096,
            peer_cap: 512,
            h2_keepalive_interval: Duration::from_secs(20),
            h2_keepalive_timeout: Duration::from_secs(10),
            h2_max_streams: 64,
        }
    }
}

/// T1/T15: the broker's real, top-level request dispatch on the 8443
/// listener -- a hand-rolled `tower::Service`, not an axum route, so that a
/// CONNECT request is branched off *before* axum's `Router` (and therefore
/// its extractor stack) ever sees it. `proxy_handler` reads the request
/// body to the end (after its header-only decision); once that has happened `hyper::upgrade::on` can never
/// fire, because the upgrade must be taken from the request the
/// connection driver hands out, before any extractor has consumed it. The
/// same reasoning applies to a WebSocket upgrade handshake, D3,
/// `websocket.rs`.
///
/// This is axum's own http-proxy example pattern: a `tower::Service` built
/// from a CONNECT/non-CONNECT branch, wrapping the existing, unmodified
/// `Router` for every other request via `router.oneshot(req)` rather than
/// reimplementing any of its routing, streaming, or body handling.
///
/// A plain struct implementing `Service` by hand, not `tower::service_fn`
/// wrapped in a return-position `impl Trait`: the latter would need to
/// leave this function's `Future` associated type unnamed, and every
/// caller of `broker_service` (the binary, and `connect::spawn_test_broker`)
/// hands the result straight to `axum::serve` via `tower::make::Shared`,
/// which requires `S::Future: Send` -- provable for a concrete, named
/// future (`Pin<Box<dyn Future<...> + Send>>`) with far less risk than
/// relying on auto-trait leakage through an unnamed opaque type.
#[derive(Clone)]
pub struct BrokerService {
    state: Arc<proxy::AppState>,
    router: Router,
    peer: Option<SocketAddr>,
}

/// The remote address of the connection a request arrived on, as the Rust plane saw it on the socket. It is
/// attached to each request as an extension by the service `broker_make_service` builds and is never derived from
/// a header: `X-Forwarded-For`, `Forwarded` and `X-Real-IP` are never read for a decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerAddr(pub SocketAddr);

impl Service<Request> for BrokerService {
    type Response = Response;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Response, Infallible>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, mut req: Request) -> Self::Future {
        // Whatever a caller put there, the extension is the connection's own address or absent.
        req.extensions_mut().remove::<PeerAddr>();
        if let Some(peer) = self.peer {
            req.extensions_mut().insert(PeerAddr(peer));
        }
        let state = self.state.clone();
        let router = self.router.clone();
        Box::pin(async move {
            if connect::is_connect(&req) {
                Ok(connect::handle(state, req).await)
            } else if websocket::is_websocket_upgrade(&req) {
                Ok(websocket::handle(state, req).await)
            } else {
                let resp = router.oneshot(req).await;
                Ok(resp.unwrap_or_else(|err: Infallible| match err {}))
            }
        })
    }
}

/// Builds the `BrokerService` `axum::serve` drives on the 8443 listener.
/// Callers wrap the result in `tower::make::Shared` to satisfy
/// `axum::serve`'s `MakeService` requirement -- both the shipped binary
/// (`kubeclaw-broker.rs`'s `main()`) and the integration-test harness
/// (`connect::spawn_test_broker`) do this identically, so the tests
/// exercise the exact same dispatch the production binary runs.
/// The service has no peer (`None`): for callers that never bind a Job to an address.
pub fn broker_service(state: Arc<proxy::AppState>, router: Router) -> BrokerService {
    BrokerService {
        state,
        router,
        peer: None,
    }
}

/// The `MakeService` `axum::serve` takes: one `BrokerService` per accepted connection, carrying that connection's
/// remote address so the handlers can record the peer.
#[derive(Clone)]
pub struct BrokerMakeService {
    state: Arc<proxy::AppState>,
    router: Router,
}

/// Serves through this instead of `tower::make::Shared::new(broker_service(..))` wherever the peer matters.
pub fn broker_make_service(state: Arc<proxy::AppState>, router: Router) -> BrokerMakeService {
    BrokerMakeService { state, router }
}

impl Service<axum::serve::IncomingStream<'_>> for BrokerMakeService {
    type Response = BrokerService;
    type Error = Infallible;
    type Future = std::future::Ready<Result<BrokerService, Infallible>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, stream: axum::serve::IncomingStream<'_>) -> Self::Future {
        std::future::ready(Ok(BrokerService {
            state: self.state.clone(),
            router: self.router.clone(),
            peer: Some(stream.remote_addr()),
        }))
    }
}
