//! What the delegated event streams (`/v1/delegated/approvals/events`, `/v1/delegated/activity/events`) share
//! (docs/specs/2026-12-05-v2-delegated-access.md D5, D13): the session re-check at every keepalive and the SSE frame helpers.
//!
//! A delegated stream is checked twice over its life: the CREDENTIAL at every keepalive (a login session that ended or a disabled
//! user closes the stream, as on the owner streams) and the GRANT before each event it would deliver and at every keepalive, through
//! `crate::delegation`. A revoked or expired grant therefore stops delivery at the next event without ending the connection.

#![allow(clippy::result_large_err)]

use std::collections::{HashMap, HashSet};

use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::Event;
use kubeclaw_store::PrincipalId;
use serde_json::Value;
use uuid::Uuid;

use super::{authenticated_principal_with_kind, AdminError, AdminState};
use crate::delegation::{self, Target};

/// The caller of a stream re-authenticated from its request headers: a login session only (D5).
pub(crate) async fn session_check(
    state: &AdminState,
    headers: &HeaderMap,
) -> Result<PrincipalId, AdminError> {
    let (principal, credential) = authenticated_principal_with_kind(state, headers).await?;
    delegation::check_session(principal, &credential)
}

/// A frame with an event name and a JSON body.
pub(crate) fn sse_event(name: &str, data: &Value) -> Event {
    Event::default().event(name).data(data.to_string())
}

/// Seconds a client is told to wait before it opens another stream at its cap.
const STREAM_RETRY_AFTER_SECS: u32 = 5;

/// 429 for a caller at its stream cap (convention 10): with `Retry-After`. The one constructor of the owner and delegated streams.
pub(crate) fn too_many_streams(what: &str) -> AdminError {
    AdminError::new(
        StatusCode::TOO_MANY_REQUESTS,
        "too_many_streams",
        format!("too many {what} event streams are open"),
    )
    .with_retry_after(STREAM_RETRY_AFTER_SECS)
}

/// The owners a stream may consider, with their labels: the targets of any active grant of the caller (the cheap pre-filter; the grant
/// for the stream's scope is still checked per event).
#[derive(Default)]
pub(crate) struct Candidates {
    pub labels: HashMap<Uuid, Value>,
}

impl Candidates {
    pub(crate) fn of(targets: &[Target]) -> Candidates {
        Candidates {
            labels: delegation::labels(targets),
        }
    }

    pub(crate) fn owners(&self) -> HashSet<Uuid> {
        self.labels.keys().copied().collect()
    }

    pub(crate) fn knows(&self, owner: Uuid) -> bool {
        self.labels.contains_key(&owner)
    }
}
