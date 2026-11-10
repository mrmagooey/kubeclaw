//! `GET /admin/registry/capabilities/:name/tools` (docs/specs/2026-11-09-v2-capability-tools.md section 8): the surface the health prober
//! last recorded for a capability, as the probe identity listed it. An admin view only: never used for enforcement.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use kubeclaw_policy::Verb;
use kubeclaw_store::capability_health::ToolSurfaceRow;
use kubeclaw_store::registry;

use super::error::AdminError;
use super::{authenticated_principal, require_admin_grant, AdminState};
use crate::capability::tool_policy::ToolSurface;

fn rfc3339(t: chrono::DateTime<chrono::Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// The response body. No row or no surface is the empty shape; a stored value that no longer parses is logged and served empty
/// (an advisory view must not 500). `checked_at` is the health row's `last_ok_at`: advisory, and it may be set while the surface is
/// null or older.
pub(super) fn tool_surface_view(row: Option<ToolSurfaceRow>) -> serde_json::Value {
    let Some(row) = row else {
        return serde_json::json!({"checked_at": null, "changed_at": null, "partial": false, "tools": []});
    };
    let surface: ToolSurface = match row.tool_surface {
        None => ToolSurface::default(),
        Some(v) => serde_json::from_value(v).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "stored capability tool surface is malformed; serving it empty");
            ToolSurface::default()
        }),
    };
    serde_json::json!({
        "checked_at": row.last_ok_at.map(rfc3339),
        "changed_at": row.changed_at.map(rfc3339),
        "partial": surface.partial,
        "tools": surface.tools,
    })
}

pub async fn get_capability_tools_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, "admin:capabilities", Verb::Read).await?;
    registry::get_capability(&state.pool, &name)
        .await
        .map_err(|_| AdminError::internal())?
        .ok_or_else(|| AdminError::not_found(format!("no capability named `{name}`")))?;
    let row = kubeclaw_store::capability_health::get_tool_surface(&state.pool, &name)
        .await
        .map_err(|_| AdminError::internal())?;
    Ok(Json(tool_surface_view(row)))
}
