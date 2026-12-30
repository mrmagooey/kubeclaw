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
//! its `Access::Grant` entry on `admin:channel_tokens` in the admin access table.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use kubeclaw_broker::CredentialId;
use kubeclaw_store::registry;
use serde::{Deserialize, Serialize};

use super::error::AdminError;
use super::strict::{NoParams, StrictJson, StrictQuery};
use super::validation;
use super::access::Authed;
use super::{AdminState};

/// ponytail: fixed ceiling, not configurable per install.
const MAX_CHANNEL_TOKEN_ENTRIES: usize = 64;

/// Longest `principal` label accepted at mint.
const MAX_PRINCIPAL_LEN: usize = 128;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MintChannelTokenRequest {
    channel_type: String,
    /// B8: omitted means "every entry in allowed_entries"; given means
    /// exactly these, which must be a non-empty subset of allowed_entries.
    #[serde(default)]
    entries: Option<Vec<String>>,
    workload: String,
    /// A free-form label (1-128 printable characters): the token's `sub` claim, which the broker records as
    /// `principal=` in its `tunnel_audit` log lines. It grants nothing and is not resolved against any table.
    principal: String,
    /// Omitted means the configured maximum (`KUBECLAW_CHANNEL_TOKEN_MAX_TTL_SECS`).
    #[serde(default)]
    ttl_secs: Option<u64>,
}

#[derive(Serialize)]
pub(crate) struct MintChannelTokenResponse {
    token: String,
    /// RFC 3339 (the blob listener's renewal answer to an adapter keeps unix seconds: the channel protocol's wire format).
    expires_at: String,
}

/// A TTL is valid when it is between 1 and `max` seconds. The refusal names `ttl_secs`.
pub(crate) fn check_ttl(ttl_secs: u64, max: u64) -> Result<Duration, AdminError> {
    if ttl_secs == 0 || ttl_secs > max {
        return Err(AdminError::bad_request(
            "invalid_ttl",
            format!("ttl_secs must be between 1 and {max} inclusive"),
        )
        .with_field("ttl_secs"));
    }
    Ok(Duration::from_secs(ttl_secs))
}

/// The shared tail of every channel-token mint (the admin route and the blob listener's renewal): re-checks
/// `requested` against the live catalog (B9), then signs a `TYP_TUNNEL` (credential_mode `local`) or `TYP_BROKER`
/// (`brokered`) token. Anything else fails closed. Returns the token with the `exp` it carries: the expiry is read from
/// the clock once, so a response that reports it can never differ from the token's own by a second boundary.
pub(crate) fn mint_for_entries(
    keyring: &kubeclaw_broker::KeyRing,
    catalog: &kubeclaw_broker::Catalog,
    manifest: &kubeclaw_store::registry::ChannelManifest,
    requested: &[String],
    workload: &str,
    principal: &str,
    ttl: Duration,
) -> Result<(String, i64), AdminError> {
    let unknown = validation::unknown_allowed_entries(requested, catalog);
    if !unknown.is_empty() {
        tracing::info!(
            channel_type = ?manifest.type_, unknown = ?unknown,
            "channel-token mint refused: entries unknown to the current catalog"
        );
        return Err(AdminError::bad_request("invalid_entries", "`entries` names an entry that is not in the current catalog").with_field("entries"));
    }
    let mismatched =
        validation::mode_mismatched_allowed_entries(requested, &manifest.credential_mode, catalog);
    if !mismatched.is_empty() {
        tracing::info!(
            channel_type = ?manifest.type_, mismatched = ?mismatched,
            "channel-token mint refused: entries mismatched against credential_mode in the current catalog"
        );
        return Err(AdminError::bad_request("invalid_entries", "`entries` names an entry that does not fit the credential_mode in the current catalog").with_field("entries"));
    }
    let creds: Vec<CredentialId> = requested
        .iter()
        .map(|id| CredentialId(id.clone()))
        .collect();
    // Explicit three-arm match, not `"local" => mint_tunnel, _ => mint`: this match's own fail-closed behaviour must
    // not depend on the mismatch check above running first.
    let exp = kubeclaw_broker::KeyRing::expiry_secs(ttl).map_err(|_| AdminError::internal())?;
    let minted = match manifest.credential_mode.as_str() {
        "brokered" => keyring.mint_until(
            workload,
            principal,
            &creds,
            exp,
            // unscoped: channel broker token
            &kubeclaw_broker::ScopeClaim::Unscoped,
        ),
        "local" => keyring.mint_tunnel_until(workload, principal, &creds, exp),
        other => {
            tracing::info!(
                channel_type = ?manifest.type_, credential_mode = ?other,
                "channel-token mint refused: unrecognized credential_mode"
            );
            return Err(AdminError::internal());
        }
    };
    minted.map(|token| (token, exp)).map_err(|_| AdminError::internal())
}

