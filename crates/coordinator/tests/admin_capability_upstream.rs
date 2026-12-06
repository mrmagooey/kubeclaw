//! Admin PUT/GET of a capability's `upstream` against a real admin server and Postgres (docs/specs/2026-11-09-v2-capability-upstream.md
//! sections 4 and 7). Fixture helpers are copied from tests/admin_registry.rs.

use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHasher, SaltString};
use argon2::Argon2;
use kubeclaw_broker::{Catalog, KeyRing};
use kubeclaw_coordinator::{admin_router, AdminState, ConnectionRegistry, LocalAuthenticator};
use kubeclaw_policy::SqlPolicyEngine;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

const DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn catalog() -> Catalog {
    serde_json::from_value(json!({ "entries": [
        {"id": "mcp-static", "host": "mcp.example.com", "port": 443, "scheme": "https", "position": "header", "base_url_envs": {},
         "credential_ref": {"kind": "Secret", "name": "broker-credentials", "key": "mcp-static-token"}},
        {"id": "mcp-pass", "host": "pass.example.com", "port": 443, "scheme": "https", "position": "header", "base_url_envs": {}},
        {"id": "mcp-plain", "host": "plain.example.com", "port": 8080, "scheme": "http", "position": "header", "base_url_envs": {}},
        {"id": "rng", "cidr": "10.0.0.0/8", "ports": [80]},
        {"id": "tun", "tunnel_host": "tcp-echo", "tunnel_port": 9000},
        {"id": "ver", "algorithm": "hmac_sha256", "credential_ref": {"kind": "Secret", "name": "s", "key": "k"}},
        {"id": "pub", "public": {"any_public": true}},
        {"id": "tcpe", "tcp": {"hosts": ["x.example"], "ports": [25]}}
    ]})).expect("test catalog")
}

async fn seed_admin(pool: &PgPool) {
    let salt = SaltString::generate(&mut OsRng);
    let hash = Argon2::default().hash_password(b"admin password 123", &salt).unwrap().to_string();
    let id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status, password_hash) VALUES ('admin', 'active', $1) RETURNING id"#,
    )
    .bind(&hash)
    .fetch_one(pool)
    .await
    .unwrap();
    let role = Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)").bind(role).bind(format!("r-{role}")).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'admin', 'admin:capabilities')").bind(role).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)").bind(role).bind(id.to_string()).execute(pool).await.unwrap();
}

struct Admin {
    addr: std::net::SocketAddr,
    client: reqwest::Client,
    token: String,
    _g: kubeclaw_test_support::Guard,
}

async fn admin() -> Admin {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    seed_admin(&pool).await;
    let state = Arc::new(AdminState::new(
        Arc::new(LocalAuthenticator::new(pool.clone())),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        pool,
        Arc::new(catalog()),
        Arc::new(ConnectionRegistry::new()),
        KeyRing::generate("k1"),
        Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
        kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
        kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
    ));
    let app = admin_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = reqwest::Client::new();
    let token = client
        .post(format!("http://{addr}/v1/session"))
        .json(&json!({"type": "local", "username": "admin", "password": "admin password 123"}))
        .send().await.unwrap().json::<Value>().await.unwrap()["token"].as_str().unwrap().to_string();
    Admin { addr, client, token, _g: g }
}

fn manifest(name: &str, endpoint: &str, upstream: Option<Value>) -> Value {
    let mut m = json!({
        "name": name, "image": format!("ghcr.io/kubeclaw/{name}@sha256:{DIGEST}"),
        "endpoint": endpoint, "credentials": [], "hooks": []
    });
    if let Some(u) = upstream {
        m["upstream"] = u;
    }
    m
}

