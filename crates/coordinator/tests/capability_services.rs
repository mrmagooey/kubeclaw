//! G6b with services (spec 5.1: "G6b capabilities, shared only"): the workload-identity exchange mints operator `shared` services into
//! the capability's broker token as descriptors and returns where each one lives. Harness adapted from `capability_credentials.rs`.

mod common;

use common::{grant_role, sa_claims, sa_token, seed_service, seed_shared_secret, SeedService};
use kubeclaw_broker::{Catalog, CatalogEntry, CredentialPosition, Destination, KeyRing, SecretRef};
use kubeclaw_coordinator::gateway::exchange::ManualClock;
use kubeclaw_coordinator::gateway::token_review::FakeTokenReviewer;
use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::secrets::resolve::ServiceContext;
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::registry::{put_capability, CapabilityManifest, Uses, WorkloadDecl};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

const NS: &str = "acme-docs";
const SA: &str = "docs-index";
const BROKER: &str = "http://broker.test:8443";

fn static_catalog() -> Catalog {
    Catalog {
        entries: vec![CatalogEntry {
            requests: None,
            websocket: false,
            id: "a".to_string(),
            destination: Destination::Host {
                host: "api.example.com".into(),
                port: 443,
            },
            scheme: Default::default(),
            position: CredentialPosition::Header,
            base_url_envs: Default::default(),
            credential_ref: Some(SecretRef {
                kind: "Secret".into(),
                name: "broker-credentials".into(),
                key: "k".into(),
            }),
        }],
    }
}

struct W {
    addr: std::net::SocketAddr,
    pool: PgPool,
    ring: KeyRing,
    svc: Uuid,
    client: reqwest::Client,
    _g: kubeclaw_test_support::Guard,
}

async fn world(credentials: &[&str]) -> W {
    world_with(credentials, BROKER).await
}

