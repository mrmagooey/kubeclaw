//! Startup catalog-drift check (spec R3, accepted risk 3): the broker
//! `Catalog` is a ConfigMap loaded once at process start, so an operator
//! edit that removes a credential id a REGISTERED manifest still declares
//! cannot be caught by the registry's own validation (that only runs at
//! `put` time, against whatever catalog was loaded then). This warns at
//! startup instead of refusing to start -- a catalog edit must not brick
//! the coordinator; the degraded behaviour is that the affected tool/
//! capability stays visible and its broker call is refused (no secret is
//! ever exposed either way).

use kubeclaw_broker::{Catalog, Destination};
use sqlx::PgPool;

/// One registered manifest's reference to a credential id the currently
/// loaded catalog does not have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriftedCredential {
    pub kind: &'static str,
    pub name: String,
    pub credential_id: String,
}

/// Queries every `tool_manifest`/`capability_manifest` row, every
/// `channel_manifest` row's `allowed_entries` (B10), AND (risk 97
/// gap-closure) every `channel_instance` row's `verification_credential` --
/// returning every `(kind, name, credential_id)` triple whose
/// `credential_id` either has no entry in `catalog` at all, OR (
/// `verification_credential` only) names an entry that exists but is NOT
/// `Verify`-kind. The latter case is new: an operator could otherwise
/// point `verification_credential` at a real `Host`/`Range`/`Tunnel`
/// entry id that happens to collide, which would make `/verify/{entry_id}`
/// 403 (not a Verify entry) at the worst possible time -- the first real
/// signed webhook delivery, instead of at startup. Pure query + compare,
/// no logging -- kept separate from `log_catalog_drift` so a test can
/// assert on the data without capturing `tracing` output.
pub async fn find_catalog_drift(
    pool: &PgPool,
    catalog: &Catalog,
) -> anyhow::Result<Vec<DriftedCredential>> {
    let known: std::collections::HashMap<&str, &kubeclaw_broker::CatalogEntry> =
        catalog.entries.iter().map(|e| (e.id.as_str(), e)).collect();

    // An id that names an OPERATOR service is not drift (spec 5.1): services are resolved at dispatch, not from the catalog.
    let service_names: std::collections::HashSet<String> =
        sqlx::query_scalar("SELECT name FROM service WHERE owner_user_id IS NULL")
            .fetch_all(pool)
            .await?
            .into_iter()
            .collect();

    let mut drifted = Vec::new();
    for tool in kubeclaw_store::registry::list_tools(pool).await? {
        for credential_id in &tool.credentials {
            if !known.contains_key(credential_id.as_str()) && !service_names.contains(credential_id)
            {
                drifted.push(DriftedCredential {
                    kind: "tool",
                    name: tool.name.clone(),
                    credential_id: credential_id.clone(),
                });
            }
        }
    }
    for capability in kubeclaw_store::registry::list_capabilities(pool).await? {
        for credential_id in &capability.credentials {
            if !known.contains_key(credential_id.as_str()) && !service_names.contains(credential_id)
            {
                drifted.push(DriftedCredential {
                    kind: "capability",
                    name: capability.name.clone(),
                    credential_id: credential_id.clone(),
                });
            }
        }
    }
    for channel in kubeclaw_store::registry::list_channels(pool).await? {
        for credential_id in &channel.allowed_entries {
            if !known.contains_key(credential_id.as_str()) {
                drifted.push(DriftedCredential {
                    kind: "channel",
                    name: channel.type_.clone(),
                    credential_id: credential_id.clone(),
                });
            }
        }
    }
    for instance in kubeclaw_store::registry::list_channel_instances(pool).await? {
        if let Some(credential_id) = &instance.verification_credential {
            let is_verify_entry = known
                .get(credential_id.as_str())
                .is_some_and(|e| matches!(e.destination, Destination::Verify { .. }));
            if !is_verify_entry {
                drifted.push(DriftedCredential {
                    kind: "channel_instance_verification",
                    name: instance.id.clone(),
                    credential_id: credential_id.clone(),
                });
            }
        }
    }
    Ok(drifted)
}

/// Emits one `tracing::warn!` per drifted credential. Never returns an
/// error and never refuses anything -- by construction, since it has no
/// `Result` to fail with; `run_server` calling this after
/// `find_catalog_drift` has already succeeded is what makes "does not
/// refuse to start" hold.
pub fn log_catalog_drift(drifted: &[DriftedCredential]) {
    for d in drifted {
        tracing::warn!(
            kind = d.kind,
            name = %d.name,
            credential_id = %d.credential_id,
            "registered manifest references a credential id absent from the loaded catalog; \
             its broker calls will be refused until either the manifest or the catalog is fixed"
        );
    }
}