/// Writes the `authz_audit` row for a mint or renewal. `principal` is the admin for a mint and `None` for a
/// renewal, whose `via` names the channel instance. Never records the token. A failed write is logged, not fatal.
pub(crate) async fn audit_mint(
    pool: &sqlx::PgPool,
    principal: Option<uuid::Uuid>,
    instance_id: &str,
    reason: &str,
    via: Option<&str>,
) {
    if let Err(e) = kubeclaw_store::audit::insert_identity_audit(
        pool,
        principal,
        &format!("channel-token:{instance_id}"),
        "allow",
        reason,
        via,
    )
    .await
    {
        tracing::error!(error = %e, instance_id = ?instance_id, "writing the channel-token audit row failed");
    }
}

pub async fn mint_channel_token_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal: admin, .. }: Authed,
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(body): StrictJson<MintChannelTokenRequest>,
) -> Result<(StatusCode, Json<MintChannelTokenResponse>), AdminError> {
    // Bound the request shape before touching the database or the keyring
    // -- same reasoning as piece A's tunnel route: `ttl_secs`/`entries` are
    // both attacker-controlled and must never reach the keyring unbounded.
    let ttl_secs = body.ttl_secs.unwrap_or(state.channel_token_max_ttl_secs);
    let ttl = match check_ttl(ttl_secs, state.channel_token_max_ttl_secs) {
        Ok(ttl) => ttl,
        Err(e) => {
            tracing::info!(
                admin = %admin.0, channel_type = ?body.channel_type, ttl_secs = ?ttl_secs,
                "admin channel-token mint refused: ttl_secs out of bounds"
            );
            return Err(e);
        }
    };
    let principal_ok = !body.principal.is_empty()
        && body.principal.chars().count() <= MAX_PRINCIPAL_LEN
        && !body.principal.chars().any(char::is_control);
    if !principal_ok {
        tracing::info!(admin = %admin.0, "admin channel-token mint refused: principal is not a 1-128 character printable label");
        return Err(AdminError::bad_request(
            "invalid_principal",
            format!("principal must be a label of 1 to {MAX_PRINCIPAL_LEN} printable characters"),
        )
        .with_field("principal"));
    }
    if body.channel_type == registry::API_CHANNEL_TYPE || body.workload == registry::API_CHANNEL_INSTANCE {
        tracing::info!(admin = %admin.0, "admin channel-token mint refused: the agent runs API channel is reserved");
        return Err(super::registry_routes::reserved_channel("no channel token can be minted"));
    }
    let instance = registry::get_channel_instance(&state.pool, &body.workload)
        .await
        .map_err(|_| AdminError::internal())?;
    if instance.is_none() {
        tracing::info!(admin = %admin.0, workload = ?body.workload, "admin channel-token mint refused: workload is not a channel instance");
        return Err(AdminError::bad_request(
            "unknown_workload",
            "`workload` must be the id of an existing channel instance",
        )
        .with_field("workload"));
    }
    if let Some(entries) = &body.entries {
        if entries.is_empty() {
            tracing::info!(
                admin = %admin.0, channel_type = ?body.channel_type,
                "admin channel-token mint refused: entries was an empty list"
            );
            return Err(AdminError::bad_request("invalid_entries", "entries must not be an empty list -- omit the field entirely to mint the whole allow-list".to_string()).with_field("entries"));
        }
        if entries.len() > MAX_CHANNEL_TOKEN_ENTRIES {
            tracing::info!(
                admin = %admin.0, channel_type = ?body.channel_type, entries_len = ?entries.len(),
                "admin channel-token mint refused: entries exceeded the cap"
            );
            return Err(AdminError::bad_request("invalid_entries", format!("entries: at most {MAX_CHANNEL_TOKEN_ENTRIES} allowed")).with_field("entries"));
        }
        // Duplicates are rejected, not silently deduped: an operator naming
        // the same entry id twice almost certainly made a mistake, and a
        // loud 400 is a safer failure mode than silently minting a token
        // for a set the caller didn't literally ask for.
        let mut seen = HashSet::with_capacity(entries.len());
        for id in entries {
            if !seen.insert(id.as_str()) {
                tracing::info!(
                    admin = %admin.0, channel_type = ?body.channel_type, duplicate_id = ?id,
                    "admin channel-token mint refused: entries contained a duplicate id"
                );
                return Err(AdminError::bad_request("invalid_entries", "`entries` must not contain a duplicate id").with_field("entries"));
            }
        }
    }

    let manifest = registry::get_channel(&state.pool, &body.channel_type)
        .await
        .map_err(|_| AdminError::internal())?
        .ok_or_else(|| {
            tracing::info!(
                admin = %admin.0, channel_type = ?body.channel_type,
                "admin channel-token mint refused: no such channel type"
            );
            AdminError::bad_request("unknown_channel_type", "`channel_type` is not a registered channel type")
                .with_field("channel_type")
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
                tracing::info!(
                    admin = %admin.0, channel_type = ?body.channel_type, outside = ?outside,
                    "admin channel-token mint refused: entries named an id outside allowed_entries"
                );
                return Err(AdminError::bad_request("invalid_entries", "`entries` names an id outside the channel type's allowed_entries").with_field("entries"));
            }
            entries
        }
        None => manifest.allowed_entries.clone(),
    };
    if requested.is_empty() {
        tracing::info!(
            admin = %admin.0, channel_type = ?body.channel_type,
            "admin channel-token mint refused: channel type has an empty allowed_entries, nothing to mint"
        );
        return Err(AdminError::bad_request("no_allowed_entries", "the channel type has an empty allowed_entries: nothing to mint (re-PUT it with a real allow-list first)").with_field("channel_type"));
    }

    // B9: re-check the effective entry list against the CURRENT catalog -- it may have drifted since this manifest
    // was registered (see `mint_for_entries`, shared with the blob listener's renewal).
    let (token, exp) = mint_for_entries(
        &state.keyring,
        &state.catalog,
        &manifest,
        &requested,
        &body.workload,
        &body.principal,
        ttl,
    )?;

    // (never log `token` itself -- it is a bearer credential.)
    tracing::info!(
        admin = %admin.0, channel_type = ?body.channel_type, entries = ?requested,
        workload = ?body.workload, "admin channel-token minted"
    );
    audit_mint(
        &state.pool,
        Some(admin.0),
        &body.workload,
        &format!(
            "minted by admin for channel type {}, ttl {ttl_secs}s",
            body.channel_type
        ),
        None,
    )
    .await;
    // A POST that creates a credential answers `201`.
    Ok((
        StatusCode::CREATED,
        Json(MintChannelTokenResponse {
            token,
            expires_at: super::timefmt::rfc3339(
                chrono::DateTime::from_timestamp(exp, 0).unwrap_or_default(),
            ),
        }),
    ))
}

