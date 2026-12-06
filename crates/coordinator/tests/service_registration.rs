//! Registry validation for service names in `credentials` and for `user_services` (spec 5.1).

mod common;

use common::{http_login, seed_service, spawn_admin_server, SeedService};
use kubeclaw_broker::Catalog;
use kubeclaw_test_support::fixtures::{grant_role_verb, insert_local_user};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

const PW: &str = "correct-horse-battery-1";

struct W {
    addr: std::net::SocketAddr,
    token: String,
    pool: PgPool,
    http: reqwest::Client,
    _g: kubeclaw_test_support::Guard,
}

async fn world() -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let admin = insert_local_user(&pool, "root", PW).await;
    for grant in ["admin:tools", "admin:capabilities"] {
        grant_role_verb(&pool, "user", &admin.to_string(), "admin", grant).await;
    }
    let addr = spawn_admin_server(pool.clone()).await;
    let token = http_login(addr, "root", PW).await;
    W {
        addr,
        token,
        pool,
        http: reqwest::Client::new(),
        _g: g,
    }
}

fn tool(name: &str, credentials: &[&str], user_services: bool, schema: Value) -> Value {
    let mut m = json!({
        "name": name,
        "image": format!("registry.example/{name}@sha256:{}", "0".repeat(64)),
        "description": "d",
        "args_json_schema": schema,
        "credentials": credentials,
        "timeout_seconds": 30,
        "needs_workspace": false,
    });
    if user_services {
        m["user_services"] = json!(true);
    }
    m
}

fn with_service_param() -> Value {
    json!({"type": "object", "properties": {"service": {"type": "string"}}})
}

impl W {
    async fn put(&self, kind: &str, name: &str, body: &Value) -> reqwest::Response {
        self.http
            .put(format!("http://{}/admin/registry/{kind}/{name}", self.addr))
            .bearer_auth(&self.token)
            .json(body)
            .send()
            .await
            .unwrap()
    }
    async fn get(&self, kind: &str, name: &str) -> Value {
        self.http
            .get(format!("http://{}/admin/registry/{kind}/{name}", self.addr))
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }
    async fn service(&self, name: &str, owner: Option<Uuid>) {
        seed_service(
            &self.pool,
            &SeedService {
                id: Uuid::new_v4(),
                name,
                owner,
                scope: "per_user",
                status: "active",
                shared_secret: None,
            },
        )
        .await;
    }
}

#[tokio::test]
async fn a_tool_may_name_an_operator_service_in_credentials_and_an_unknown_name_is_still_refused() {
    let w = world().await;
    w.service("crm", None).await;
    let ok = w
        .put(
            "tools",
            "crm_lookup",
            &tool("crm_lookup", &["crm"], false, json!({"type": "object"})),
        )
        .await;
    assert_eq!(ok.status(), 201, "{}", ok.text().await.unwrap());
    let bad = w
        .put(
            "tools",
            "other_tool",
            &tool(
                "other_tool",
                &["no-such-credential"],
                false,
                json!({"type": "object"}),
            ),
        )
        .await;
    assert_eq!(bad.status(), 400);
    let text = bad.text().await.unwrap();
    assert!(
        text.contains("not in the broker catalog") && !text.contains("no-such-credential"),
        "{text}"
    );
}

#[tokio::test]
async fn only_operator_services_count_a_users_service_name_is_not_a_valid_credential() {
    let w = world().await;
    let alice = common::insert_user(&w.pool, "alice").await.0;
    w.service("mine", Some(alice)).await;
    let r = w
        .put(
            "tools",
            "t",
            &tool("t", &["mine"], false, json!({"type": "object"})),
        )
        .await;
    assert_eq!(
        r.status(),
        400,
        "a manifest credential may never name a user's own service"
    );
}

#[tokio::test]
async fn user_services_requires_a_string_service_parameter_and_round_trips() {
    let w = world().await;
    for schema in [
        json!({"type": "object"}),
        json!({"type": "object", "properties": {"service": {"type": "integer"}}}),
        json!({"type": "object", "properties": {"other": {"type": "string"}}}),
    ] {
        let r = w
            .put("tools", "t", &tool("t", &[], true, schema.clone()))
            .await;
        assert_eq!(r.status(), 400, "{schema}");
        assert!(r.text().await.unwrap().contains("service"));
    }
    let ok = w
        .put("tools", "t", &tool("t", &[], true, with_service_param()))
        .await;
    assert_eq!(ok.status(), 201);
    assert_eq!(w.get("tools", "t").await["user_services"], true);
    // A tool without the flag may have any schema and reports no flag.
    assert_eq!(
        w.put(
            "tools",
            "plain",
            &tool("plain", &[], false, json!({"type": "object"}))
        )
        .await
        .status(),
        201
    );
    assert!(w.get("tools", "plain").await.get("user_services").is_none());
}

#[tokio::test]
async fn a_capability_may_name_an_operator_service() {
    let w = world().await;
    w.service("crm", None).await;
    let body = json!({
        "name": "ext",
        "image": format!("registry.example/ext@sha256:{}", "0".repeat(64)),
        "endpoint": "http://ext.acme-docs.svc.cluster.local:8080/mcp",
        "hooks": [],
        "credentials": ["crm"],
    });
    let r = w.put("capabilities", "ext", &body).await;
    assert_eq!(r.status(), 201, "{}", r.text().await.unwrap());
    let mut bad = body.clone();
    bad["name"] = json!("ext2");
    bad["credentials"] = json!(["nope"]);
    assert_eq!(w.put("capabilities", "ext2", &bad).await.status(), 400);
}

#[tokio::test]
async fn the_startup_drift_check_does_not_flag_an_operator_service_name() {
    use kubeclaw_coordinator::admin::catalog_drift::find_catalog_drift;
    let w = world().await;
    w.service("crm", None).await;
    assert_eq!(
        w.put(
            "tools",
            "crm_lookup",
            &tool("crm_lookup", &["crm"], false, json!({"type": "object"}))
        )
        .await
        .status(),
        201
    );
    let drift = find_catalog_drift(&w.pool, &Catalog::default())
        .await
        .unwrap();
    assert!(drift.is_empty(), "{drift:?}");
    // Positive control: with the service gone the same manifest IS drifted.
    sqlx::query("DELETE FROM service")
        .execute(&w.pool)
        .await
        .unwrap();
    let drift = find_catalog_drift(&w.pool, &Catalog::default())
        .await
        .unwrap();
    assert_eq!(drift.len(), 1);
    assert_eq!(drift[0].credential_id, "crm");
}
