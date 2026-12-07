//! `GET /admin/retention/conversations/preview` (docs/specs/2026-12-01-v2-data-governance.md 6.5). Grant `admin:conversations` (read).
//! The count is an UPPER BOUND of what the next retention pass erases: the pass also skips busy conversations, open approvals,
//! running tasks, non-terminal agent runs and live schedules.

// `AdminError` is large; same allow as the rest of the admin surface's new routes.
#![allow(clippy::result_large_err)]

use std::sync::Arc;

use axum::extract::State;
use axum::Json;
use kubeclaw_store::conversation::{self, Scope};
use serde::Deserialize;

use super::access::Authed;
use super::error::AdminError;
use super::strict::StrictQuery;
use super::timefmt;
use super::AdminState;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PreviewQuery {
    days: Option<u32>,
    channel_instance: Option<String>,
}

pub async fn preview_conversations_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    StrictQuery(q): StrictQuery<PreviewQuery>,
) -> Result<Json<serde_json::Value>, AdminError> {
    let internal = |e: &dyn std::fmt::Display| {
        tracing::error!(error = %format!("{e}"), "admin retention preview failed");
        AdminError::internal()
    };
    if let Some(d) = q.days {
        if !(1..=3650).contains(&d) {
            return Err(AdminError::bad_request(
                "invalid_days",
                "days must be an integer between 1 and 3650",
            )
            .with_field("days"));
        }
    }
    if let Some(instance) = q.channel_instance.as_deref() {
        let exists = kubeclaw_store::registry::channel_instance_exists(&state.pool, instance)
            .await
            .map_err(|e| internal(&e))?;
        if !exists {
            return Err(
                AdminError::not_found("no such channel instance").with_field("channel_instance")
            );
        }
    }
    let instance = q.channel_instance.as_deref();
    let scope = match q.days {
        Some(d) => Scope::Days(d as i32, instance),
        None => Scope::Policy(instance),
    };
    let default = i32::try_from(state.conversation_retention_days).unwrap_or(i32::MAX);
    let c = conversation::idle_counts(&state.pool, default, scope)
        .await
        .map_err(|e| internal(&e))?;
    Ok(Json(serde_json::json!({
        "days": q.days,
        "channel_instance": q.channel_instance,
        "total": c.total,
        "held": c.held,
        "would_delete": c.total - c.held,
        "oldest_last_activity": timefmt::value(c.oldest),
        "newest_last_activity": timefmt::value(c.newest),
        "upper_bound": true,
    })))
}

/// The declaration of this route.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    vec![doc(
        "GET",
        "/admin/retention/conversations/preview",
        "How many conversations a retention sweep would delete now (a report; an upper bound).",
        "conversations",
    )
    .query(
        "days",
        int_range(1, 3650),
        "Idle days to preview (default: the instance's or the deployment's policy).",
    )
    .query("channel_instance", string(), "Only this channel instance.")
    .ok(200, r("RetentionPreview"))
    .errors(&["invalid_days"])]
}
