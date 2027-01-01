//! Stage 3 of startup: the static catalog (with its checks against the database) and the keyring.

use anyhow::Context;
use kubeclaw_broker::{Catalog, KeyRing};
use sqlx::PgPool;

use crate::CoordinatorConfig;

/// What stage 3 produced.
pub struct CatalogAndKeyring {
    pub catalog: Catalog,
    /// The profiles `from_env` loaded, in the handle every holder shares and the reload loop installs into.
    pub egress_profiles: crate::egress::EgressProfilesHandle,
    pub keyring: KeyRing,
}

/// The variable that lets an operator point the first-party gateway entry at another namespace on purpose.
const ALLOW_FOREIGN_GATEWAY_HOST: &str = "KUBECLAW_ALLOW_FOREIGN_GATEWAY_HOST";

/// The namespace named by an in-cluster Service host or URL: `<svc>.<ns>.svc`, `<svc>.<ns>.svc.cluster` or
/// `<svc>.<ns>.svc.cluster.local`. The authority of a URL is taken first (userinfo before `@`, then the port, are dropped), the
/// host is lowercased and one trailing `.` is ignored. NOT recognised: a custom cluster domain (`.svc.example.internal`) and the
/// bare short form `<svc>.<ns>`, which cannot be told from a public two-label name.
fn service_namespace(host_or_url: &str) -> Option<String> {
    let rest = host_or_url
        .split_once("://")
        .map_or(host_or_url, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next()?;
    let hostport = authority.rsplit('@').next()?;
    let host = hostport.split(':').next()?.to_ascii_lowercase();
    let host = host.strip_suffix('.').unwrap_or(&host);
    let parts: Vec<&str> = host.split('.').collect();
    let tail_ok = matches!(
        parts.get(3..),
        Some([]) | Some(["cluster"]) | Some(["cluster", "local"])
    );
    (parts.len() >= 3 && parts[2] == "svc" && tail_ok && !parts[1].is_empty())
        .then(|| parts[1].to_string())
}

/// The first-party `kubeclaw-gateway` entry's `(field, value)` pairs that name a namespace other than `namespace` (compared
/// ignoring case). Only a `Host` entry has a `host`; of the other `Destination` variants only `Tunnel` carries one
/// (`tunnel_host`), checked too; `Range` has a CIDR and `Public`/`Tcp` carry host patterns, not a Service.
fn foreign_gateway_hosts(catalog: &Catalog, namespace: &str) -> Vec<(String, String)> {
    use kubeclaw_broker::Destination;
    let Some(entry) = catalog
        .entries
        .iter()
        .find(|e| e.id == kubeclaw_proto::GATEWAY_CATALOG_ID)
    else {
        return Vec::new();
    };
    let dest = match &entry.destination {
        Destination::Host { host, .. } => Some(("host".to_string(), host.clone())),
        Destination::Tunnel { tunnel_host, .. } => {
            Some(("tunnel_host".to_string(), tunnel_host.clone()))
        }
        _ => None,
    };
    let envs = entry
        .base_url_envs
        .iter()
        .map(|(k, v)| (format!("base_url_envs.{k}"), v.clone()));
    dest.into_iter()
        .chain(envs)
        .filter(|(_, v)| service_namespace(v).is_some_and(|ns| !ns.eq_ignore_ascii_case(namespace)))
        .collect()
}

/// Refuses to start when the first-party gateway entry names another install's namespace (a catalog copied from the default
/// `kubeclaw` install would send this install's workloads, and their tokens, to that install's broker). An empty `namespace`
/// (no job runner) has nothing to compare against. Reads `KUBECLAW_ALLOW_FOREIGN_GATEWAY_HOST` and delegates.
fn check_gateway_namespace(catalog: &Catalog, namespace: &str) -> anyhow::Result<()> {
    let allow = std::env::var(ALLOW_FOREIGN_GATEWAY_HOST).is_ok_and(|v| v == "true");
    check_gateway_namespace_with(catalog, namespace, allow)
}

fn check_gateway_namespace_with(
    catalog: &Catalog,
    namespace: &str,
    allow: bool,
) -> anyhow::Result<()> {
    let foreign = foreign_gateway_hosts(catalog, namespace);
    if namespace.is_empty() || allow || foreign.is_empty() {
        return Ok(());
    }
    let pairs: Vec<String> = foreign.iter().map(|(f, v)| format!("{f}={v:?}")).collect();
    anyhow::bail!(
        "the {} catalog entry names a namespace other than KUBECLAW_NAMESPACE={namespace} in {}; use this install's namespace in the \
         catalog, or set {ALLOW_FOREIGN_GATEWAY_HOST}=true if pointing at another install is intended",
        kubeclaw_proto::GATEWAY_CATALOG_ID,
        pairs.join(", ")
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
    // docs/specs/2026-10-26-v2-egress-profiles.md: the file was loaded (and validated) by `from_env`.
    let egress_profiles = crate::egress::EgressProfilesHandle::from(config.egress_profiles.clone());
    crate::egress::log_loaded(&config.egress_profiles);
    // With or without a profiles file: no file leaves every declaring tool unbound, which is exactly what the operator must see.
    crate::egress_reload::log_unbound_declared(pool, &config.egress_profiles).await;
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
        let ns = |h| service_namespace(h).as_deref().map(str::to_owned);
        assert_eq!(ns("coordinator.a.svc.cluster.local"), Some("a".into()));
        assert_eq!(ns("http://broker.b.svc:8443/x"), Some("b".into()));
        assert_eq!(ns("coordinator.a.svc.cluster"), Some("a".into()));
        assert_eq!(ns("api.anthropic.com"), None);
        assert_eq!(ns("x.a.svc.example.com"), None);
        assert_eq!(ns("broker"), None);
        assert_eq!(ns("example.com"), None, "the short form is not guessed");
    }

    #[test]
    fn service_namespace_normalises_case_dot_userinfo_and_query() {
        let ns = |h| service_namespace(h).as_deref().map(str::to_owned);
        assert_eq!(
            ns("Coordinator.TENANT-B.SVC.Cluster.Local"),
            Some("tenant-b".into())
        );
        assert_eq!(ns("coordinator.b.svc.cluster.local."), Some("b".into()));
        assert_eq!(ns("http://user:pw@broker.b.svc:8443/p"), Some("b".into()));
        assert_eq!(ns("http://x@y@broker.b.svc/p"), Some("b".into()));
        assert_eq!(ns("http://broker.b.svc?x=1"), Some("b".into()));
        assert_eq!(ns("http://broker.b.svc#f"), Some("b".into()));
    }

    #[test]
    fn a_foreign_gateway_host_is_refused_unless_allowed() {
        let c = catalog("kubeclaw");
        assert!(check_gateway_namespace_with(&c, "kubeclaw", false).is_ok());
        assert!(
            check_gateway_namespace_with(&c, "", false).is_ok(),
            "no namespace, no comparison"
        );
        let err = check_gateway_namespace_with(&c, "tenant-a", false)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("tenant-a") && err.contains(ALLOW_FOREIGN_GATEWAY_HOST),
            "{err}"
        );
        assert!(
            err.contains("host=") && err.contains("base_url_envs.ANTHROPIC_BASE_URL="),
            "{err}"
        );
        assert_eq!(foreign_gateway_hosts(&c, "tenant-a").len(), 2);
        assert!(check_gateway_namespace_with(&c, "tenant-a", true).is_ok());
    }

    #[test]
    fn the_own_namespace_is_compared_ignoring_case() {
        let c = catalog("Tenant-A");
        assert!(check_gateway_namespace_with(&c, "tenant-a", false).is_ok());
        assert!(check_gateway_namespace_with(&catalog("tenant-a"), "TENANT-A", false).is_ok());
    }

    #[test]
    fn the_env_reading_wrapper_honours_the_variable() {
        let _g = crate::config::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let c = catalog("kubeclaw");
        std::env::remove_var(ALLOW_FOREIGN_GATEWAY_HOST);
        assert!(check_gateway_namespace(&c, "tenant-a").is_err());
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
        assert!(check_gateway_namespace_with(&other, "tenant-a", false).is_ok());
    }
}
