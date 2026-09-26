//! `POST /admin/channel-tokens` (B5): the ONE route that mints every
//! channel adapter token, brokered or local alike. Replaces piece A's
//! `tunnel_routes.rs`/`POST /admin/tunnel-tokens`, which minted only
//! TYP_TUNNEL for a local channel; this route reads the manifest's
//! `credential_mode` to decide which of `KeyRing::mint`/`mint_tunnel` to
//! call (B5), and enforces the manifest's `allowed_entries` as the
//! authorization boundary (B8) on top of a mint-time freshness re-check
//! against the live catalog (B9), reusing `validation::unknown_allowed_
//! entries`/`validation::mode_mismatched_allowed_entries` -- the SAME two
//! functions B4's registration gate runs -- rather than a second,
//! independent copy of the kind-vs-mode check.
//!
//! No escalation/dominance check: same ruling as piece A's tunnel route
//! (this route names no target principal to dominate), gated purely by
//! `require_admin_grant(.., "admin:channel-tokens")`.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use kubeclaw_broker::CredentialId;
use kubeclaw_store::registry;
use serde::{Deserialize, Serialize};

use super::validation;
use super::{authenticated_principal, require_admin_grant, AdminJson, AdminState};

/// ponytail: fixed ceilings, not configurable per install -- same reasoning
/// and same upgrade path piece A's tunnel route recorded for these two
/// constants.
const MAX_CHANNEL_TOKEN_TTL_SECS: u64 = 86_400;
const MAX_CHANNEL_TOKEN_ENTRIES: usize = 64;

fn default_ttl_secs() -> u64 {
    MAX_CHANNEL_TOKEN_TTL_SECS
}

#[derive(Debug, Deserialize)]
pub(crate) struct MintChannelTokenRequest {
    channel_type: String,
    /// B8: omitted means "every entry in allowed_entries"; given means
    /// exactly these, which must be a non-empty subset of allowed_entries.
    #[serde(default)]
    entries: Option<Vec<String>>,
    workload: String,
    principal: String,
    #[serde(default = "default_ttl_secs")]
    ttl_secs: u64,
}

#[derive(Serialize)]
pub(crate) struct MintChannelTokenResponse {
    token: String,
}

pub async fn mint_channel_token_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    AdminJson(body): AdminJson<MintChannelTokenRequest>,
) -> Result<Json<MintChannelTokenResponse>, (StatusCode, String)> {
    let admin = authenticated_principal(&state, &headers)
        .await
        .map_err(|s| (s, String::new()))?;
    require_admin_grant(state.policy.as_ref(), admin, "admin:channel-tokens")
        .await
        .map_err(|s| (s, String::new()))?;

    // Bound the request shape before touching the database or the keyring
    // -- same reasoning as piece A's tunnel route: `ttl_secs`/`entries` are
    // both attacker-controlled and must never reach the keyring unbounded.
    if body.ttl_secs == 0 || body.ttl_secs > MAX_CHANNEL_TOKEN_TTL_SECS {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "ttl_secs must be between 1 and {MAX_CHANNEL_TOKEN_TTL_SECS} inclusive, got {}",
                body.ttl_secs
            ),
        ));
    }
    if let Some(entries) = &body.entries {
        if entries.is_empty() {
            return Err((
                StatusCode::BAD_REQUEST,
                "entries must not be an empty list -- omit the field entirely to mint the whole allow-list".to_string(),
            ));
        }
        if entries.len() > MAX_CHANNEL_TOKEN_ENTRIES {
            return Err((
                StatusCode::BAD_REQUEST,
                format!(
                    "entries: at most {MAX_CHANNEL_TOKEN_ENTRIES} allowed, got {}",
                    entries.len()
                ),
            ));
        }
        // Duplicates are rejected, not silently deduped: an operator naming
        // the same entry id twice almost certainly made a mistake, and a
        // loud 400 is a safer failure mode than silently minting a token
        // for a set the caller didn't literally ask for.
        let mut seen = HashSet::with_capacity(entries.len());
        for id in entries {
            if !seen.insert(id.as_str()) {
                return Err((
                    StatusCode::BAD_REQUEST,
                    format!("entries must not contain a duplicate id: {id:?}"),
                ));
            }
        }
    }

    let manifest = registry::get_channel(&state.pool, &body.channel_type)
        .await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, String::new()))?
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                format!("no such channel type: {:?}", body.channel_type),
            )
        })?;

    // B8: entries given -> must be a non-empty subset of allowed_entries;
    // omitted -> every entry in allowed_entries. This is the AUTHORIZATION
    // boundary; B9's catalog re-check below is a separate FRESHNESS
    // boundary over the same effective list.
    let requested: Vec<String> = match body.entries {
        Some(entries) => {
            let outside: Vec<&String> = entries
                .iter()
                .filter(|id| !manifest.allowed_entries.contains(id))
                .collect();
            if !outside.is_empty() {
                return Err((
                    StatusCode::BAD_REQUEST,
                    format!(
                        "entries naming an id outside {:?}'s allowed_entries: {outside:?}",
                        body.channel_type
                    ),
                ));
            }
            entries
        }
        None => manifest.allowed_entries.clone(),
    };
    if requested.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "channel type {:?} has an empty allowed_entries -- nothing to mint (re-PUT it with a real allow-list first)",
                body.channel_type
            ),
        ));
    }

    // B9: re-check the effective entry list against the CURRENT catalog --
    // it may have drifted since this manifest was registered. Reuses the
    // SAME two validators B4's registration gate runs (Controller ruling:
    // no second, route-local copy of the kind-vs-mode check). Any failure
    // (unknown id, or kind now mismatching credential_mode) refuses the
    // whole request, never a partial mint.
    let unknown = validation::unknown_allowed_entries(&requested, &state.catalog);
    let mismatched = validation::mode_mismatched_allowed_entries(
        &requested,
        &manifest.credential_mode,
        &state.catalog,
    );
    if !unknown.is_empty() || !mismatched.is_empty() {
        tracing::debug!(
            admin = %admin.0, channel_type = ?body.channel_type, unknown = ?unknown, mismatched = ?mismatched,
            "admin channel-token mint refused: entry unknown or mismatched against the live catalog"
        );
        let mut bad: Vec<String> = unknown;
        bad.extend(mismatched);
        return Err((
            StatusCode::BAD_REQUEST,
            format!("entries unknown to, or mismatched against, the current catalog: {bad:?}"),
        ));
    }

    let creds: Vec<CredentialId> = requested
        .iter()
        .map(|id| CredentialId(id.clone()))
        .collect();
    let ttl = Duration::from_secs(body.ttl_secs);
    let token = match manifest.credential_mode.as_str() {
        "local" => state
            .keyring
            .mint_tunnel(&body.workload, &body.principal, &creds, ttl),
        _ => state
            .keyring
            .mint(&body.workload, &body.principal, &creds, ttl),
    }
    .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, String::new()))?;

    // (never log `token` itself -- it is a bearer credential.)
    tracing::info!(
        admin = %admin.0, channel_type = ?body.channel_type, entries = ?requested,
        workload = ?body.workload, "admin channel-token minted"
    );
    Ok(Json(MintChannelTokenResponse { token }))
}