/// The declaration of this route.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    let body = obj_opt(
        vec![("channel_type", string()), ("workload", string()), ("principal", string())],
        vec![("entries", array(string())), ("ttl_secs", integer())],
    );
    vec![doc("POST", "/admin/channel-tokens", "Mint a token for a channel adapter (shown once).", "channel-tokens")
        .body(body)
        .ok(201, r("ChannelToken"))
        .errors(&["invalid_ttl", "invalid_principal", "invalid_entries", "no_allowed_entries", "unknown_workload", "unknown_channel_type", "reserved_channel"])]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(mode: &str) -> kubeclaw_store::registry::ChannelManifest {
        kubeclaw_store::registry::ChannelManifest {
            type_: "chan".into(),
            image: None,
            credential_mode: mode.into(),
            verification: "none".into(),
            features: None,
            allowed_entries: Vec::new(),
            verification_config: None,
        }
    }

    /// The expiry a mint reports is the `exp` the token carries (one clock read), for both credential modes. The old
    /// response re-read the clock, so a second boundary between the mint and that read made the two differ by 1 s.
    #[test]
    fn the_reported_expiry_is_the_exp_the_minted_token_carries() {
        let keyring = kubeclaw_broker::KeyRing::generate("k1");
        let catalog = kubeclaw_broker::Catalog::default();
        let ttl = Duration::from_secs(300);
        for mode in ["brokered", "local"] {
            let (token, exp) =
                mint_for_entries(&keyring, &catalog, &manifest(mode), &[], "w", "p", ttl).unwrap();
            let claims = if mode == "local" {
                keyring.verify_tunnel(&token)
            } else {
                keyring.verify(&token)
            }
            .unwrap();
            assert_eq!(claims.exp, exp, "{mode}");
        }
    }
}
