//! `POST /admin/tunnel-tokens` (T18): the coordinator's first real reader
//! of `channel_manifest.credential_mode`. Enforces three rules over the
//! whole request before minting anything:
//! (i) `channel_type` must declare `credential_mode = 'local'`;
//! (ii) every named entry must be a `Destination::Tunnel` catalog entry --
//!      never a `Host`/`Range` (credentialled) entry;
//! (iii) follows structurally from (ii): a request naming even one
//!      credentialled entry alongside a tunnel entry fails whole, same as
//!      registering only credentialled entries would.
//! No escalation/dominance check: this route names no target principal to
//! dominate, gated purely by the existing per-kind `require_admin_grant`
//! shape every other cycle-1 registry write uses.
//!
//! Sibling submodule of `admin::mod`, same as `registry_routes.rs` --
//! reaches `authenticated_principal`/`require_admin_grant`/`AdminJson`
//! directly.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use kubeclaw_broker::{CredentialId, Destination};
use kubeclaw_store::registry;
use serde::{Deserialize, Serialize};

use super::{authenticated_principal, require_admin_grant, AdminJson, AdminState};

/// ponytail: fixed ceilings, not configurable per install. Upgrade path if a
/// real deployment ever needs a longer-lived or larger-fanout tunnel token:
/// promote both to a coordinator config value instead of a compile-time
/// const.
const MAX_TUNNEL_TOKEN_TTL_SECS: u64 = 86_400;
const MAX_TUNNEL_TOKEN_ENTRIES: usize = 64;

fn default_ttl_secs() -> u64 {
    MAX_TUNNEL_TOKEN_TTL_SECS
}

#[derive(Debug, Deserialize)]
pub(crate) struct MintTunnelTokenRequest {
    channel_type: String,
    entries: Vec<String>,
    workload: String,
    principal: String,
    #[serde(default = "default_ttl_secs")]
    ttl_secs: u64,
}

#[derive(Serialize)]
pub(crate) struct MintTunnelTokenResponse {
    token: String,
}

pub async fn mint_tunnel_token_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    AdminJson(body): AdminJson<MintTunnelTokenRequest>,
) -> Result<Json<MintTunnelTokenResponse>, (StatusCode, String)> {
    let admin = authenticated_principal(&state, &headers)
        .await
        .map_err(|s| (s, String::new()))?;
    require_admin_grant(state.policy.as_ref(), admin, "admin:tunnel-tokens")
        .await
        .map_err(|s| (s, String::new()))?;

    // Bound the request shape before touching the database or the keyring
    // (BLOCKING fix, spec review round 2): `ttl_secs`/`entries` are both
    // attacker-controlled and must never reach `mint_tunnel` unbounded. A
    // `ttl_secs` of `u64::MAX` would otherwise reach `KeyRing::expiry_secs`
    // (crates/broker/src/token.rs), which used to panic on the
    // `SystemTime` overflow -- fixed at that layer too (fail-closed
    // defense in depth), but this is the cheap, first-line refusal that
    // keeps an oversized ttl from ever reaching the keyring at all, and
    // additionally caps how long-lived a token this route will ever mint.
    if body.ttl_secs == 0 || body.ttl_secs > MAX_TUNNEL_TOKEN_TTL_SECS {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "ttl_secs must be between 1 and {MAX_TUNNEL_TOKEN_TTL_SECS} inclusive, got {}",
                body.ttl_secs
            ),
        ));
    }
    if body.entries.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "entries must name at least one tunnel entry".to_string(),
        ));
    }
    if body.entries.len() > MAX_TUNNEL_TOKEN_ENTRIES {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "entries: at most {MAX_TUNNEL_TOKEN_ENTRIES} allowed, got {}",
                body.entries.len()
            ),
        ));
    }
    // Duplicates are rejected, not silently deduped: an operator naming the
    // same entry id twice almost certainly made a mistake, and a loud 400
    // is a safer failure mode than silently minting a token for a set the
    // caller didn't literally ask for.
    {
        let mut seen = std::collections::HashSet::with_capacity(body.entries.len());
        for id in &body.entries {
            if !seen.insert(id.as_str()) {
                return Err((
                    StatusCode::BAD_REQUEST,
                    format!("entries must not contain a duplicate id: {id:?}"),
                ));
            }
        }
    }

    // Rule (i): the channel type must exist and declare
    // credential_mode = 'local'. Reuses `registry::get_channel` (the same
    // read `registry_routes.rs` and `catalog_drift.rs` already go through)
    // rather than a second, hand-written query against the same table.
    let manifest = registry::get_channel(&state.pool, &body.channel_type)
        .await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, String::new()))?;
    match manifest {
        Some(m) if m.credential_mode == "local" => {}
        Some(m) => {
            tracing::info!(
                admin = %admin.0, channel_type = ?body.channel_type, credential_mode = ?m.credential_mode,
                "admin tunnel-token mint refused: channel type is not credential_mode=local"
            );
            return Err((
                StatusCode::BAD_REQUEST,
                format!(
                    "channel type {:?} has credential_mode {:?}, not \"local\"",
                    body.channel_type, m.credential_mode
                ),
            ));
        }
        None => {
            tracing::info!(
                admin = %admin.0, channel_type = ?body.channel_type,
                "admin tunnel-token mint refused: no such channel type"
            );
            return Err((
                StatusCode::BAD_REQUEST,
                format!("no such channel type: {:?}", body.channel_type),
            ));
        }
    }

    // Rules (ii)/(iii): every named entry must resolve to a Tunnel catalog
    // entry. A request naming even one entry that is unknown or resolves to
    // a Host/Range (credentialled) entry is refused whole -- nothing is
    // minted for the tunnel-only remainder of the same request.
    let mut non_tunnel: Vec<String> = Vec::new();
    let mut resolved: Vec<CredentialId> = Vec::new();
    for id in &body.entries {
        match state.catalog.entries.iter().find(|e| &e.id == id) {
            Some(entry) if matches!(entry.destination, Destination::Tunnel { .. }) => {
                resolved.push(CredentialId(id.clone()));
            }
            _ => non_tunnel.push(id.clone()),
        }
    }
    if !non_tunnel.is_empty() {
        tracing::info!(
            admin = %admin.0, channel_type = ?body.channel_type, non_tunnel_entries = ?non_tunnel,
            "admin tunnel-token mint refused: request named a non-tunnel or unknown entry"
        );
        return Err((
            StatusCode::BAD_REQUEST,
            format!("entries not resolving to a Tunnel catalog entry: {non_tunnel:?}"),
        ));
    }

    let token = state
        .keyring
        .mint_tunnel(
            &body.workload,
            &body.principal,
            &resolved,
            Duration::from_secs(body.ttl_secs),
        )
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, String::new()))?;

    // (never log `token` itself -- it is a bearer credential.)
    tracing::info!(
        admin = %admin.0, channel_type = ?body.channel_type, entries = ?body.entries,
        workload = ?body.workload, "admin tunnel-token minted"
    );
    Ok(Json(MintTunnelTokenResponse { token }))
}
