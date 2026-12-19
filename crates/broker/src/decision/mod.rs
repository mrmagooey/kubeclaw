//! The decision module: every per-request decision of the Rust plane behind one `decide` function returning a
//! `Verdict`. Task 1 introduces only the types; no handler calls `decide` yet.

use axum::http::StatusCode;

use crate::egress_report::Reason;
use crate::proxy::AppState;

mod meta;
mod pinned;
#[cfg(any(test, feature = "test-support"))]
pub mod testkit;
mod verdict;

pub use meta::{Mode, RequestMeta};
pub use pinned::{PinGuard, PinnedResolver};
pub use verdict::{
    Allow, AuditCtx, CapKind, CapSlot, Deny, DenyBody, Route, Scheme, TimeoutClass, Verdict,
};

/// What a decision reads: the broker state.
pub struct DecisionCtx<'a>(pub &'a AppState);

impl<'a> DecisionCtx<'a> {
    pub fn new(state: &'a AppState) -> Self {
        DecisionCtx(state)
    }
}

/// The single entry point. Modes not migrated yet answer an internal error.
pub async fn decide(_ctx: &DecisionCtx<'_>, meta: RequestMeta) -> Verdict {
    match meta.mode {
        Mode::Path | Mode::Connect | Mode::WebSocket => Verdict::Deny(Deny::text(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal error",
            Reason::UpstreamError,
        )),
    }
}