async fn world_with(credentials: &[&str], broker_origin: &str) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let ring = KeyRing::generate("k1");
    let config = GatewayConfig::from_lookup(|_| None)
        .unwrap()
        .with_default_model("m");
    let state = GatewayState::try_new(
        pool.clone(),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        Some(ring.clone()),
        Arc::new(LiveTurns::default()),
        config,
        "http://127.0.0.1:1",
    )
    .unwrap()
    .with_exchange_clock(ManualClock::default().clock())
    .with_token_reviewer(FakeTokenReviewer::trusting())
    .with_catalog(Arc::new(static_catalog()))
    .with_services(Arc::new(ServiceContext {
        broker_base_url: broker_origin.to_string(),
        ..Default::default()
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(Arc::new(state));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    put_capability(
        &pool,
        &CapabilityManifest {
            upstream: None,
            tools: None,
            approval_tools: Vec::new(),
            parallel_tools: Vec::new(),
            name: "ext".to_string(),
            image: format!("registry.example/ext@sha256:{}", "0".repeat(64)),
            endpoint: format!("http://ext.{NS}.svc.cluster.local:8080/mcp"),
            credentials: credentials.iter().map(|s| s.to_string()).collect(),
            user_credentials: Vec::new(),
            hooks: vec![],
            hook_config: Default::default(),
            uses: Uses::default(),
            identity_claims: None,
            workload: Some(WorkloadDecl {
                namespace: NS.into(),
                service_account: SA.into(),
            }),
            tool_timeouts: Default::default(),
        },
    )
    .await
    .unwrap();
    let svc: Uuid = sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = 'svc:ext'"#)
        .fetch_one(&pool)
        .await
        .unwrap();
    W {
        addr,
        pool,
        ring,
        svc,
        client: reqwest::Client::new(),
        _g: g,
    }
}

impl W {
    async fn exchange(&self) -> (u16, Value) {
        let r = self
            .client
            .post(format!("http://{}/v1/service-token", self.addr))
            .json(&json!({ "token": sa_token(sa_claims(NS, SA, 600)) }))
            .send()
            .await
            .unwrap();
        let s = r.status().as_u16();
        (s, r.json().await.unwrap_or(Value::Null))
    }
    async fn grant(&self, id: &str) {
        grant_role(
            &self.pool,
            "user",
            &self.svc.to_string(),
            "invoke",
            &format!("credential:{id}"),
        )
        .await;
    }
    async fn service(&self, name: &str, scope: &str, status: &str, secret: Option<&str>) -> Uuid {
        let id = Uuid::new_v4();
        seed_service(
            &self.pool,
            &SeedService {
                id,
                name,
                owner: None,
                scope,
                status,
                shared_secret: secret,
            },
        )
        .await;
        id
    }
    async fn reason(&self) -> String {
        sqlx::query_scalar(
            "SELECT reason FROM authz_audit WHERE resource = 'service-token:ext' ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }
    async fn engine_rows(&self, id: &str) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1")
            .bind(format!("credential:{id}"))
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

fn keys(body: &Value) -> Vec<String> {
    let mut k: Vec<String> = body.as_object().unwrap().keys().cloned().collect();
    k.sort();
    k
}

#[tokio::test]
async fn a_granted_shared_service_is_minted_as_a_descriptor_and_its_url_is_returned() {
    let w = world(&["acme"]).await;
    seed_shared_secret(&w.pool, "k").await;
    let id = w.service("acme", "shared", "active", Some("k")).await;
    w.grant("acme").await;
    let (s, body) = w.exchange().await;
    assert_eq!(s, 200, "{body}");
    let claims = w
        .ring
        .verify(body["broker_token"].as_str().expect("a broker token"))
        .unwrap();
    assert!(
        claims.creds.is_empty(),
        "a service is a descriptor, not a catalog credential"
    );
    assert_eq!(claims.svc.len(), 1);
    assert_eq!((claims.svc[0].id, claims.svc[0].owner), (id, None));
    assert_eq!(claims.pri, w.svc.to_string());
    assert_eq!(
        claims.exp,
        body["expires_at"].as_i64().unwrap(),
        "one integer, as before"
    );
    assert_eq!(
        body["broker_services"],
        json!({ "acme": format!("{BROKER}/s/{id}") })
    );
    assert_eq!(w.reason().await, "exchanged;creds=acme");
}

#[tokio::test]
async fn a_template_a_disabled_service_and_an_ungranted_service_are_withheld_and_never_named_on_the_wire(
) {
    let w = world(&["acme", "crm", "old", "nogrant"]).await;
    seed_shared_secret(&w.pool, "k").await;
    w.service("acme", "shared", "active", Some("k")).await;
    w.service("crm", "per_user", "active", None).await; // a template: per-user keys exist only for a user principal
    w.service("old", "shared", "disabled", Some("k")).await;
    w.service("nogrant", "shared", "active", Some("k")).await;
    for id in ["acme", "crm", "old"] {
        w.grant(id).await;
    }
    let (s, body) = w.exchange().await;
    assert_eq!(s, 200, "{body}");
    let claims = w
        .ring
        .verify(body["broker_token"].as_str().unwrap())
        .unwrap();
    assert_eq!(claims.svc.len(), 1, "only acme");
    assert_eq!(
        body["broker_services"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        ["acme"],
        "withheld ids are not probe-able from the response"
    );
    assert_eq!(
        w.reason().await,
        "exchanged;creds=acme;withheld=crm:service_not_usable,nogrant:not_granted,old:service_not_usable"
    );
    assert_eq!(
        w.engine_rows("crm").await,
        0,
        "an unusable service never reaches the authorizer"
    );
    assert_eq!(
        w.engine_rows("nogrant").await,
        1,
        "a usable but ungranted one is a recorded deny"
    );
}

#[tokio::test]
async fn static_credentials_and_services_share_one_broker_token() {
    let w = world(&["a", "acme"]).await;
    seed_shared_secret(&w.pool, "k").await;
    w.service("acme", "shared", "active", Some("k")).await;
    w.grant("a").await;
    w.grant("acme").await;
    let (s, body) = w.exchange().await;
    assert_eq!(s, 200, "{body}");
    let claims = w
        .ring
        .verify(body["broker_token"].as_str().unwrap())
        .unwrap();
    assert_eq!(claims.creds, vec!["a".to_string()]);
    assert_eq!(claims.svc.len(), 1);
    assert_eq!(w.reason().await, "exchanged;creds=a,acme");
}

#[tokio::test]
async fn a_manifest_without_services_gets_exactly_the_g6b_response_and_an_unknown_id_stays_not_in_catalog(
) {
    let w = world(&["a", "ghost"]).await;
    w.grant("a").await;
    let (s, body) = w.exchange().await;
    assert_eq!(s, 200, "{body}");
    assert_eq!(
        keys(&body),
        [
            "broker_expires_at",
            "broker_token",
            "expires_at",
            "expires_in",
            "token"
        ],
        "no broker_services key when no service was granted"
    );
    assert_eq!(
        w.reason().await,
        "exchanged;creds=a;withheld=ghost:not_in_catalog"
    );
    let claims = w
        .ring
        .verify(body["broker_token"].as_str().unwrap())
        .unwrap();
    assert!(claims.svc.is_empty() && claims.pri.is_empty());
}

#[tokio::test]
async fn a_service_alone_still_gets_a_broker_token_and_no_grant_means_none() {
    let w = world(&["acme"]).await;
    seed_shared_secret(&w.pool, "k").await;
    w.service("acme", "shared", "active", Some("k")).await;
    let (_, none) = w.exchange().await;
    assert!(none.get("broker_token").is_none(), "no grant, no token");
    w.grant("acme").await;
    let (_, some) = w.exchange().await;
    assert!(some["broker_token"].is_string());
}

/// Token and `broker_services` must agree: with no broker origin to render the URL against, the exchange fails closed instead of
/// signing a descriptor the capability is never told about.
#[tokio::test]
async fn a_granted_service_with_no_broker_origin_fails_the_exchange_with_no_token() {
    let w = world_with(&["acme"], "").await;
    seed_shared_secret(&w.pool, "k").await;
    w.service("acme", "shared", "active", Some("k")).await;
    w.grant("acme").await;
    let (s, body) = w.exchange().await;
    assert_eq!(s, 500, "{body}");
    assert!(body.get("broker_token").is_none() && body.get("token").is_none());
}
