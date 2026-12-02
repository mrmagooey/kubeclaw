//! Stage 3 of startup: the static catalog (with its checks against the database) and the keyring.

use anyhow::Context;
use kubeclaw_broker::{Catalog, KeyRing};
use sqlx::PgPool;

use crate::CoordinatorConfig;

/// What stage 3 produced.
pub struct CatalogAndKeyring {
    pub catalog: Catalog,
    pub egress_profiles: std::sync::Arc<crate::egress::EgressProfiles>,
    pub keyring: KeyRing,
}

/// Loads and validates the catalog, logs the egress profiles, fails on name collisions and reports
/// catalog drift, then loads the keyring.
pub async fn load_catalog_and_keyring(
    config: &CoordinatorConfig,
    pool: &PgPool,
) -> anyhow::Result<CatalogAndKeyring> {
    let catalog_raw = std::fs::read_to_string(&config.catalog_path)
        .with_context(|| format!("reading catalog at {}", config.catalog_path.display()))?;
    let catalog_json: serde_json::Value =
        serde_json::from_str(&catalog_raw).context("catalog file was not valid JSON")?;
    let catalog = Catalog::from_json(&catalog_json).context("validating catalog")?;
    if config.job_runner != crate::config::JobRunnerKind::None {
        if let Some(w) = crate::config::proxy_unset_warning(&catalog, &config.broker_proxy_url) {
            tracing::warn!("{w}");
        }
    }
    // docs/specs/2026-10-26-v2-egress-profiles.md P3/P8/P11: the file was loaded (and validated) by `from_env`.
    let egress_profiles = config.egress_profiles.clone();
    for w in egress_profiles.digest_warnings() {
        tracing::warn!("{w}");
    }
    for line in egress_profiles.summary_lines() {
        tracing::info!("{line}");
    }
    // A service named like a static catalog id would make a manifest's `credentials: [x]` ambiguous (spec section 3), and a catalog
    // entry called `s` would be shadowed by the broker's `/s/<uuid>` route. Fail closed at startup, naming the offenders; the
    // operator renames the catalog entry or runs `kubeclaw-admin service rm`.
    let reserved = crate::secrets::names::reserved_catalog_ids(&catalog);
    if !reserved.is_empty() {
        anyhow::bail!(
            "the static catalog uses the reserved credential id {reserved:?} (the broker's dynamic-service route prefix); rename the entry"
        );
    }
    let collisions = crate::secrets::names::catalog_collisions(pool, &catalog)
        .await
        .context("checking service names against the static catalog")?;
    if !collisions.is_empty() {
        anyhow::bail!(
            "service names collide with static catalog credential ids: {collisions:?}; rename the catalog entry or remove the service"
        );
    }
    config
        .gateway
        .check_catalog(&catalog)
        .context("checking the gateway operation upstreams against the broker catalog")?;
    config.llm.check_catalog(&catalog)?;

    let drifted = crate::admin::catalog_drift::find_catalog_drift(pool, &catalog)
        .await
        .context("checking registered manifests for catalog drift")?;
    crate::admin::catalog_drift::log_catalog_drift(&drifted);

    // Load, never generate -- this process shares the broker's own signing
    // key material (architecture spec §5.1); minting a fresh one here would
    // produce tokens the broker can never verify.
    let keyring = KeyRing::load(&config.keyring_path).with_context(|| {
        format!(
            "loading keyring at {} -- it must be the same file the broker loads",
            config.keyring_path.display()
        )
    })?;

    Ok(CatalogAndKeyring {
        catalog,
        egress_profiles,
        keyring,
    })
}
