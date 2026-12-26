//! Service-name rules (spec section 3): user service names are unique per owner and may not equal an operator service name or a static
//! catalog id; operator service names may not equal a catalog id or ANY existing user service name. Checked on create (here) and, for
//! static catalog ids, at coordinator startup (`catalog_collisions`).

use axum::http::StatusCode;
use kubeclaw_broker::Catalog;
use kubeclaw_store::service;
use sqlx::PgPool;
use uuid::Uuid;

use super::service_spec::valid_service_name;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameRefusal {
    Invalid,
    CatalogId,
    OperatorService,
    UserService,
    Taken,
}

impl NameRefusal {
    pub fn message(self) -> &'static str {
        match self {
            Self::Invalid => "a service name must match ^[a-z0-9][a-z0-9-]{0,62}$",
            Self::CatalogId => "this name is a static catalog credential id",
            Self::OperatorService => "an operator service already has this name",
            Self::UserService => "a user service already has this name",
            Self::Taken => "a service with this name already exists",
        }
    }

    /// 400 for a malformed name, 409 for every collision.
    pub fn status(self) -> StatusCode {
        match self {
            Self::Invalid => StatusCode::BAD_REQUEST,
            _ => StatusCode::CONFLICT,
        }
    }
}

fn is_catalog_id(catalog: &Catalog, name: &str) -> bool {
    catalog.entries.iter().any(|e| e.id == name)
}

/// `None` = the name is free for a new OPERATOR service.
pub async fn operator_name_refusal(
    pool: &PgPool,
    catalog: &Catalog,
    name: &str,
) -> anyhow::Result<Option<NameRefusal>> {
    if !valid_service_name(name) {
        return Ok(Some(NameRefusal::Invalid));
    }
    if is_catalog_id(catalog, name) {
        return Ok(Some(NameRefusal::CatalogId));
    }
    if service::user_service_name_exists(pool, name)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?
    {
        return Ok(Some(NameRefusal::UserService));
    }
    if service::find_service_by_name(pool, None, name)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .is_some()
    {
        return Ok(Some(NameRefusal::Taken));
    }
    Ok(None)
}

/// `None` = the name is free for a new service owned by `owner`.
pub async fn user_name_refusal(
    pool: &PgPool,
    catalog: &Catalog,
    owner: Uuid,
    name: &str,
) -> anyhow::Result<Option<NameRefusal>> {
    if !valid_service_name(name) {
        return Ok(Some(NameRefusal::Invalid));
    }
    if is_catalog_id(catalog, name) {
        return Ok(Some(NameRefusal::CatalogId));
    }
    if service::find_service_by_name(pool, None, name)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .is_some()
    {
        return Ok(Some(NameRefusal::OperatorService));
    }
    if service::find_service_by_name(pool, Some(owner), name)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .is_some()
    {
        return Ok(Some(NameRefusal::Taken));
    }
    Ok(None)
}

/// Startup check: every service name (any owner, any status) that equals a static catalog id. Non-empty means the coordinator must
/// refuse to start (spec section 3): a manifest `credentials: [x]` would otherwise be ambiguous between a catalog entry and a service.
pub async fn catalog_collisions(pool: &PgPool, catalog: &Catalog) -> anyhow::Result<Vec<String>> {
    let mut collisions: Vec<String> = service::list_services(pool, None, None)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .into_iter()
        .filter(|s| is_catalog_id(catalog, &s.name))
        .map(|s| s.name)
        .collect();
    collisions.sort();
    collisions.dedup();
    Ok(collisions)
}

/// Static catalog ids that may not be used at all: `s` is the broker's dynamic-service route prefix (`/s/<uuid>`), so a catalog
/// entry called `s` would be shadowed by it (the broker refuses to start with one too).
pub const RESERVED_CATALOG_ID: &str = "s";

/// Startup check: the catalog entry ids the coordinator must refuse to start with.
pub fn reserved_catalog_ids(catalog: &Catalog) -> Vec<String> {
    catalog
        .entries
        .iter()
        .filter(|e| e.id == RESERVED_CATALOG_ID)
        .map(|e| e.id.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_catalog_id_s_is_reserved_for_the_broker_route_prefix() {
        use kubeclaw_broker::{CatalogEntry, CredentialPosition, Destination};
        let entry = |id: &str| CatalogEntry {
            requests: None,
            websocket: false,
            id: id.to_string(),
            destination: Destination::Host {
                host: "api.brave.test".into(),
                port: 443,
            },
            scheme: Default::default(),
            position: CredentialPosition::Header,
            base_url_envs: Default::default(),
            credential_ref: None,
        };
        assert!(reserved_catalog_ids(&Catalog::default()).is_empty());
        assert!(reserved_catalog_ids(&Catalog {
            entries: vec![entry("brave"), entry("sx")]
        })
        .is_empty());
        assert_eq!(
            reserved_catalog_ids(&Catalog {
                entries: vec![entry("brave"), entry("s")]
            }),
            ["s"]
        );
    }

    #[test]
    fn refusals_map_to_400_for_malformed_and_409_for_collisions() {
        assert_eq!(NameRefusal::Invalid.status(), StatusCode::BAD_REQUEST);
        for r in [
            NameRefusal::CatalogId,
            NameRefusal::OperatorService,
            NameRefusal::UserService,
            NameRefusal::Taken,
        ] {
            assert_eq!(r.status(), StatusCode::CONFLICT);
        }
        let messages: std::collections::HashSet<_> = [
            NameRefusal::Invalid,
            NameRefusal::CatalogId,
            NameRefusal::OperatorService,
            NameRefusal::UserService,
            NameRefusal::Taken,
        ]
        .iter()
        .map(|r| r.message())
        .collect();
        assert_eq!(
            messages.len(),
            5,
            "every refusal explains itself differently"
        );
    }
}
