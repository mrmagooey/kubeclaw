//! The decision module: every per-request decision of the Rust plane behind one `decide` function returning a
//! `Verdict`. Static, public and dynamic path routes and every CONNECT kind are migrated; the other modes answer an internal error until their task.

use axum::http::StatusCode;

use crate::egress_report::Reason;
use crate::proxy::AppState;

pub(crate) mod address;
mod connect;
mod dynamic;
mod headers;
mod meta;
mod path;
mod pinned;
mod public;
pub(crate) mod stamp;
#[cfg(any(test, feature = "test-support"))]
pub mod testkit;
pub(crate) mod token;
mod verdict;

pub use headers::removal_list;
pub use meta::{Mode, RequestMeta};
pub use pinned::{PinGuard, PinnedResolver};
pub use verdict::{
    Allow, AuditCtx, CapKind, CapSlot, Deny, DenyBody, DynamicAudit, Route, Scheme, TimeoutClass,
    Verdict,
};

/// What a decision reads: the broker state.
pub struct DecisionCtx<'a>(pub &'a AppState);

impl<'a> DecisionCtx<'a> {
    pub fn new(state: &'a AppState) -> Self {
        DecisionCtx(state)
    }
}

/// The single entry point. WebSocket is not migrated yet and answers an internal error.
pub async fn decide(ctx: &DecisionCtx<'_>, meta: RequestMeta) -> Verdict {
    match meta.mode {
        Mode::Path => decide_path(ctx, &meta).await,
        Mode::Connect if connect::names_tunnel_entry(ctx, &meta.target) => {
            connect::tunnel(ctx, &meta).await
        }
        Mode::Connect => connect::public_or_tcp(ctx, &meta).await,
        Mode::WebSocket => internal_error(),
    }
}

fn internal_error() -> Verdict {
    Verdict::Deny(Deny::text(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal error",
        Reason::UpstreamError,
    ))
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