async fn put(a: &Admin, name: &str, body: &Value) -> (u16, Value) {
    let r = a.client.put(format!("http://{}/admin/registry/capabilities/{name}", a.addr)).bearer_auth(&a.token).json(body).send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

#[tokio::test]
async fn upstream_round_trips_on_put_get_and_list_and_the_unrouted_control_has_no_member() {
    let a = admin().await;
    let (s, body) = put(&a, "mcpx", &manifest("mcpx", "https://mcp.example.com/v1/mcp", Some(json!({"credential": "mcp-static"})))).await;
    assert_eq!((s, &body["upstream"]), (201, &json!({"credential": "mcp-static"})), "{body}");
    assert!(body["warnings"] == serde_json::json!([]), "a routed https endpoint draws no warning (the member is omitted when empty): {body}");
    let got: Value = a.client.get(format!("http://{}/admin/registry/capabilities/mcpx", a.addr)).bearer_auth(&a.token).send().await.unwrap().json().await.unwrap();
    assert_eq!(got["upstream"], json!({"credential": "mcp-static"}));
    let list: Value = a.client.get(format!("http://{}/admin/registry/capabilities", a.addr)).bearer_auth(&a.token).send().await.unwrap().json().await.unwrap();
    assert!(list.to_string().contains("\"upstream\":{\"credential\":\"mcp-static\"}"), "{list}");
    let (s, body) = put(&a, "plainx", &manifest("plainx", "http://plainx:8080/mcp", None)).await;
    assert_eq!(s, 201, "{body}");
    assert!(body.get("upstream").is_none(), "{body}");
    // A passthrough Host entry is accepted.
    let (s, body) = put(&a, "passx", &manifest("passx", "https://pass.example.com/mcp", Some(json!({"credential": "mcp-pass"})))).await;
    assert_eq!(s, 201, "{body}");
}

#[tokio::test]
async fn each_invalid_upstream_is_a_400_invalid_manifest_with_the_exact_message() {
    let a = admin().await;
    let ok = "https://mcp.example.com/mcp";
    let cases: Vec<(Value, String)> = vec![
        (manifest("bad", ok, Some(json!({"credential": "nope"}))), "upstream credential nope is not in the broker catalog".into()),
        (manifest("bad", ok, Some(json!({"credential": "rng"}))), "upstream credential rng is a range entry; upstream needs a host entry".into()),
        (manifest("bad", ok, Some(json!({"credential": "tun"}))), "upstream credential tun is a tunnel entry; upstream needs a host entry".into()),
        (manifest("bad", ok, Some(json!({"credential": "ver"}))), "upstream credential ver is a verify entry; upstream needs a host entry".into()),
        (manifest("bad", ok, Some(json!({"credential": "pub"}))), "upstream credential pub is a public entry; upstream needs a host entry".into()),
        (manifest("bad", ok, Some(json!({"credential": "tcpe"}))), "upstream credential tcpe is a tcp entry; upstream needs a host entry".into()),
        (manifest("bad", "http://mcp.example.com/mcp", Some(json!({"credential": "mcp-static"}))), "endpoint http://mcp.example.com:80 does not match upstream credential mcp-static (https://mcp.example.com:443)".into()),
        (manifest("bad", "https://mcp.example.com:8443/mcp", Some(json!({"credential": "mcp-static"}))), "endpoint https://mcp.example.com:8443 does not match upstream credential mcp-static (https://mcp.example.com:443)".into()),
        (manifest("bad", "https://u:p@mcp.example.com/mcp", Some(json!({"credential": "mcp-static"}))), "endpoint must not contain userinfo".into()),
        (manifest("bad", "https://mcp.example.com/mcp#f", Some(json!({"credential": "mcp-static"}))), "endpoint must not contain a fragment".into()),
        (manifest("bad", "not a url", Some(json!({"credential": "mcp-static"}))), "endpoint is not a valid URL".into()),
    ];
    for (body, want) in cases {
        let (s, v) = put(&a, "bad", &body).await;
        assert_eq!(s, 400, "{want}: {v}");
        assert_eq!(v["code"], "invalid_manifest", "{v}");
        assert_eq!(v["message"], want.as_str(), "{v}");
        assert_eq!(v["field"], "upstream", "{v}");
    }
    // Companions.
    for (field, patch) in [
        ("hooks", json!({"hooks": ["kubeclaw.on_turn_pre"]})),
        ("user_credentials", json!({"user_credentials": ["svc"]})),
        ("uses", json!({"uses": {"llm": true}})),
        ("identity_claims", json!({"identity_claims": {"username": true}})),
        // The companion rule outranks the other validators: an INVALID identity_claims (groups with neither prefixes nor sources),
        // a workload (whose host rule the catalog host would fail) and a valid credentials list all say "cannot be combined".
        ("identity_claims", json!({"identity_claims": {"groups": {}}})),
        ("workload", json!({"workload": {"namespace": "ns1", "service_account": "sa"}})),
        ("credentials", json!({"credentials": ["mcp-pass"]})),
    ] {
        let mut m = manifest("bad", ok, Some(json!({"credential": "mcp-static"})));
        for (k, v) in patch.as_object().unwrap() {
            m[k] = v.clone();
        }
        let (s, v) = put(&a, "bad", &m).await;
        assert_eq!(s, 400, "{field}: {v}");
        assert_eq!(v["message"], format!("upstream cannot be combined with {field}").as_str(), "{v}");
    }
    // Schema: an unknown member of upstream is refused by the schema (400), and nothing was stored.
    let (s, _) = put(&a, "bad", &manifest("bad", ok, Some(json!({"credential": "mcp-static", "url": "x"})))).await;
    assert_eq!(s, 400);
    let r = a.client.get(format!("http://{}/admin/registry/capabilities/bad", a.addr)).bearer_auth(&a.token).send().await.unwrap();
    assert_eq!(r.status(), 404, "a refused PUT stores nothing");
}

#[tokio::test]
async fn a_non_cluster_endpoint_without_upstream_warns_and_the_cluster_shapes_do_not() {
    let a = admin().await;
    let w = "endpoint host mcp.example.net is not a cluster service name: the KubeClaw identity token for this capability is sent to it; register a third-party server with upstream";
    let (s, v) = put(&a, "ext", &manifest("ext", "https://mcp.example.net/mcp", None)).await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(v["warnings"], json!([w]), "{v}");
    let (_, v) = put(&a, "ip", &manifest("ip", "https://10.0.0.5/mcp", None)).await;
    assert!(v["warnings"][0].as_str().unwrap().starts_with("endpoint host 10.0.0.5 is not a cluster service name"), "{v}");
    for (name, endpoint) in [("c1", "https://a.b.svc.cluster.local/mcp"), ("c2", "https://a.b.svc/mcp"), ("c3", "https://a.b/mcp"), ("c4", "https://echo/mcp")] {
        let (s, v) = put(&a, name, &manifest(name, endpoint, None)).await;
        assert!(s == 201 && v["warnings"] == serde_json::json!([]), "{endpoint}: {v}");
    }
    // upstream, workload: no D8-style warning. The plain-http warning still applies for an http entry.
    let (_, v) = put(&a, "routed", &manifest("routed", "http://plain.example.com:8080/mcp", Some(json!({"credential": "mcp-plain"})))).await;
    assert_eq!(v["warnings"].as_array().unwrap().len(), 1, "{v}");
    assert!(v["warnings"][0].as_str().unwrap().contains("plain http"), "{v}");
    let mut wl = manifest("wl", "https://wl.ns1.svc.cluster.local/mcp", None);
    wl["workload"] = json!({"namespace": "ns1", "service_account": "sa"});
    let (s, v) = put(&a, "wl", &wl).await;
    assert!(s == 201 && !v["warnings"].to_string().contains("not a cluster service name"), "{v}");
}
