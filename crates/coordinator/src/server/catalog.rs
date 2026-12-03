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

/// The variable that lets an operator point the first-party gateway entry at another namespace on purpose.
const ALLOW_FOREIGN_GATEWAY_HOST: &str = "KUBECLAW_ALLOW_FOREIGN_GATEWAY_HOST";

/// The namespace named by a `<svc>.<ns>.svc[.cluster.local]` host (the host of a URL is taken first), if it has that shape.
fn service_namespace(host_or_url: &str) -> Option<&str> {
    let rest = host_or_url
        .split_once("://")
        .map_or(host_or_url, |(_, r)| r);
    let host = rest.split(['/', ':']).next()?;
    let parts: Vec<&str> = host.split('.').collect();
    let tail_ok = matches!(parts.get(3..), Some([]) | Some(["cluster", "local"]));
    (parts.len() >= 3 && parts[2] == "svc" && tail_ok && !parts[1].is_empty()).then(|| parts[1])
}

/// The first-party `kubeclaw-gateway` entry's host and `base_url_envs` values that name a namespace other than `namespace`.
fn foreign_gateway_hosts(catalog: &Catalog, namespace: &str) -> Vec<String> {
    let Some(entry) = catalog
        .entries
        .iter()
        .find(|e| e.id == kubeclaw_proto::GATEWAY_CATALOG_ID)
    else {
        return Vec::new();
    };
    let host = match &entry.destination {
        kubeclaw_broker::Destination::Host { host, .. } => Some(host.as_str()),
        _ => None,
    };
    host.into_iter()
        .chain(entry.base_url_envs.values().map(String::as_str))
        .filter(|h| service_namespace(h).is_some_and(|ns| ns != namespace))
        .map(str::to_string)
        .collect()
}

/// Refuses to start when the first-party gateway entry names another install's namespace (a catalog copied from the default
/// `kubeclaw` install would send this install's workloads, and their tokens, to that install's broker). An empty `namespace`
/// (no job runner) has nothing to compare against.
fn check_gateway_namespace(catalog: &Catalog, namespace: &str) -> anyhow::Result<()> {
    let allow = std::env::var(ALLOW_FOREIGN_GATEWAY_HOST).is_ok_and(|v| v == "true");
    let foreign = foreign_gateway_hosts(catalog, namespace);
    if namespace.is_empty() || allow || foreign.is_empty() {
        return Ok(());
    }
    anyhow::bail!(
        "the {} catalog entry names {foreign:?}, a namespace other than KUBECLAW_NAMESPACE={namespace}; use this install's namespace in the \
         catalog, or set {ALLOW_FOREIGN_GATEWAY_HOST}=true if pointing at another install is intended",
        kubeclaw_proto::GATEWAY_CATALOG_ID
    )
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
    check_gateway_namespace(&catalog, &config.namespace)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog(ns: &str) -> Catalog {
        Catalog::from_json(&serde_json::json!({"entries": [{
            "id": "kubeclaw-gateway", "host": format!("coordinator.{ns}.svc.cluster.local"), "port": 9003,
            "scheme": "http", "position": "header",
            "base_url_envs": {"ANTHROPIC_BASE_URL": format!("http://broker.{ns}.svc.cluster.local:8443/kubeclaw-gateway")}
        }]}))
        .unwrap()
    }

    #[test]
    fn service_namespace_reads_only_the_service_shapes() {
        assert_eq!(
            service_namespace("coordinator.a.svc.cluster.local"),
            Some("a")
        );
        assert_eq!(service_namespace("http://broker.b.svc:8443/x"), Some("b"));
        assert_eq!(service_namespace("api.anthropic.com"), None);
        assert_eq!(service_namespace("x.a.svc.example.com"), None);
        assert_eq!(service_namespace("broker"), None);
    }

    #[test]
    fn a_foreign_gateway_host_is_refused_unless_allowed() {
        let c = catalog("kubeclaw");
        assert!(check_gateway_namespace(&c, "kubeclaw").is_ok());
        assert!(
            check_gateway_namespace(&c, "").is_ok(),
            "no namespace, no comparison"
        );
        let err = check_gateway_namespace(&c, "tenant-a")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("tenant-a") && err.contains(ALLOW_FOREIGN_GATEWAY_HOST),
            "{err}"
        );
        assert_eq!(foreign_gateway_hosts(&c, "tenant-a").len(), 2);
        std::env::set_var(ALLOW_FOREIGN_GATEWAY_HOST, "true");
        let allowed = check_gateway_namespace(&c, "tenant-a");
        std::env::remove_var(ALLOW_FOREIGN_GATEWAY_HOST);
        assert!(allowed.is_ok());
    }

    #[test]
    fn only_the_first_party_entry_is_checked() {
        let other = Catalog::from_json(&serde_json::json!({"entries": [{
            "id": "mine", "host": "svc.kubeclaw.svc.cluster.local", "port": 80, "scheme": "http", "position": "header", "base_url_envs": {"X_URL": "http://broker.kubeclaw.svc:8443/mine"}
        }]}))
        .unwrap();
        assert!(check_gateway_namespace(&other, "tenant-a").is_ok());
    }
}
