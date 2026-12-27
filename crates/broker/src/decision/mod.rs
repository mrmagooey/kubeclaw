//! The decision module: every per-request decision of the Rust plane behind one `decide` function returning a
//! `Verdict`. Every request mode is migrated: the static, public and dynamic path routes, every CONNECT kind and WebSocket.

use axum::http::StatusCode;

use crate::egress_report::Reason;
use crate::proxy::AppState;

pub(crate) mod address;
mod cluster;
mod connect;
mod dynamic;
mod headers;
pub mod job;
mod meta;
mod path;
mod pinned;
mod public;
pub(crate) mod requests;
pub(crate) mod scope;
pub(crate) mod stamp;
#[cfg(any(test, feature = "test-support"))]
pub mod testkit;
pub mod timeouts;
pub(crate) mod token;
mod verdict;
#[cfg(test)]
pub(crate) use verdict::sample_allow;
mod websocket;

pub use cluster::Cluster;
pub(crate) use job::recheck_job;
pub use job::{BindingMode, JobGate, JobRef};
#[cfg(any(test, feature = "test-support"))]
pub use meta::PEER_PROBE;
pub(crate) use meta::{capture_peer, peer_of, probe_peer};
pub use meta::{is_websocket_handshake, Mode, RequestMeta};
pub use pinned::{PinGuard, PinnedResolver};
pub use verdict::{
    Allow, AuditCtx, CapKind, CapSlot, Deny, DenyBody, DynamicAudit, Route, Scheme, TimeoutClass,
    Verdict,
};

/// The refusal metrics are process-global: every test that refuses for the task scope or a request rule (or asserts an exact
/// delta of those counters) holds this, whatever module it lives in.
#[cfg(test)]
pub(crate) static REFUSAL_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The pod-binding and job-token refusal counters are process-global too: every test that builds a real job gate (or
/// asserts a delta of those counters) holds this, whatever module it lives in.
#[cfg(test)]
pub(crate) static JOB_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// What a decision reads: the broker state.
pub struct DecisionCtx<'a>(pub &'a AppState);

impl<'a> DecisionCtx<'a> {
    pub fn new(state: &'a AppState) -> Self {
        DecisionCtx(state)
    }
}

/// The single entry point.
pub async fn decide(ctx: &DecisionCtx<'_>, meta: RequestMeta) -> Verdict {
    match meta.mode {
        Mode::Path => decide_path(ctx, &meta).await,
        Mode::Connect if connect::names_tunnel_entry(ctx, &meta.target) => {
            connect::tunnel(ctx, &meta).await
        }
        Mode::Connect => connect::public_or_tcp(ctx, &meta).await,
        Mode::WebSocket => websocket::decide_websocket(ctx, &meta).await,
    }
}

/// `Mode::Path`: the catalog route, then the entry's destination kind.
async fn decide_path(ctx: &DecisionCtx<'_>, meta: &RequestMeta) -> Verdict {
    let path = meta.target.split('?').next().unwrap_or("");
    if crate::dynamic::is_dynamic_path(path) {
        return dynamic::decide_dynamic(ctx, meta).await;
    }
    let Some((entry, upstream_path)) = ctx.0.catalog.route(path) else {
        return Verdict::Deny(Deny::text(
            StatusCode::NOT_FOUND,
            "no catalog entry for this path",
            Reason::NotAdmitted,
        ));
    };
    match entry.destination {
        crate::catalog::Destination::Public { .. } => {
            public::decide_public(ctx, meta, entry, upstream_path).await
        }
        _ => path::decide_static(ctx, meta, entry, upstream_path).await,
    }
}

/// The metrics label for the entry a path resolves to: a catalog entry id (static `Catalog::route`), `dynamic` for a
/// `/s/<uuid>` request, else `none`. Never request-supplied text.
pub(crate) fn path_entry_label(state: &AppState, path: &str) -> String {
    if crate::dynamic::is_dynamic_path(path) {
        return crate::metrics::ENTRY_DYNAMIC.to_string();
    }
    state.catalog.route(path).map_or_else(
        || crate::metrics::ENTRY_NONE.to_string(),
        |(entry, _)| entry.id.clone(),
    )
}

/// The `entry` label of `kubeclaw_broker_requests_total` for one decided request, the same label the Rust handlers
/// record. An Allow names its entry (`audit.entry_label`). A Deny names the entry it chose when it says so (a capped
/// public or tcp CONNECT); otherwise a CONNECT naming a tunnel entry is labelled with that entry, a path or WebSocket
/// request with the entry its path routes to (`dynamic` for `/s/<uuid>`, `none` for no route), and anything else
/// `none`. Never request-supplied text.
pub fn metrics_entry(ctx: &DecisionCtx<'_>, meta: &RequestMeta, v: &Verdict) -> String {
    match v {
        Verdict::Allow(allow) => allow.audit.entry_label.clone(),
        Verdict::Deny(deny) => deny.entry_label.clone().unwrap_or_else(|| match meta.mode {
            Mode::Path | Mode::WebSocket => {
                path_entry_label(ctx.0, meta.target.split('?').next().unwrap_or(""))
            }
            Mode::Connect => connect::tunnel_entry_id(ctx, &meta.target)
                .unwrap_or_else(|| crate::metrics::ENTRY_NONE.to_string()),
        }),
    }
}
