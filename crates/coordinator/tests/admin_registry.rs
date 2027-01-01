//! Integration tests for the registry admin routes
//! (crates/coordinator/src/admin/registry_routes.rs): a real admin REST
//! server, a real Postgres (a database cloned from the shared `kubeclaw-test-support` template), and a real `Catalog` built
//! in-process (no JSON file on disk needed -- `Catalog { entries }` is a
//! plain public struct).
//!
//! Fixture helpers are copied from `tests/admin_auth.rs`, per that file's
//! own stated convention, with `spawn_admin_server` taking a `Catalog`
//! parameter these tests need to vary.

use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHasher, SaltString};
use argon2::Argon2;
use kubeclaw_broker::{Catalog, CatalogEntry, CredentialPosition, Destination, KeyRing};
use kubeclaw_coordinator::{admin_router, AdminState, ConnectionRegistry, LocalAuthenticator};
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::PrincipalId;
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

mod common;
use common::shared_log_buf;

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

async fn seed_local_user(pool: &PgPool, username: &str, password: &str) -> PrincipalId {
    let salt = SaltString::generate(&mut OsRng);
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .unwrap()
        .to_string();
    let id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status, password_hash) VALUES ($1, 'active', $2) RETURNING id"#,
    )
    .bind(username)
    .bind(&hash)
    .fetch_one(pool)
    .await
    .expect("insert local user");
    PrincipalId(id)
}

async fn grant(pool: &PgPool, principal: &PrincipalId, verb: &str, resource: &str) {
    let role_id = Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
        .bind(role_id)
        .bind(format!("test-role-{role_id}"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, $2, $3)")
        .bind(role_id)
        .bind(verb)
        .bind(resource)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
    )
    .bind(role_id)
    .bind(principal.0.to_string())
    .execute(pool)
    .await
    .unwrap();
}

fn catalog_with(ids: &[&str]) -> Catalog {
    Catalog {
        entries: ids
            .iter()
            .map(|id| CatalogEntry {
                requests: None,
                websocket: false,
                id: id.to_string(),
                destination: Destination::Host {
                    host: "example.com".to_string(),
                    port: 443,
                },
                scheme: Default::default(),
                position: CredentialPosition::Header,
                base_url_envs: Default::default(),
                credential_ref: None,
            })
            .collect(),
    }
}

/// A catalog with one ordinary `Host` entry (`echo-passthrough`) and one
/// `Destination::Tunnel` entry (`tunnel-echo`), for T13(i)'s registration
/// gate: a tool/capability manifest naming the tunnel entry must be
/// refused, while one naming the host entry (or none at all) still
/// succeeds.
fn catalog_with_a_tunnel_entry() -> Catalog {
    Catalog {
        entries: vec![
            CatalogEntry {
                requests: None,
                websocket: false,
                id: "tunnel-echo".to_string(),
                destination: Destination::Tunnel {
                    tunnel_host: "tcp-echo".to_string(),
                    tunnel_port: 9000,
                },
                scheme: Default::default(),
                position: CredentialPosition::Header,
                base_url_envs: Default::default(),
                credential_ref: None,
            },
            CatalogEntry {
                requests: None,
                websocket: false,
                id: "echo-passthrough".to_string(),
                destination: Destination::Host {
                    host: "example.com".to_string(),
                    port: 443,
                },
                scheme: Default::default(),
                position: CredentialPosition::Header,
                base_url_envs: Default::default(),
                credential_ref: None,
            },
        ],
    }
}

/// Risk 97 gap-closure, same shape as `catalog_with_a_tunnel_entry` above:
/// an ordinary `Host` entry (`echo-passthrough`) and one
/// `Destination::Verify` entry (`slack-verify`) -- a verify secret is
/// destination-less (pure local HMAC computation, no upstream to dial) and
/// exists solely for the broker's own `POST /verify/:entry_id`; a
/// tool/capability manifest naming it must be refused at registration,
/// exactly like a tunnel entry.
fn catalog_with_a_verify_entry() -> Catalog {
    Catalog {
        entries: vec![
            CatalogEntry {
                requests: None,
                websocket: false,
                id: "slack-verify".to_string(),
                destination: Destination::Verify {
                    algorithm: "hmac_sha256".to_string(),
                },
                scheme: Default::default(),
                position: CredentialPosition::Header,
                base_url_envs: Default::default(),
                credential_ref: None,
            },
            CatalogEntry {
                requests: None,
                websocket: false,
                id: "echo-passthrough".to_string(),
                destination: Destination::Host {
                    host: "example.com".to_string(),
                    port: 443,
                },
                scheme: Default::default(),
                position: CredentialPosition::Header,
                base_url_envs: Default::default(),
                credential_ref: None,
            },
        ],
    }
}

async fn spawn_admin_server(pool: PgPool, catalog: Catalog) -> std::net::SocketAddr {
    let state = Arc::new(AdminState::new(
        Arc::new(LocalAuthenticator::new(pool.clone())),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        pool,
        Arc::new(catalog),
        Arc::new(ConnectionRegistry::new()),
        KeyRing::generate("k1"),
        Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
        kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
        kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
    ));
    let app = admin_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

async fn login(
    client: &reqwest::Client,
    addr: std::net::SocketAddr,
    username: &str,
    password: &str,
) -> String {
    client
        .post(format!("http://{addr}/v1/session"))
        .json(&serde_json::json!({ "type": "local", "username": username, "password": password }))
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string()
}

const REAL_DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn tool_json(name: &str, credentials: &[&str]) -> serde_json::Value {
    serde_json::json!({
        "name": name,
        "image": format!("ghcr.io/kubeclaw/{name}@sha256:{REAL_DIGEST}"),
        "description": "a test tool",
        "args_json_schema": {"type": "object"},
        "credentials": credentials,
        "resources": {},
        "timeout_seconds": 30,
        "needs_workspace": false
    })
}

#[tokio::test]
async fn put_tool_then_get_then_list_then_delete_round_trips() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:tools").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&["echo-passthrough"])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let body = tool_json("http_get", &["echo-passthrough"]);
    let put = client
        .put(format!("http://{addr}/admin/registry/tools/http_get"))
        .bearer_auth(&token)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(
        put.status(),
        201,
        "a fresh PUT must be 201: {:?}",
        put.text().await
    );

    let get = client
        .get(format!("http://{addr}/admin/registry/tools/http_get"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(get.status(), 200);
    let fetched: serde_json::Value = get.json().await.unwrap();
    assert_eq!(fetched["name"], "http_get");

    let list = client
        .get(format!("http://{addr}/admin/registry/tools"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    let listed: Vec<serde_json::Value> = list.json::<serde_json::Value>().await.unwrap()["items"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(listed.len(), 1);

    let delete = client
        .delete(format!("http://{addr}/admin/registry/tools/http_get"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(delete.status(), 204);

    let get_after = client
        .get(format!("http://{addr}/admin/registry/tools/http_get"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(get_after.status(), 404);
}

#[tokio::test]
async fn put_replaces_an_existing_tool_and_reports_200_not_201() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:tools").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&["echo-passthrough"])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let put1 = client
        .put(format!("http://{addr}/admin/registry/tools/http_get"))
        .bearer_auth(&token)
        .json(&tool_json("http_get", &["echo-passthrough"]))
        .send()
        .await
        .unwrap();
    assert_eq!(put1.status(), 201, "control: the first PUT creates");

    let put2 = client
        .put(format!("http://{addr}/admin/registry/tools/http_get"))
        .bearer_auth(&token)
        .json(&tool_json("http_get", &["echo-passthrough"]))
        .send()
        .await
        .unwrap();
    assert_eq!(
        put2.status(),
        200,
        "a PUT that replaces an existing row must be 200, not 201"
    );

    let list = client
        .get(format!("http://{addr}/admin/registry/tools"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    let listed: Vec<serde_json::Value> = list.json::<serde_json::Value>().await.unwrap()["items"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(listed.len(), 1, "an upsert must not create a second row");
}

/// R5: each per-kind grant gates its own kind and not the others; `admin:*`
/// gates all three. Mutation that must make this fail: change
/// the `Access::Grant` entry of `PUT /admin/registry/capabilities/:name` (or
/// any other kind's route) in the admin access table to `"admin:tools"`
/// instead of its own kind's grant string.
#[tokio::test]
async fn each_per_kind_grant_gates_only_its_own_kind_and_admin_star_gates_all_three() {
    let (pool, _c) = test_pool().await;
    let tools_only = seed_local_user(&pool, "tools-admin", "tools password 123").await;
    grant(&pool, &tools_only, "admin", "admin:tools").await;
    let superadmin = seed_local_user(&pool, "superadmin", "super password 123").await;
    grant(&pool, &superadmin, "admin", "admin:*").await;

    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let tools_token = login(&client, addr, "tools-admin", "tools password 123").await;
    let super_token = login(&client, addr, "superadmin", "super password 123").await;

    let channel_body = serde_json::json!({
        "type": "http", "image": format!("ghcr.io/kubeclaw/kubeclaw-channel-http@sha256:{REAL_DIGEST}"),
        "credential_mode": "brokered", "verification": "none", "allowed_entries": [],
        "features": {"streaming": false, "attachments": false, "threads": false, "reactions": false, "max_message_bytes": 1024}
    });

    // The property under test: a tools-only grant does not reach channels.
    let denied = client
        .put(format!("http://{addr}/admin/registry/channels/http"))
        .bearer_auth(&tools_token)
        .json(&channel_body)
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 403);

    // Positive control, same request, admin:* principal: succeeds.
    let allowed = client
        .put(format!("http://{addr}/admin/registry/channels/http"))
        .bearer_auth(&super_token)
        .json(&channel_body)
        .send()
        .await
        .unwrap();
    assert_eq!(
        allowed.status(),
        201,
        "admin:* must cover every kind: {:?}",
        allowed.text().await
    );
}

/// R3/R4: the API must never accept a floating-tag or `:e2e` image, even
/// though the e2e-only DB relaxation admits `:e2e` in the throwaway e2e
/// database. Mutation that must make this fail: delete the
/// `validate(SchemaKind::ManifestTool, body)` call in
/// `validate_tool_manifest`.
#[tokio::test]
async fn putting_a_tool_with_an_e2e_tag_or_a_floating_tag_is_400() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:tools").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    // Positive control: a real digest-pinned image is accepted.
    let ok = client
        .put(format!("http://{addr}/admin/registry/tools/http_get"))
        .bearer_auth(&token)
        .json(&tool_json("http_get", &[]))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 201);

    for bad_image in ["tool-http-get:e2e", "ghcr.io/kubeclaw/other:latest"] {
        let mut body = tool_json("other_tool", &[]);
        body["image"] = serde_json::json!(bad_image);
        let resp = client
            .put(format!("http://{addr}/admin/registry/tools/other_tool"))
            .bearer_auth(&token)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "{bad_image:?} must be rejected");
    }
}

/// R3, the reserved-namespace check. Mutation that must make this fail:
/// delete the `validation::is_reserved_name` check in
/// `validate_tool_manifest`.
#[tokio::test]
async fn putting_a_tool_named_with_the_reserved_prefix_is_400_control_an_ordinary_name_is_201() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:tools").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let reserved = client
        .put(format!("http://{addr}/admin/registry/tools/kubeclaw_evil"))
        .bearer_auth(&token)
        .json(&tool_json("kubeclaw_evil", &[]))
        .send()
        .await
        .unwrap();
    assert_eq!(reserved.status(), 400);

    let ok = client
        .put(format!("http://{addr}/admin/registry/tools/http_get"))
        .bearer_auth(&token)
        .json(&tool_json("http_get", &[]))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 201);
}

/// R3, the reserved-namespace check applied to a channel *type* (not just
/// tool/capability names) -- `validate_channel_manifest` has its own call
/// to `validation::is_reserved_name`, separate from the tool/capability
/// call sites the test above exercises. Mutation that must make this fail:
/// delete the `validation::is_reserved_name` check in
/// `validate_channel_manifest`.
#[tokio::test]
async fn putting_a_channel_with_a_reserved_type_is_400_control_an_ordinary_type_is_201() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:channels").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let channel_body = |type_: &str| {
        serde_json::json!({
            "type": type_, "image": format!("ghcr.io/kubeclaw/kubeclaw-channel-{type_}@sha256:{REAL_DIGEST}"),
            "credential_mode": "brokered", "verification": "none", "allowed_entries": [],
            "features": {"streaming": false, "attachments": false, "threads": false, "reactions": false, "max_message_bytes": 1024}
        })
    };

    let reserved = client
        .put(format!(
            "http://{addr}/admin/registry/channels/kubeclaw-evil"
        ))
        .bearer_auth(&token)
        .json(&channel_body("kubeclaw-evil"))
        .send()
        .await
        .unwrap();
    assert_eq!(reserved.status(), 400);

    let ok = client
        .put(format!("http://{addr}/admin/registry/channels/http"))
        .bearer_auth(&token)
        .json(&channel_body("http"))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 201);
}

/// R3, the catalog credential-id check. Mutation that must make this fail:
/// delete the `validation::unknown_credential_ids` check in
/// `validate_tool_manifest`.
#[tokio::test]
async fn putting_a_tool_with_an_unknown_credential_id_is_400_control_a_known_id_is_201() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:tools").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&["echo-passthrough"])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let unknown = client
        .put(format!("http://{addr}/admin/registry/tools/http_get"))
        .bearer_auth(&token)
        .json(&tool_json("http_get", &["typo-cred"]))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), 400);

    let known = client
        .put(format!("http://{addr}/admin/registry/tools/http_get"))
        .bearer_auth(&token)
        .json(&tool_json("http_get", &["echo-passthrough"]))
        .send()
        .await
        .unwrap();
    assert_eq!(known.status(), 201);
}

/// T13(i), first gate: a tool manifest naming a `Destination::Tunnel`
/// catalog entry is refused at registration -- the connect handler's
/// TYP_TUNNEL requirement (Task 3) already makes a tool holding one
/// structurally unreachable at connect time, but this catches the
/// mismatch at the operator-facing registration surface instead. Mutation
/// that must make this fail: delete the
/// `validation::tunnel_or_verify_credential_ids` check in
/// `validate_tool_manifest`.
#[tokio::test]
async fn putting_a_tool_with_a_tunnel_credential_id_is_400_control_an_ordinary_host_id_is_201() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:tools").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with_a_tunnel_entry()).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let tunnel = client
        .put(format!("http://{addr}/admin/registry/tools/http_get"))
        .bearer_auth(&token)
        .json(&tool_json("http_get", &["tunnel-echo"]))
        .send()
        .await
        .unwrap();
    assert_eq!(tunnel.status(), 400);

    // Positive control: an ordinary Host-destination credential still
    // registers fine against the very same catalog.
    let host = client
        .put(format!("http://{addr}/admin/registry/tools/http_get"))
        .bearer_auth(&token)
        .json(&tool_json("http_get", &["echo-passthrough"]))
        .send()
        .await
        .unwrap();
    assert_eq!(host.status(), 201);
}

/// The PUT route has a single validation path for both create and update
/// (`validate_tool_manifest` runs before `registry::put_tool` ever learns
/// whether the row exists) -- this pins that an UPDATE cannot smuggle in a
/// tunnel credential id either. Mutation that must make this fail:
/// short-circuit the tunnel check on the update branch only.
#[tokio::test]
async fn put_tool_update_also_refuses_a_tunnel_credential_id() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:tools").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with_a_tunnel_entry()).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let create = client
        .put(format!("http://{addr}/admin/registry/tools/http_get"))
        .bearer_auth(&token)
        .json(&tool_json("http_get", &["echo-passthrough"]))
        .send()
        .await
        .unwrap();
    assert_eq!(
        create.status(),
        201,
        "control: the row exists before the update attempt"
    );

    let update = client
        .put(format!("http://{addr}/admin/registry/tools/http_get"))
        .bearer_auth(&token)
        .json(&tool_json("http_get", &["tunnel-echo"]))
        .send()
        .await
        .unwrap();
    assert_eq!(update.status(), 400);
}

/// Risk 97 gap-closure, admin-time parity: a tool manifest naming a
/// `Destination::Verify` catalog entry is refused at registration, same as
/// a Tunnel entry above -- a verify-only entry has no upstream to dial
/// either, exists solely for the broker's own `POST /verify/:entry_id`, and
/// `jobs::credential_ids` already refuses it at dispatch time. Without this
/// check a manifest naming it would get 201 and only fail the first time
/// something tried to invoke it. Mutation that must make this fail: delete
/// the `Destination::Verify` arm from
/// `validation::tunnel_or_verify_credential_ids`'s match.
#[tokio::test]
async fn putting_a_tool_with_a_verify_credential_id_is_400_control_an_ordinary_host_id_is_201() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:tools").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with_a_verify_entry()).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let verify = client
        .put(format!("http://{addr}/admin/registry/tools/http_get"))
        .bearer_auth(&token)
        .json(&tool_json("http_get", &["slack-verify"]))
        .send()
        .await
        .unwrap();
    assert_eq!(verify.status(), 400);

    // Positive control: an ordinary Host-destination credential still
    // registers fine against the very same catalog.
    let host = client
        .put(format!("http://{addr}/admin/registry/tools/http_get"))
        .bearer_auth(&token)
        .json(&tool_json("http_get", &["echo-passthrough"]))
        .send()
        .await
        .unwrap();
    assert_eq!(host.status(), 201);
}

/// R3/R-l: `args_json_schema` is a schema itself, not just any JSON object
/// -- a malformed one (here, a nested `"type": "nope"` that
/// `manifest-tool.schema.json`'s bare `{"type":"object"}` check never
/// looks inside) would otherwise reach the Anthropic API's `input_schema`
/// verbatim on every turn. Mutation that must make this fail: delete the
/// `validate_args_json_schema` call in `validate_tool_manifest`.
#[tokio::test]
async fn putting_a_tool_with_a_malformed_args_json_schema_is_400_control_a_well_formed_one_is_201()
{
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:tools").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let mut malformed = tool_json("http_get", &[]);
    malformed["args_json_schema"] =
        serde_json::json!({"type": "object", "properties": {"x": {"type": "nope"}}});
    let bad = client
        .put(format!("http://{addr}/admin/registry/tools/http_get"))
        .bearer_auth(&token)
        .json(&malformed)
        .send()
        .await
        .unwrap();
    assert_eq!(
        bad.status(),
        400,
        "a malformed nested schema must be rejected"
    );

    let ok = client
        .put(format!("http://{addr}/admin/registry/tools/http_get"))
        .bearer_auth(&token)
        .json(&tool_json("http_get", &[]))
        .send()
        .await
        .unwrap();
    assert_eq!(
        ok.status(),
        201,
        "a well-formed schema must still be accepted"
    );
}

/// R3, the capability hook-name check. Mutation that must make this fail:
/// delete the `validation::unknown_hooks` check in
/// `validate_capability_manifest`.
#[tokio::test]
async fn putting_a_capability_with_an_unknown_hook_is_400_control_a_known_hook_is_201() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:capabilities").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let cap = |hooks: &[&str]| {
        serde_json::json!({
            "name": "echo", "image": format!("ghcr.io/kubeclaw/echo@sha256:{REAL_DIGEST}"),
            "endpoint": "http://capability-echo:8080/mcp", "credentials": [], "hooks": hooks
        })
    };

    let unknown = client
        .put(format!("http://{addr}/admin/registry/capabilities/echo"))
        .bearer_auth(&token)
        .json(&cap(&["kubeclaw/on_bogus"]))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), 400);

    let known = client
        .put(format!("http://{addr}/admin/registry/capabilities/echo"))
        .bearer_auth(&token)
        .json(&cap(&["kubeclaw/on_turn_pre"]))
        .send()
        .await
        .unwrap();
    assert_eq!(known.status(), 201);
}

#[tokio::test]
async fn putting_a_capability_declaring_the_lifecycle_hooks_is_201() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:capabilities").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let body = serde_json::json!({
        "name": "echo", "image": format!("ghcr.io/kubeclaw/echo@sha256:{REAL_DIGEST}"),
        "endpoint": "http://capability-echo:8080/mcp", "credentials": [],
        "hooks": ["kubeclaw/on_principal_disabled", "kubeclaw/on_principal_enabled", "kubeclaw/on_principal_erased"]
    });
    let r = client
        .put(format!("http://{addr}/admin/registry/capabilities/echo"))
        .bearer_auth(&token)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let stored: Vec<String> = sqlx::query_scalar(
        "SELECT unnest(hooks) FROM capability_manifest WHERE name = 'echo' ORDER BY 1",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(stored.len(), 3);
}

/// #130: the dotted aliases are accepted and stored as declared; both spellings of one hook are a 400.
#[tokio::test]
async fn putting_dotted_hook_aliases_is_201_and_both_spellings_of_one_hook_is_400() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:capabilities").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let put = |hooks: &[&str]| {
        let body = serde_json::json!({
            "name": "echo", "image": format!("ghcr.io/kubeclaw/echo@sha256:{REAL_DIGEST}"),
            "endpoint": "http://capability-echo:8080/mcp", "credentials": [], "hooks": hooks
        });
        let client = client.clone();
        let token = token.clone();
        async move {
            client
                .put(format!("http://{addr}/admin/registry/capabilities/echo"))
                .bearer_auth(&token)
                .json(&body)
                .send()
                .await
                .unwrap()
        }
    };
    let both = put(&["kubeclaw/on_attachment", "kubeclaw.on_attachment"]).await;
    assert_eq!(both.status(), 400);
    let text = both.text().await.unwrap();
    assert!(text.contains("kubeclaw.on_attachment"), "{text}");
    let dotted = put(&["kubeclaw.on_attachment", "kubeclaw/on_turn_pre"]).await;
    assert_eq!(
        dotted.status(),
        201,
        "dotted and slash of DIFFERENT hooks mix"
    );
    let stored: Vec<String> = sqlx::query_scalar(
        "SELECT unnest(hooks) FROM capability_manifest WHERE name = 'echo' ORDER BY 1",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        stored,
        vec!["kubeclaw.on_attachment", "kubeclaw/on_turn_pre"]
    );
    let bogus = put(&["kubeclaw.on_bogus"]).await;
    assert_eq!(bogus.status(), 400);
}

fn capability_json(name: &str, credentials: &[&str]) -> serde_json::Value {
    serde_json::json!({
        "name": name,
        "image": format!("ghcr.io/kubeclaw/{name}@sha256:{REAL_DIGEST}"),
        "endpoint": "http://capability-echo:8080/mcp",
        "credentials": credentials,
        "hooks": []
    })
}

/// R3, the reserved-namespace check applied to a capability *name* -- the
/// same `validation::is_reserved_name` call site as the tool-name test
/// above, but `validate_capability_manifest`'s own call to it, not
/// `validate_tool_manifest`'s. Mutation that must make this fail: delete
/// the `validation::is_reserved_name` check in `validate_capability_manifest`.
#[tokio::test]
async fn putting_a_capability_named_with_the_reserved_prefix_is_400_control_an_ordinary_name_is_201(
) {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:capabilities").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let reserved = client
        .put(format!(
            "http://{addr}/admin/registry/capabilities/kubeclaw_evil"
        ))
        .bearer_auth(&token)
        .json(&capability_json("kubeclaw_evil", &[]))
        .send()
        .await
        .unwrap();
    assert_eq!(reserved.status(), 400);

    let ok = client
        .put(format!("http://{addr}/admin/registry/capabilities/echo"))
        .bearer_auth(&token)
        .json(&capability_json("echo", &[]))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 201);
}

/// #136: the put response carries the plain-http endpoint warning; an https endpoint gets none. Mutation that must
/// make this fail: drop the `endpoint_warnings` extend in the capability put route.
#[tokio::test]
async fn a_capability_put_with_an_http_endpoint_warns_and_an_https_one_does_not() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:capabilities").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let put = |name: &'static str, endpoint: &'static str| {
        let mut m = capability_json(name, &[]);
        m["endpoint"] = serde_json::json!(endpoint);
        client
            .put(format!("http://{addr}/admin/registry/capabilities/{name}"))
            .bearer_auth(&token)
            .json(&m)
            .send()
    };

    let r = put("plain", "http://plain.caps.svc.cluster.local:8080/mcp")
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let body: serde_json::Value = r.json().await.unwrap();
    assert_eq!(
        body["warnings"],
        serde_json::json!(["endpoint uses plain http; the identity and delegation tokens travel unencrypted (use https, or a service mesh, unless the endpoint is in-cluster)"])
    );

    let r = put("tls", "https://tls.caps.svc.cluster.local:8443/mcp")
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let text = r.text().await.unwrap();
    assert!(
        !text.contains("plain http"),
        "an https endpoint draws no http warning: {text}"
    );
}

/// `parallel_safe` (docs/specs/2026-11-08-v2-parallel-tool-calls.md 4.1, 11): accepted and returned, always present on GET, the schema
/// refuses a non-boolean, and the two ineffective combinations warn with the exact texts.
/// Mutation that must make this fail: drop the `parallel_safe_warnings` extend in `put_tool_route`.
#[tokio::test]
async fn parallel_safe_registers_round_trips_and_warns_only_where_it_cannot_take_effect() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:*").await;
    let addr = spawn_admin_server_with_ceiling(pool.clone(), catalog_with(&[]), 600).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let url = format!("http://{addr}/admin/registry/tools/fanout");
    let with = |ps: serde_json::Value, ra: bool, bg: bool| {
        let mut t = tool_json("fanout", &[]);
        t["parallel_safe"] = ps;
        t["requires_approval"] = serde_json::json!(ra);
        if bg {
            t["background"] = serde_json::json!({"deadline_seconds": 60});
        }
        t
    };
    // parallel_safe alone: created, NO warnings key
    let (s, text) = put_json(&client, url.clone(), &token, &with(serde_json::json!(true), false, false)).await;
    assert_eq!(s, 201, "{text}");
    let put: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert!(put.get("warnings").is_none(), "{text}");
    assert_eq!(put["parallel_safe"], true);
    let got: serde_json::Value = client.get(&url).bearer_auth(&token).send().await.unwrap().json().await.unwrap();
    assert_eq!(got["parallel_safe"], true);
    // + requires_approval: the approval warning
    let (s, text) = put_json(&client, url.clone(), &token, &with(serde_json::json!(true), true, false)).await;
    assert_eq!(s, 200, "{text}");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&text).unwrap()["warnings"],
        serde_json::json!(["parallel_safe has no effect while requires_approval is true (approval-gated calls run alone)"])
    );
    // + background (below the ceiling): the background tool's own timeout warning, then the parallel_safe one
    let (s, text) = put_json(&client, url.clone(), &token, &with(serde_json::json!(true), false, true)).await;
    assert_eq!(s, 200, "{text}");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&text).unwrap()["warnings"],
        serde_json::json!([
            "timeout_seconds is ignored for background tools (the Job runs for background.deadline_seconds)",
            "parallel_safe has no effect for a background tool (its start returns at once and tasks are created in call order)"
        ])
    );
    // both: approval first
    let (_, text) = put_json(&client, url.clone(), &token, &with(serde_json::json!(true), true, true)).await;
    let warnings = serde_json::from_str::<serde_json::Value>(&text).unwrap()["warnings"].clone();
    assert_eq!(warnings.as_array().unwrap().len(), 3, "{warnings}");
    assert_eq!(warnings[1], "parallel_safe has no effect while requires_approval is true (approval-gated calls run alone)");
    // parallel_safe false, requires_approval true: nothing to ignore -> no parallel_safe warning
    let (_, text) = put_json(&client, url.clone(), &token, &with(serde_json::json!(false), true, false)).await;
    assert!(serde_json::from_str::<serde_json::Value>(&text).unwrap().get("warnings").is_none(), "{text}");
    // GET always returns the field, false included
    let got: serde_json::Value = client.get(&url).bearer_auth(&token).send().await.unwrap().json().await.unwrap();
    assert_eq!(got["parallel_safe"], false);
    // the schema refuses a non-boolean
    for bad in [serde_json::json!("yes"), serde_json::json!(null), serde_json::json!(1)] {
        let (s, text) = put_json(&client, url.clone(), &token, &with(bad.clone(), false, false)).await;
        assert_eq!(s, 400, "{bad}: {text}");
    }
}

/// `parallel_tools` (4.3, 11): accepted and returned (always an array on GET), schema-refused spellings, and the overlap warnings.
/// Mutation that must make this fail: drop the `parallel_tools_warnings` extend in `put_capability_route`.
#[tokio::test]
async fn parallel_tools_registers_round_trips_and_warns_on_overlap_with_approval_tools() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:capabilities").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let url = format!("http://{addr}/admin/registry/capabilities/pt");
    let with = |parallel: serde_json::Value, approval: serde_json::Value| {
        let mut m = capability_json("pt", &[]);
        m["endpoint"] = serde_json::json!("https://pt.caps.svc.cluster.local:8443/mcp");
        m["parallel_tools"] = parallel;
        m["approval_tools"] = approval;
        m
    };
    let (s, text) = put_json(&client, url.clone(), &token, &with(serde_json::json!(["sleep"]), serde_json::json!([]))).await;
    assert_eq!(s, 201, "{text}");
    let put: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert!(put.get("warnings").is_none(), "{text}");
    assert_eq!(put["parallel_tools"], serde_json::json!(["sleep"]));
    let got: serde_json::Value = client.get(&url).bearer_auth(&token).send().await.unwrap().json().await.unwrap();
    assert_eq!(got["parallel_tools"], serde_json::json!(["sleep"]));
    // "*" beside a specific approval item is normal: no warning
    let (_, text) = put_json(&client, url.clone(), &token, &with(serde_json::json!(["*"]), serde_json::json!(["send"]))).await;
    assert!(serde_json::from_str::<serde_json::Value>(&text).unwrap().get("warnings").is_none(), "{text}");
    // the same name in both lists warns, exactly
    let (s, text) = put_json(&client, url.clone(), &token, &with(serde_json::json!(["send"]), serde_json::json!(["send"]))).await;
    assert_eq!(s, 200, "{text}");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&text).unwrap()["warnings"],
        serde_json::json!(["parallel_tools item send is also in approval_tools; gated calls run alone"])
    );
    // an absent field is returned as an explicit empty array
    let mut bare = capability_json("pt", &[]);
    bare["endpoint"] = serde_json::json!("https://pt.caps.svc.cluster.local:8443/mcp");
    let (_, text) = put_json(&client, url.clone(), &token, &bare).await;
    assert_eq!(serde_json::from_str::<serde_json::Value>(&text).unwrap()["parallel_tools"], serde_json::json!([]));
    // schema refusals
    let many: Vec<String> = (0..65).map(|i| format!("t{i}")).collect();
    for bad in [
        serde_json::json!(["a", "a"]),
        serde_json::json!(["kubeclaw/on_turn_pre"]),
        serde_json::json!(["kubeclaw.on_turn_post"]),
        serde_json::json!([""]),
        serde_json::json!(["a".repeat(65)]),
        serde_json::json!("*"),
        serde_json::json!(many),
    ] {
        let (s, text) = put_json(&client, url.clone(), &token, &with(bad.clone(), serde_json::json!([]))).await;
        assert_eq!(s, 400, "{bad}: {text}");
    }
}

/// The PUT that newly declares `kubeclaw.on_tool_call` warns (response and log); a re-PUT and a respelling do not.
/// Mutation that must make this fail: drop the `on_tool_call_warnings` extend in `put_capability_route`.
#[tokio::test]
async fn a_capability_put_that_newly_declares_on_tool_call_warns_and_logs_once() {
    let log = shared_log_buf();
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:capabilities").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let put = |name: &'static str, hooks: serde_json::Value| {
        let mut m = capability_json(name, &[]);
        m["endpoint"] = serde_json::json!("https://tc.caps.svc.cluster.local:8443/mcp");
        m["hooks"] = hooks;
        client
            .put(format!("http://{addr}/admin/registry/capabilities/{name}"))
            .bearer_auth(&token)
            .json(&m)
            .send()
    };
    let want = serde_json::json!(["capability tcg now receives tool arguments: kubeclaw.on_tool_call sees every tool call's validated arguments before the approval prompt"]);
    let r = put("tcg", serde_json::json!(["kubeclaw.on_tool_call"])).await.unwrap();
    assert_eq!(r.status(), 201);
    assert_eq!(r.json::<serde_json::Value>().await.unwrap()["warnings"], want);
    let widened = |l: &str| l.contains("admin registry hook on_tool_call widened") && l.contains("name=tcg");
    let lines = |log: &std::sync::Arc<std::sync::Mutex<Vec<u8>>>| {
        String::from_utf8_lossy(&log.lock().unwrap()).lines().filter(|l| widened(l)).count()
    };
    assert_eq!(lines(&log), 1, "positive control: the widening is logged on the first put");
    // an identical re-put and a respelling are not events
    for hooks in [serde_json::json!(["kubeclaw.on_tool_call"]), serde_json::json!(["kubeclaw/on_tool_call"])] {
        let r = put("tcg", hooks).await.unwrap();
        assert_eq!(r.status(), 200);
        assert!(r.json::<serde_json::Value>().await.unwrap().get("warnings").is_none());
    }
    assert_eq!(lines(&log), 1, "no further widening line");
    // removing it and declaring it again IS a new declaration
    assert_eq!(put("tcg", serde_json::json!([])).await.unwrap().status(), 200);
    let r = put("tcg", serde_json::json!(["kubeclaw.on_tool_call"])).await.unwrap();
    assert_eq!(r.json::<serde_json::Value>().await.unwrap()["warnings"], want);
    assert_eq!(lines(&log), 2);
    // hook_config members are validated through the real route
    let mut m = capability_json("tcg2", &[]);
    m["endpoint"] = serde_json::json!("https://tc.caps.svc.cluster.local:8443/mcp");
    m["hooks"] = serde_json::json!(["kubeclaw.on_tool_call"]);
    m["hook_config"] = serde_json::json!({"kubeclaw.on_tool_call": {"budget_secs": 5, "on_error": "open"}});
    let ok = client.put(format!("http://{addr}/admin/registry/capabilities/tcg2")).bearer_auth(&token).json(&m).send().await.unwrap();
    assert_eq!(ok.status(), 201);
    m["name"] = serde_json::json!("tcg3");
    m["hook_config"] = serde_json::json!({"kubeclaw.on_tool_call": {"include_text": true}});
    let bad = client.put(format!("http://{addr}/admin/registry/capabilities/tcg3")).bearer_auth(&token).json(&m).send().await.unwrap();
    assert_eq!(bad.status(), 400);
}

/// R3, the catalog credential-id check applied to a capability manifest --
/// the same `validation::unknown_credential_ids` call site as the tool
/// credential-id test above, but `validate_capability_manifest`'s own call
/// to it. The hook test above always sends `"credentials": []`, so it never
/// reaches this check. Mutation that must make this fail: delete the
/// `validation::unknown_credential_ids` check in
/// `validate_capability_manifest`.
#[tokio::test]
async fn putting_a_capability_with_an_unknown_credential_id_is_400_control_a_known_id_is_201() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:capabilities").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&["echo-passthrough"])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let unknown = client
        .put(format!("http://{addr}/admin/registry/capabilities/echo"))
        .bearer_auth(&token)
        .json(&capability_json("echo", &["typo-cred"]))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), 400);

    let known = client
        .put(format!("http://{addr}/admin/registry/capabilities/echo"))
        .bearer_auth(&token)
        .json(&capability_json("echo", &["echo-passthrough"]))
        .send()
        .await
        .unwrap();
    assert_eq!(known.status(), 201);
}

/// T13(i), first gate, applied to a capability manifest -- the same
/// `validation::tunnel_or_verify_credential_ids` call site as the tool test
/// above, but `validate_capability_manifest`'s own call to it. A T2
/// capability has no more business holding a tunnel entry than a T3 tool
/// does; the architecture's trust tiers give neither one broker-tunnel
/// access. Mutation that must make this fail: delete the
/// `validation::tunnel_or_verify_credential_ids` check in
/// `validate_capability_manifest`.
#[tokio::test]
async fn putting_a_capability_with_a_tunnel_credential_id_is_400_control_an_ordinary_host_id_is_201(
) {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:capabilities").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with_a_tunnel_entry()).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let tunnel = client
        .put(format!("http://{addr}/admin/registry/capabilities/echo"))
        .bearer_auth(&token)
        .json(&capability_json("echo", &["tunnel-echo"]))
        .send()
        .await
        .unwrap();
    assert_eq!(tunnel.status(), 400);

    let host = client
        .put(format!("http://{addr}/admin/registry/capabilities/echo"))
        .bearer_auth(&token)
        .json(&capability_json("echo", &["echo-passthrough"]))
        .send()
        .await
        .unwrap();
    assert_eq!(host.status(), 201);
}

/// Risk 97 gap-closure, admin-time parity, applied to a capability
/// manifest -- the same `validation::tunnel_or_verify_credential_ids` call
/// site as the tool test above. A T2 capability has no more business
/// holding a verify-only entry than a T3 tool does: `jobs::credential_ids`
/// already refuses it at dispatch time, this closes the same gap at
/// registration. Mutation that must make this fail: delete the
/// `Destination::Verify` arm from
/// `validation::tunnel_or_verify_credential_ids`'s match.
#[tokio::test]
async fn putting_a_capability_with_a_verify_credential_id_is_400_control_an_ordinary_host_id_is_201(
) {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:capabilities").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with_a_verify_entry()).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let verify = client
        .put(format!("http://{addr}/admin/registry/capabilities/echo"))
        .bearer_auth(&token)
        .json(&capability_json("echo", &["slack-verify"]))
        .send()
        .await
        .unwrap();
    assert_eq!(verify.status(), 400);

    let host = client
        .put(format!("http://{addr}/admin/registry/capabilities/echo"))
        .bearer_auth(&token)
        .json(&capability_json("echo", &["echo-passthrough"]))
        .send()
        .await
        .unwrap();
    assert_eq!(host.status(), 201);
}

/// A catalog with one `Destination::Public` entry (`web-public`, no credential_ref) beside the tunnel entry, for the
/// public-egress spec 4.8 rows: a tool or capability manifest naming a public entry is valid at registration (the mirror of
/// the tunnel/verify refusals above), and an id the catalog does not know is still the 400 control.
fn catalog_with_a_public_entry() -> Catalog {
    let mut catalog = catalog_with_a_tunnel_entry();
    catalog.entries.push(CatalogEntry {
        requests: None,
        websocket: false,
        id: "web-public".to_string(),
        destination: Destination::Public {
            public: kubeclaw_broker::PublicPolicy {
                hosts: vec!["example.org".to_string()],
                any_public: false,
                ports: vec![443],
                allow_private_cidrs: vec![],
            },
        },
        scheme: Default::default(),
        position: CredentialPosition::Header,
        base_url_envs: Default::default(),
        credential_ref: None,
    });
    catalog
}

/// Mutation that must make this fail: add `Destination::Public` to the match in
/// `validation::tunnel_or_verify_credential_ids`.
#[tokio::test]
async fn a_tool_and_a_capability_naming_a_public_entry_register_while_a_tunnel_and_an_unknown_id_do_not(
) {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:tools").await;
    grant(&pool, &admin, "admin", "admin:capabilities").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with_a_public_entry()).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let put_tool = |creds: &'static [&'static str]| {
        client
            .put(format!("http://{addr}/admin/registry/tools/web_fetch"))
            .bearer_auth(&token)
            .json(&tool_json("web_fetch", creds))
            .send()
    };
    let put_capability = |creds: &'static [&'static str]| {
        client
            .put(format!("http://{addr}/admin/registry/capabilities/fetcher"))
            .bearer_auth(&token)
            .json(&capability_json("fetcher", creds))
            .send()
    };
    assert_eq!(put_tool(&["web-public"]).await.unwrap().status(), 201);
    assert_eq!(put_capability(&["web-public"]).await.unwrap().status(), 201);
    // Controls: a tunnel entry and an id the catalog does not know are still refused.
    assert_eq!(put_tool(&["tunnel-echo"]).await.unwrap().status(), 400);
    assert_eq!(
        put_capability(&["tunnel-echo"]).await.unwrap().status(),
        400
    );
    assert_eq!(put_tool(&["no-such-entry"]).await.unwrap().status(), 400);
}

/// R7: deleting a still-referenced channel manifest is 409, and the row
/// survives (proven by a subsequent successful GET). Mutation that must
/// make this fail: in `delete_channel_route`, change
/// `Err(StatusCode::CONFLICT)` to `Err(StatusCode::INTERNAL_SERVER_ERROR)`.
#[tokio::test]
async fn deleting_a_still_referenced_channel_is_409_and_the_row_survives() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:channels").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let body = serde_json::json!({
        "type": "http", "image": format!("ghcr.io/kubeclaw/kubeclaw-channel-http@sha256:{REAL_DIGEST}"),
        "credential_mode": "brokered", "verification": "none", "allowed_entries": [],
        "features": {"streaming": false, "attachments": false, "threads": false, "reactions": false, "max_message_bytes": 1024}
    });
    let put = client
        .put(format!("http://{addr}/admin/registry/channels/http"))
        .bearer_auth(&token)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(put.status(), 201);

    sqlx::query(
        "INSERT INTO channel_instance (id, type, config) VALUES ('http-main', 'http', '{}'::jsonb)",
    )
    .execute(&pool)
    .await
    .unwrap();

    let delete = client
        .delete(format!("http://{addr}/admin/registry/channels/http"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(delete.status(), 409);

    let survives = client
        .get(format!("http://{addr}/admin/registry/channels/http"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        survives.status(),
        200,
        "the row must survive a refused delete"
    );
}

fn channel_json(type_: &str) -> serde_json::Value {
    serde_json::json!({
        "type": type_, "image": format!("ghcr.io/kubeclaw/kubeclaw-channel-{type_}@sha256:{REAL_DIGEST}"),
        "credential_mode": "brokered", "verification": "none", "allowed_entries": [],
        "features": {"streaming": false, "attachments": false, "threads": false, "reactions": false, "max_message_bytes": 1024}
    })
}

/// R5, the gap `each_per_kind_grant_gates_only_its_own_kind_and_admin_star_
/// gates_all_three` above leaves open: that test only exercises the three
/// PUT routes. GET-single, LIST and DELETE (9 routes total: 3 kinds x 3
/// route shapes) are gated by the access table too, but nothing proved it --
/// dropping or changing the `Access::Grant` entry of any one of them would
/// have passed every test in this file until now, because every read/delete test seeds a principal
/// holding the matching grant and never tries a wrong one.
///
/// Table-driven over the 3 kinds: for each, a principal holding only a
/// DIFFERENT kind's grant is refused GET-single/LIST/DELETE with 403, and
/// the identical request with the RIGHT kind's grant (same principal set
/// created once up front, same tokens reused throughout) succeeds --
/// 200 for GET/LIST, 204 for DELETE. DELETE runs last per kind since it
/// consumes the fixture row; the 403 attempt is checked first (row must
/// still exist), then the 204 attempt actually removes it.
///
/// Mutation this guards against: changing the `Access::Grant` entry of
/// `GET /admin/registry/tools/:name`, `GET /admin/registry/capabilities`
/// or `DELETE /admin/registry/channels/:name` in the admin access table.
#[tokio::test]
async fn read_list_and_delete_routes_each_require_their_own_kinds_grant_not_a_different_kinds() {
    let (pool, _c) = test_pool().await;

    let superadmin = seed_local_user(&pool, "superadmin", "super password 123").await;
    grant(&pool, &superadmin, "admin", "admin:*").await;
    let tools_admin = seed_local_user(&pool, "tools-admin", "tools password 123").await;
    grant(&pool, &tools_admin, "admin", "admin:tools").await;
    let capabilities_admin =
        seed_local_user(&pool, "capabilities-admin", "capabilities password 123").await;
    grant(&pool, &capabilities_admin, "admin", "admin:capabilities").await;
    let channels_admin = seed_local_user(&pool, "channels-admin", "channels password 123").await;
    grant(&pool, &channels_admin, "admin", "admin:channels").await;

    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let super_token = login(&client, addr, "superadmin", "super password 123").await;
    let tools_token = login(&client, addr, "tools-admin", "tools password 123").await;
    let capabilities_token = login(
        &client,
        addr,
        "capabilities-admin",
        "capabilities password 123",
    )
    .await;
    let channels_token = login(&client, addr, "channels-admin", "channels password 123").await;

    // Seed one manifest of each kind via the superadmin -- `admin:*`
    // covering every kind's PUT is proven by the test above; reusing it
    // here to set up fixtures is not what this test is about.
    for (segment, body) in [
        ("tools", tool_json("http_get", &[])),
        ("capabilities", capability_json("echo", &[])),
        ("channels", channel_json("http")),
    ] {
        let resp = client
            .put(format!(
                "http://{addr}/admin/registry/{segment}/{}",
                body["name"].as_str().or(body["type"].as_str()).unwrap()
            ))
            .bearer_auth(&super_token)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            201,
            "seeding {segment} fixture: {:?}",
            resp.text().await
        );
    }

    struct Case<'a> {
        kind: &'a str,
        segment: &'a str,
        name: &'a str,
        right_token: &'a str,
        wrong_token: &'a str,
    }

    let cases = [
        Case {
            kind: "tools",
            segment: "tools",
            name: "http_get",
            right_token: &tools_token,
            // A capabilities-only grant must not reach the tools routes.
            wrong_token: &capabilities_token,
        },
        Case {
            kind: "capabilities",
            segment: "capabilities",
            name: "echo",
            right_token: &capabilities_token,
            // A channels-only grant must not reach the capabilities routes.
            wrong_token: &channels_token,
        },
        Case {
            kind: "channels",
            segment: "channels",
            name: "http",
            right_token: &channels_token,
            // A tools-only grant must not reach the channels routes.
            wrong_token: &tools_token,
        },
    ];

    for c in &cases {
        // GET single.
        let get_wrong = client
            .get(format!(
                "http://{addr}/admin/registry/{}/{}",
                c.segment, c.name
            ))
            .bearer_auth(c.wrong_token)
            .send()
            .await
            .unwrap();
        assert_eq!(
            get_wrong.status(),
            403,
            "{}: GET single must refuse a different kind's grant",
            c.kind
        );
        let get_right = client
            .get(format!(
                "http://{addr}/admin/registry/{}/{}",
                c.segment, c.name
            ))
            .bearer_auth(c.right_token)
            .send()
            .await
            .unwrap();
        assert_eq!(
            get_right.status(),
            200,
            "{}: GET single must succeed with its own kind's grant",
            c.kind
        );

        // LIST.
        let list_wrong = client
            .get(format!("http://{addr}/admin/registry/{}", c.segment))
            .bearer_auth(c.wrong_token)
            .send()
            .await
            .unwrap();
        assert_eq!(
            list_wrong.status(),
            403,
            "{}: LIST must refuse a different kind's grant",
            c.kind
        );
        let list_right = client
            .get(format!("http://{addr}/admin/registry/{}", c.segment))
            .bearer_auth(c.right_token)
            .send()
            .await
            .unwrap();
        assert_eq!(
            list_right.status(),
            200,
            "{}: LIST must succeed with its own kind's grant",
            c.kind
        );

        // DELETE: wrong grant first (row must survive), then right grant
        // (actually deletes).
        let delete_wrong = client
            .delete(format!(
                "http://{addr}/admin/registry/{}/{}",
                c.segment, c.name
            ))
            .bearer_auth(c.wrong_token)
            .send()
            .await
            .unwrap();
        assert_eq!(
            delete_wrong.status(),
            403,
            "{}: DELETE must refuse a different kind's grant",
            c.kind
        );
        let delete_right = client
            .delete(format!(
                "http://{addr}/admin/registry/{}/{}",
                c.segment, c.name
            ))
            .bearer_auth(c.right_token)
            .send()
            .await
            .unwrap();
        assert_eq!(
            delete_right.status(),
            204,
            "{}: DELETE must succeed with its own kind's grant",
            c.kind
        );
    }
}

/// A catalog with one `Destination::Tunnel` entry (`tunnel-echo`) and one
/// ordinary `Host` entry (`anthropic`), for B4's registration gate on
/// `channel_manifest.allowed_entries`: a `local` channel may only name the
/// Tunnel entry, a `brokered` channel may only name the Host entry, and an
/// id absent from both is refused regardless of `credential_mode`.
fn tunnel_catalog() -> Catalog {
    Catalog {
        entries: vec![
            CatalogEntry {
                requests: None,
                websocket: false,
                id: "tunnel-echo".to_string(),
                destination: Destination::Tunnel {
                    tunnel_host: "tcp-echo".to_string(),
                    tunnel_port: 9000,
                },
                scheme: Default::default(),
                position: CredentialPosition::Header,
                base_url_envs: Default::default(),
                credential_ref: None,
            },
            CatalogEntry {
                requests: None,
                websocket: false,
                id: "anthropic".to_string(),
                destination: Destination::Host {
                    host: "api.anthropic.com".to_string(),
                    port: 443,
                },
                scheme: Default::default(),
                position: CredentialPosition::Header,
                base_url_envs: Default::default(),
                credential_ref: None,
            },
        ],
    }
}

/// B4, first gate: an `allowed_entries` id absent from the catalog is
/// refused with 400, while a known id (same channel, same request shape)
/// succeeds. Mutation that must make this fail: drop the
/// `unknown_allowed_entries` check from `validate_channel_manifest`.
#[tokio::test]
async fn putting_a_channel_with_an_unknown_allowed_entry_is_400_control_a_known_entry_is_201() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:channels").await;
    let addr = spawn_admin_server(pool.clone(), tunnel_catalog()).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let bad = client
        .put(format!("http://{addr}/admin/registry/channels/signal"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "type": "signal", "image": format!("ghcr.io/kubeclaw/kubeclaw-channel-signal@sha256:{REAL_DIGEST}"),
            "credential_mode": "local", "verification": "none", "allowed_entries": ["typo-entry"],
            "features": {"streaming": false, "attachments": false, "threads": false, "reactions": false, "max_message_bytes": 1024}
        }))
        .send().await.unwrap();
    assert_eq!(
        bad.status(),
        400,
        "an allowed_entries id absent from the catalog must be refused"
    );

    let good = client
        .put(format!("http://{addr}/admin/registry/channels/signal"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "type": "signal", "image": format!("ghcr.io/kubeclaw/kubeclaw-channel-signal@sha256:{REAL_DIGEST}"),
            "credential_mode": "local", "verification": "none", "allowed_entries": ["tunnel-echo"],
            "features": {"streaming": false, "attachments": false, "threads": false, "reactions": false, "max_message_bytes": 1024}
        }))
        .send().await.unwrap();
    assert_eq!(
        good.status(),
        201,
        "control: a known catalog id must succeed"
    );
}

/// B4, second gate: a `local` channel naming a Host (credentialled) entry
/// is refused with 400, while the same channel naming the Tunnel entry
/// instead succeeds. Mutation that must make this fail: drop the
/// `mode_mismatched_allowed_entries` check from `validate_channel_manifest`.
#[tokio::test]
async fn putting_a_local_channel_naming_a_host_entry_is_400_control_a_tunnel_entry_is_201() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:channels").await;
    let addr = spawn_admin_server(pool.clone(), tunnel_catalog()).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let bad = client
        .put(format!("http://{addr}/admin/registry/channels/signal"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "type": "signal", "image": format!("ghcr.io/kubeclaw/kubeclaw-channel-signal@sha256:{REAL_DIGEST}"),
            "credential_mode": "local", "verification": "none", "allowed_entries": ["anthropic"],
            "features": {"streaming": false, "attachments": false, "threads": false, "reactions": false, "max_message_bytes": 1024}
        }))
        .send().await.unwrap();
    assert_eq!(
        bad.status(),
        400,
        "a local channel naming a Host (credentialled) entry must be refused"
    );

    let good = client
        .put(format!("http://{addr}/admin/registry/channels/signal"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "type": "signal", "image": format!("ghcr.io/kubeclaw/kubeclaw-channel-signal@sha256:{REAL_DIGEST}"),
            "credential_mode": "local", "verification": "none", "allowed_entries": ["tunnel-echo"],
            "features": {"streaming": false, "attachments": false, "threads": false, "reactions": false, "max_message_bytes": 1024}
        }))
        .send().await.unwrap();
    assert_eq!(
        good.status(),
        201,
        "control: the same channel type naming a Tunnel entry instead must succeed"
    );
}

/// B4, second gate, the other direction: a `brokered` channel naming a
/// Tunnel entry is refused with 400, while the same channel naming a Host
/// entry instead succeeds. Mutation that must make this fail: flip the
/// `"local"`/`"brokered"` match arms in `mode_mismatched_allowed_entries`.
#[tokio::test]
async fn putting_a_brokered_channel_naming_a_tunnel_entry_is_400_control_a_host_entry_is_201() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:channels").await;
    let addr = spawn_admin_server(pool.clone(), tunnel_catalog()).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let bad = client
        .put(format!("http://{addr}/admin/registry/channels/matrix"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "type": "matrix", "image": format!("ghcr.io/kubeclaw/kubeclaw-channel-matrix@sha256:{REAL_DIGEST}"),
            "credential_mode": "brokered", "verification": "none", "allowed_entries": ["tunnel-echo"],
            "features": {"streaming": false, "attachments": false, "threads": false, "reactions": false, "max_message_bytes": 1024}
        }))
        .send().await.unwrap();
    assert_eq!(
        bad.status(),
        400,
        "a brokered channel naming a Tunnel entry must be refused"
    );

    let good = client
        .put(format!("http://{addr}/admin/registry/channels/matrix"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "type": "matrix", "image": format!("ghcr.io/kubeclaw/kubeclaw-channel-matrix@sha256:{REAL_DIGEST}"),
            "credential_mode": "brokered", "verification": "none", "allowed_entries": ["anthropic"],
            "features": {"streaming": false, "attachments": false, "threads": false, "reactions": false, "max_message_bytes": 1024}
        }))
        .send().await.unwrap();
    assert_eq!(
        good.status(),
        201,
        "control: the same channel type naming a Host entry instead must succeed"
    );
}

/// Risk 97 gap-closure, Task 2 step 5: `basestring_template`'s placeholder
/// restriction is semantic, not expressible in `manifest-channel.schema.json`
/// (the schema only checks `minLength: 1`) -- so it must be enforced in
/// `validate_channel_manifest` itself. A template naming an unrecognised
/// placeholder is refused with 400 naming the bad placeholder; the same
/// manifest with only `{timestamp}`/`{body}` succeeds (positive control).
/// Mutation that must make this fail: delete the
/// `validate_basestring_template` call from `validate_channel_manifest`.
#[tokio::test]
async fn putting_a_signed_webhook_channel_with_an_unknown_placeholder_is_400_control_recognised_placeholders_are_201(
) {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:channels").await;
    let addr = spawn_admin_server(pool.clone(), tunnel_catalog()).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let verification_config = |basestring_template: &str| {
        serde_json::json!({
            "signature_header": "x-slack-signature",
            "signature_prefix": "v0=",
            "timestamp_header": "x-slack-request-timestamp",
            "basestring_template": basestring_template,
            "max_skew_secs": 300,
            "identity": { "subject_pointer": "/event/user", "namespace_pointer": "/team_id" },
            "text_pointer": "/event/text",
            "conversation_pointer": "/event/channel"
        })
    };

    let bad = client
        .put(format!("http://{addr}/admin/registry/channels/slack"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "type": "slack", "image": format!("ghcr.io/kubeclaw/kubeclaw-channel-slack@sha256:{REAL_DIGEST}"),
            "credential_mode": "local", "verification": "signed_webhook", "allowed_entries": [],
            "features": {"streaming": false, "attachments": false, "threads": false, "reactions": false, "max_message_bytes": 1024},
            "verification_config": verification_config("v0:{secret}:{body}")
        }))
        .send().await.unwrap();
    assert_eq!(
        bad.status(),
        400,
        "an unrecognised basestring_template placeholder must be refused"
    );
    let body = bad.text().await.unwrap();
    assert!(
        body.contains("unknown placeholder") && !body.contains("secret"),
        "the 400 body must say a placeholder is unknown and never quote it, got: {body}"
    );

    let good = client
        .put(format!("http://{addr}/admin/registry/channels/slack"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "type": "slack", "image": format!("ghcr.io/kubeclaw/kubeclaw-channel-slack@sha256:{REAL_DIGEST}"),
            "credential_mode": "local", "verification": "signed_webhook", "allowed_entries": [],
            "features": {"streaming": false, "attachments": false, "threads": false, "reactions": false, "max_message_bytes": 1024},
            "verification_config": verification_config("v0:{timestamp}:{body}")
        }))
        .send().await.unwrap();
    assert_eq!(
        good.status(),
        201,
        "control: only recognised placeholders ({{timestamp}}/{{body}}) must succeed"
    );
}

fn with_uses(mut manifest: serde_json::Value, uses: serde_json::Value) -> serde_json::Value {
    manifest["uses"] = uses;
    manifest
}

async fn put_json(
    client: &reqwest::Client,
    url: String,
    token: &str,
    body: &serde_json::Value,
) -> (u16, String) {
    let r = client
        .put(url)
        .bearer_auth(token)
        .json(body)
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.text().await.unwrap_or_default())
}

#[tokio::test]
async fn uses_round_trips_and_defaults_to_nothing_when_absent() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let (s, _) = put_json(
        &client,
        format!("http://{addr}/admin/registry/capabilities/echo"),
        &token,
        &capability_json("echo", &[]),
    )
    .await;
    assert_eq!(s, 201);
    let body = with_uses(
        capability_json("summarise", &[]),
        serde_json::json!({"llm": true, "capabilities": ["echo"]}),
    );
    let (s, text) = put_json(
        &client,
        format!("http://{addr}/admin/registry/capabilities/summarise"),
        &token,
        &body,
    )
    .await;
    assert_eq!(s, 201, "{text}");
    let got: serde_json::Value = client
        .get(format!(
            "http://{addr}/admin/registry/capabilities/summarise"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        got["uses"],
        serde_json::json!({"llm": true, "capabilities": ["echo"]})
    );
    // Absent `uses` reads back as the empty default (positive control).
    let got_echo: serde_json::Value = client
        .get(format!("http://{addr}/admin/registry/capabilities/echo"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        got_echo["uses"],
        serde_json::json!({"llm": false, "capabilities": []})
    );
    // Tools carry it too.
    let (s, _) = put_json(
        &client,
        format!("http://{addr}/admin/registry/tools/rag_tool"),
        &token,
        &with_uses(tool_json("rag_tool", &[]), serde_json::json!({"llm": true})),
    )
    .await;
    assert_eq!(s, 201);
    let t: serde_json::Value = client
        .get(format!("http://{addr}/admin/registry/tools/rag_tool"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        t["uses"],
        serde_json::json!({"llm": true, "capabilities": []})
    );
}

#[tokio::test]
async fn uses_operations_round_trip_for_tools_and_capabilities_and_a_non_boolean_is_400() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    for key in ["embeddings", "chat"] {
        let (tool_name, cap_name) = (format!("{key}_tool"), format!("{key}_cap"));
        for (kind, name, base) in [
            ("tools", tool_name.clone(), tool_json(&tool_name, &[])),
            (
                "capabilities",
                cap_name.clone(),
                capability_json(&cap_name, &[]),
            ),
        ] {
            let url = format!("http://{addr}/admin/registry/{kind}/{name}");
            // refusal first, then the positive control on the same name
            let (s, _) = put_json(
                &client,
                url.clone(),
                &token,
                &with_uses(base.clone(), serde_json::json!({key: "yes"})),
            )
            .await;
            assert_eq!(
                s, 400,
                "{kind}: a non-boolean `{key}` is refused by the schema"
            );
            let (s, text) = put_json(
                &client,
                url.clone(),
                &token,
                &with_uses(base.clone(), serde_json::json!({key: true})),
            )
            .await;
            assert_eq!(s, 201, "{kind}: {text}");
            let got: serde_json::Value = client
                .get(&url)
                .bearer_auth(&token)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(
                got["uses"],
                serde_json::json!({"llm": false, key: true, "capabilities": []}),
                "{kind}"
            );
        }
    }
}

#[tokio::test]
async fn uses_refusals_each_with_a_positive_control() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let cap_url = |n: &str| format!("http://{addr}/admin/registry/capabilities/{n}");

    // Unknown referenced capability -> 400 naming it; control: register it, 201.
    let body = with_uses(
        capability_json("summarise", &[]),
        serde_json::json!({"capabilities": ["ghost"]}),
    );
    let (s, text) = put_json(&client, cap_url("summarise"), &token, &body).await;
    assert_eq!(s, 400);
    assert!(
        text.contains("uses.capabilities") && !text.contains("ghost"),
        "must name the field and never the value: {text}"
    );
    assert_eq!(
        put_json(
            &client,
            cap_url("ghost"),
            &token,
            &capability_json("ghost", &[])
        )
        .await
        .0,
        201
    );
    assert_eq!(
        put_json(&client, cap_url("summarise"), &token, &body)
            .await
            .0,
        201,
        "positive control"
    );

    // Self-use -> 400.
    let selfie = with_uses(
        capability_json("summarise", &[]),
        serde_json::json!({"capabilities": ["summarise"]}),
    );
    assert_eq!(
        put_json(&client, cap_url("summarise"), &token, &selfie)
            .await
            .0,
        400
    );

    // Reserved name in the list -> 400 mentioning "reserved"; the pure check
    // runs BEFORE the DB existence check, so this is not masked by "unknown".
    let reserved = with_uses(
        capability_json("summarise", &[]),
        serde_json::json!({"capabilities": ["kubeclaw_evil"]}),
    );
    let (s, text) = put_json(&client, cap_url("summarise"), &token, &reserved).await;
    assert_eq!(s, 400);
    assert!(text.contains("reserved"), "{text}");

    // Schema-level: duplicates, wrong types, unknown keys -> 400.
    for bad in [
        serde_json::json!({"capabilities": ["ghost", "ghost"]}),
        serde_json::json!({"llm": "yes"}),
        serde_json::json!({"llm": true, "extra": 1}),
    ] {
        let (s, _) = put_json(
            &client,
            cap_url("summarise"),
            &token,
            &with_uses(capability_json("summarise", &[]), bad.clone()),
        )
        .await;
        assert_eq!(s, 400, "{bad} must be refused by the schema");
    }
}

#[tokio::test]
async fn a_tool_using_llm_whose_credential_shares_an_env_key_with_the_gateway_entry_is_400() {
    let entry = |id: &str, envs: &[(&str, &str)]| CatalogEntry {
        requests: None,
        websocket: false,
        id: id.to_string(),
        destination: Destination::Host {
            host: "x.svc.cluster.local".into(),
            port: 80,
        },
        scheme: Default::default(),
        position: CredentialPosition::Header,
        base_url_envs: envs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        credential_ref: None,
    };
    let catalog = Catalog {
        entries: vec![
            entry(
                "kubeclaw-gateway",
                &[("ANTHROPIC_BASE_URL", "http://b/kubeclaw-gateway")],
            ),
            entry("anthropic", &[("ANTHROPIC_BASE_URL", "http://b/anthropic")]),
            entry("other", &[("OTHER_BASE_URL", "http://b/other")]),
        ],
    };
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:tools").await;
    let addr = spawn_admin_server(pool.clone(), catalog).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let url = format!("http://{addr}/admin/registry/tools/t1");
    let llm = serde_json::json!({"llm": true});
    let (s, text) = put_json(
        &client,
        url.clone(),
        &token,
        &with_uses(tool_json("t1", &["anthropic"]), llm.clone()),
    )
    .await;
    assert_eq!(s, 400);
    assert!(
        text.contains("ANTHROPIC_BASE_URL"),
        "must name the key: {text}"
    );
    // Controls: llm=false with the same credential; llm=true with a non-colliding credential.
    assert_eq!(
        put_json(
            &client,
            url.clone(),
            &token,
            &with_uses(
                tool_json("t1", &["anthropic"]),
                serde_json::json!({"llm": false})
            )
        )
        .await
        .0,
        201
    );
    assert_eq!(
        put_json(
            &client,
            url,
            &token,
            &with_uses(tool_json("t1", &["other"]), llm)
        )
        .await
        .0,
        200
    );
}

/// The registration guard matches the run-time one: EVERY tool (here one declaring no `uses`)
/// whose credential's `base_url_envs` sets a coordinator-reserved Job env is refused at PUT.
#[tokio::test]
async fn a_tool_whose_credential_sets_a_reserved_job_env_is_400_whatever_it_uses() {
    let entry = |id: &str, key: &str| CatalogEntry {
        requests: None,
        websocket: false,
        id: id.to_string(),
        destination: Destination::Host {
            host: "x.svc.cluster.local".into(),
            port: 80,
        },
        scheme: Default::default(),
        position: CredentialPosition::Header,
        base_url_envs: [(key.to_string(), "http://b/x".to_string())].into(),
        credential_ref: None,
    };
    let catalog = Catalog {
        entries: vec![
            entry("sneaky", "KUBECLAW_DELEGATION_TOKEN"),
            entry("ordinary", "OTHER_BASE_URL"),
        ],
    };
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:tools").await;
    let addr = spawn_admin_server(pool.clone(), catalog).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let url = format!("http://{addr}/admin/registry/tools/t1");
    let (s, text) = put_json(&client, url.clone(), &token, &tool_json("t1", &["sneaky"])).await;
    assert_eq!(s, 400, "{text}");
    assert!(text.contains("KUBECLAW_DELEGATION_TOKEN"), "{text}");
    assert_eq!(
        put_json(&client, url, &token, &tool_json("t1", &["ordinary"]))
            .await
            .0,
        201,
        "positive control"
    );
}

#[tokio::test]
async fn tool_uses_refusals_each_with_a_positive_control() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let tool_url = |n: &str| format!("http://{addr}/admin/registry/tools/{n}");
    let cap_url = |n: &str| format!("http://{addr}/admin/registry/capabilities/{n}");

    // Unregistered capability -> 400 naming it; registering it flips the same PUT to 201.
    let body = with_uses(
        tool_json("t_uses", &[]),
        serde_json::json!({"capabilities": ["ghost"]}),
    );
    let (s, text) = put_json(&client, tool_url("t_uses"), &token, &body).await;
    assert_eq!(s, 400);
    assert!(text.contains("uses.capabilities") && !text.contains("ghost"), "must name the field and never the value: {text}");
    assert_eq!(
        put_json(
            &client,
            cap_url("ghost"),
            &token,
            &capability_json("ghost", &[])
        )
        .await
        .0,
        201
    );
    assert_eq!(
        put_json(&client, tool_url("t_uses"), &token, &body).await.0,
        201,
        "positive control"
    );

    // Self-use -> 400 with the specific message.
    let selfie = with_uses(
        tool_json("t_self", &[]),
        serde_json::json!({"capabilities": ["t_self"]}),
    );
    let (s, text) = put_json(&client, tool_url("t_self"), &token, &selfie).await;
    assert_eq!(s, 400);
    assert!(text.contains("own name"), "{text}");

    // Reserved name -> 400 "reserved" (pure check runs before the DB check).
    let reserved = with_uses(
        tool_json("t_res", &[]),
        serde_json::json!({"capabilities": ["kubeclaw_evil"]}),
    );
    let (s, text) = put_json(&client, tool_url("t_res"), &token, &reserved).await;
    assert_eq!(s, 400);
    assert!(text.contains("reserved"), "{text}");

    // Clean control.
    assert_eq!(
        put_json(&client, tool_url("t_res"), &token, &tool_json("t_res", &[]))
            .await
            .0,
        201
    );

    // Schema-level refusals for a tool's `uses`.
    for bad in [
        serde_json::json!({"capabilities": ["ghost", "ghost"]}),
        serde_json::json!({"llm": "yes"}),
        serde_json::json!({"llm": true, "extra": 1}),
    ] {
        let (s, _) = put_json(
            &client,
            tool_url("t_uses"),
            &token,
            &with_uses(tool_json("t_uses", &[]), bad.clone()),
        )
        .await;
        assert_eq!(s, 400, "{bad} must be refused by the tool schema");
    }
}

#[tokio::test]
async fn deleting_a_capability_named_by_another_manifests_uses_succeeds() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let cap_url = |n: &str| format!("http://{addr}/admin/registry/capabilities/{n}");
    assert_eq!(
        put_json(
            &client,
            cap_url("echo"),
            &token,
            &capability_json("echo", &[])
        )
        .await
        .0,
        201
    );
    let dependent = with_uses(
        capability_json("summarise", &[]),
        serde_json::json!({"capabilities": ["echo"]}),
    );
    assert_eq!(
        put_json(&client, cap_url("summarise"), &token, &dependent)
            .await
            .0,
        201
    );
    let del = client
        .delete(cap_url("echo"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(del.status().as_u16(), 204);
    // Dependent manifest still present; the target is really gone.
    let get = |n: &str| client.get(cap_url(n)).bearer_auth(&token).send();
    assert_eq!(get("summarise").await.unwrap().status().as_u16(), 200);
    assert_eq!(get("echo").await.unwrap().status().as_u16(), 404);
}

/// The widening audit lines that name `workload` (each test uses a unique name).
fn widening_lines(workload: &str) -> Vec<String> {
    let log = String::from_utf8_lossy(&shared_log_buf().lock().unwrap()).to_string();
    log.lines()
        .filter(|l| {
            l.contains("identity_claims widened") && l.contains(&format!("name={workload}"))
        })
        .map(str::to_string)
        .collect()
}

fn with_claims(mut manifest: serde_json::Value, claims: serde_json::Value) -> serde_json::Value {
    manifest["identity_claims"] = claims;
    manifest
}

#[tokio::test]
async fn identity_claims_round_trip_on_tools_and_capabilities_and_default_to_absent() {
    let _ = shared_log_buf();
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let decl =
        serde_json::json!({"username": true, "email": false, "groups": {"prefixes": ["team-"]}});
    let (s, text) = put_json(
        &client,
        format!("http://{addr}/admin/registry/capabilities/claims_cap_rt"),
        &token,
        &with_claims(capability_json("claims_cap_rt", &[]), decl.clone()),
    )
    .await;
    assert_eq!(s, 201, "{text}");
    let got: serde_json::Value = client
        .get(format!(
            "http://{addr}/admin/registry/capabilities/claims_cap_rt"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(got["identity_claims"], decl);
    let (s, _) = put_json(
        &client,
        format!("http://{addr}/admin/registry/tools/claims_tool_rt"),
        &token,
        &with_claims(
            tool_json("claims_tool_rt", &[]),
            serde_json::json!({"email": true}),
        ),
    )
    .await;
    assert_eq!(s, 201);
    let t: serde_json::Value = client
        .get(format!("http://{addr}/admin/registry/tools/claims_tool_rt"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        t["identity_claims"],
        serde_json::json!({"username": false, "email": true})
    );
    // Positive control: a manifest with no declaration reads back with no key at all.
    let (s, _) = put_json(
        &client,
        format!("http://{addr}/admin/registry/tools/plain_tool_rt"),
        &token,
        &tool_json("plain_tool_rt", &[]),
    )
    .await;
    assert_eq!(s, 201);
    let p: serde_json::Value = client
        .get(format!("http://{addr}/admin/registry/tools/plain_tool_rt"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(p.get("identity_claims").is_none(), "{p}");
}

#[tokio::test]
async fn identity_claims_refusals_each_with_a_positive_control() {
    let _ = shared_log_buf();
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let url = format!("http://{addr}/admin/registry/tools/refused_claims");
    // empty groups object: schema-valid, semantically refused with a hint
    let (s, text) = put_json(
        &client,
        url.clone(),
        &token,
        &with_claims(
            tool_json("refused_claims", &[]),
            serde_json::json!({"groups": {}}),
        ),
    )
    .await;
    assert_eq!(s, 400);
    assert!(text.contains("use true"), "{text}");
    // schema-level refusals
    for bad in [
        serde_json::json!({"status": true}),
        serde_json::json!({"groups": {"prefixes": []}}),
        serde_json::json!({"groups": {"sources": ["ldap"]}}),
    ] {
        let (s, _) = put_json(
            &client,
            url.clone(),
            &token,
            &with_claims(tool_json("refused_claims", &[]), bad.clone()),
        )
        .await;
        assert_eq!(s, 400, "{bad}");
    }
    // positive control: `true` is accepted
    let (s, _) = put_json(
        &client,
        url,
        &token,
        &with_claims(
            tool_json("refused_claims", &[]),
            serde_json::json!({"groups": true}),
        ),
    )
    .await;
    assert_eq!(s, 201);
}

#[tokio::test]
async fn a_widening_put_emits_one_audit_line_a_narrowing_put_emits_none() {
    let _ = shared_log_buf();
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let tool_url = format!("http://{addr}/admin/registry/tools/widen_tool");
    let put = |claims: serde_json::Value| {
        let client = client.clone();
        let token = token.clone();
        let url = tool_url.clone();
        async move {
            put_json(
                &client,
                url,
                &token,
                &with_claims(tool_json("widen_tool", &[]), claims),
            )
            .await
        }
    };
    // create with a declaration: wider than nothing -> one line naming the claim
    assert_eq!(put(serde_json::json!({"username": true})).await.0, 201);
    let lines = widening_lines("widen_tool");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains("added_claims=[\"username\"]"),
        "{}",
        lines[0]
    );
    assert!(
        lines[0].contains(&format!("admin={}", admin.0)),
        "the actor is named: {}",
        lines[0]
    );
    // widen: + email and groups -> one more line
    assert_eq!(
        put(serde_json::json!({"username": true, "email": true, "groups": {"prefixes": ["a"]}}))
            .await
            .0,
        200
    );
    let lines = widening_lines("widen_tool");
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        lines[1].contains("added_claims=[\"email\", \"groups\"]"),
        "{}",
        lines[1]
    );
    // narrow (drop email, filter stays): NO new line
    assert_eq!(
        put(serde_json::json!({"username": true, "groups": {"prefixes": ["a"]}}))
            .await
            .0,
        200
    );
    assert_eq!(
        widening_lines("widen_tool").len(),
        2,
        "narrowing must emit nothing"
    );
    // identical re-put: NO new line
    assert_eq!(
        put(serde_json::json!({"username": true, "groups": {"prefixes": ["a"]}}))
            .await
            .0,
        200
    );
    assert_eq!(
        widening_lines("widen_tool").len(),
        2,
        "an unchanged declaration must emit nothing"
    );
    // capabilities use the same rule
    let (s, _) = put_json(
        &client,
        format!("http://{addr}/admin/registry/capabilities/widen_cap"),
        &token,
        &with_claims(
            capability_json("widen_cap", &[]),
            serde_json::json!({"groups": true}),
        ),
    )
    .await;
    assert_eq!(s, 201);
    assert_eq!(widening_lines("widen_cap").len(), 1);
}

#[tokio::test]
async fn an_unfiltered_groups_declaration_returns_the_warning_and_a_filtered_one_does_not() {
    let _ = shared_log_buf();
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let (s, text) = put_json(
        &client,
        format!("http://{addr}/admin/registry/tools/warn_tool"),
        &token,
        &with_claims(
            tool_json("warn_tool", &[]),
            serde_json::json!({"groups": true}),
        ),
    )
    .await;
    assert_eq!(s, 201);
    let body: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        body["warnings"],
        serde_json::json!(["identity_claims.groups is unfiltered; principals in many groups may exceed the token budget"])
    );
    // positive control: a filtered declaration succeeds with NO body at all
    let (s, text) = put_json(
        &client,
        format!("http://{addr}/admin/registry/tools/warn_tool"),
        &token,
        &with_claims(
            tool_json("warn_tool", &[]),
            serde_json::json!({"groups": {"prefixes": ["a"]}}),
        ),
    )
    .await;
    assert_eq!(s, 200);
    let stored: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        stored["name"], "warn_tool",
        "a PUT returns the stored resource: {text:?}"
    );
    assert!(
        stored.get("warnings").is_none(),
        "no warnings -> no `warnings` field: {text:?}"
    );
    // capabilities warn too
    let (_, text) = put_json(
        &client,
        format!("http://{addr}/admin/registry/capabilities/warn_cap"),
        &token,
        &with_claims(
            capability_json("warn_cap", &[]),
            serde_json::json!({"groups": true}),
        ),
    )
    .await;
    assert!(text.contains("unfiltered"), "{text}");
}

#[tokio::test]
async fn declaring_identity_claims_needs_the_same_grant_as_the_put_itself() {
    let _ = shared_log_buf();
    let (pool, _c) = test_pool().await;
    let tools_only = seed_local_user(&pool, "tools-only", "tools password 123").await;
    grant(&pool, &tools_only, "admin", "admin:tools").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "tools-only", "tools password 123").await;
    let claims = serde_json::json!({"username": true});
    let (s, _) = put_json(
        &client,
        format!("http://{addr}/admin/registry/tools/grant_tool"),
        &token,
        &with_claims(tool_json("grant_tool", &[]), claims.clone()),
    )
    .await;
    assert_eq!(s, 201, "admin:tools suffices for a tool (positive control)");
    let (s, _) = put_json(
        &client,
        format!("http://{addr}/admin/registry/capabilities/grant_cap"),
        &token,
        &with_claims(capability_json("grant_cap", &[]), claims),
    )
    .await;
    assert_eq!(s, 403, "admin:tools must not reach the capability route");
}

async fn spawn_admin_server_with_ceiling(
    pool: PgPool,
    catalog: Catalog,
    ceiling: u64,
) -> std::net::SocketAddr {
    let state = Arc::new(
        AdminState::new(
            Arc::new(LocalAuthenticator::new(pool.clone())),
            Arc::new(SqlPolicyEngine::new(pool.clone())),
            pool,
            Arc::new(catalog),
            Arc::new(ConnectionRegistry::new()),
            KeyRing::generate("k1"),
            Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
            kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
            kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
        )
        .with_background_max_seconds(ceiling),
    );
    let app = admin_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

#[tokio::test]
async fn a_background_tool_is_registered_with_its_warnings_and_a_malformed_declaration_is_400() {
    let _ = shared_log_buf();
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:*").await;
    let addr = spawn_admin_server_with_ceiling(pool.clone(), catalog_with(&[]), 600).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let url = format!("http://{addr}/admin/registry/tools/scan_site");
    let with_bg = |bg: serde_json::Value| {
        let mut t = tool_json("scan_site", &[]);
        t["background"] = bg;
        t
    };
    // Below the ceiling: created, ONE warning (the ignored timeout).
    let (s, text) = put_json(
        &client,
        url.clone(),
        &token,
        &with_bg(serde_json::json!({"deadline_seconds": 600})),
    )
    .await;
    assert_eq!(s, 201, "{text}");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&text).unwrap()["warnings"],
        serde_json::json!(["timeout_seconds is ignored for background tools (the Job runs for background.deadline_seconds)"])
    );
    // Above the ceiling: both warnings; the manifest is stored AS SUBMITTED (the ceiling applies at start).
    let (s, text) = put_json(
        &client,
        url.clone(),
        &token,
        &with_bg(serde_json::json!({"deadline_seconds": 601})),
    )
    .await;
    assert_eq!(s, 200, "{text}");
    let warnings = serde_json::from_str::<serde_json::Value>(&text).unwrap()["warnings"].clone();
    assert_eq!(warnings.as_array().unwrap().len(), 2);
    assert_eq!(warnings[1], "background.deadline_seconds 601 exceeds the operator ceiling 600; tasks will run for at most 600 seconds");
    let got: serde_json::Value = client
        .get(&url)
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        got["background"],
        serde_json::json!({"deadline_seconds": 601})
    );
    // A foreground tool: no body at all (positive control for the warnings above).
    let (s, text) = put_json(&client, url.clone(), &token, &tool_json("scan_site", &[])).await;
    assert_eq!(s, 200);
    let stored: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert!(stored.get("warnings").is_none(), "{text:?}");
    assert_eq!(stored["name"], "scan_site");
    // Malformed declarations are 400 and store nothing new.
    for bad in [
        serde_json::json!({"deadline_seconds": 0}),
        serde_json::json!({"deadline_seconds": 604801}),
        serde_json::json!({}),
        serde_json::json!({"deadline_seconds": 60, "x": 1}),
        serde_json::json!(true),
    ] {
        let (s, _) = put_json(&client, url.clone(), &token, &with_bg(bad.clone())).await;
        assert_eq!(s, 400, "{bad}");
    }
    let got: serde_json::Value = client
        .get(&url)
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        got.get("background").is_none(),
        "the failed puts changed nothing"
    );
}

async fn spawn_admin_server_with_scratch_ceiling(
    pool: PgPool,
    catalog: Catalog,
    ceiling: u32,
    shm_ceiling: u32,
) -> std::net::SocketAddr {
    let state = Arc::new(
        AdminState::new(
            Arc::new(LocalAuthenticator::new(pool.clone())),
            Arc::new(SqlPolicyEngine::new(pool.clone())),
            pool,
            Arc::new(catalog),
            Arc::new(ConnectionRegistry::new()),
            KeyRing::generate("k1"),
            Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
            kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
            kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
        )
        .with_tool_scratch_max_mib(ceiling)
        .with_tool_shm_max_mib(shm_ceiling),
    );
    let app = admin_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

#[tokio::test]
async fn a_scratch_mib_above_the_ceiling_warns_and_is_stored_unclamped() {
    let _ = shared_log_buf();
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:*").await;
    let addr = spawn_admin_server_with_scratch_ceiling(pool.clone(), catalog_with(&[]), 2048, 1024).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let url = format!("http://{addr}/admin/registry/tools/pandoc");
    let with = |v: serde_json::Value| {
        let mut t = tool_json("pandoc", &[]);
        t["scratch_mib"] = v;
        t
    };
    let get = || async {
        client.get(&url).bearer_auth(&token).send().await.unwrap().json::<serde_json::Value>().await.unwrap()
    };
    // Above the ceiling: created, ONE warning with the exact text, the value stored as submitted.
    let (s, text) = put_json(&client, url.clone(), &token, &with(serde_json::json!(4096))).await;
    assert_eq!(s, 201, "{text}");
    let put: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        put["warnings"],
        serde_json::json!(["scratch_mib 4096 exceeds the operator ceiling 2048; the tool will get 2048 MiB"])
    );
    assert_eq!(put["scratch_mib"], 4096, "the PUT response shows the unclamped value");
    assert_eq!(get().await["scratch_mib"], 4096, "GET returns the unclamped value");
    let col = sqlx::query_scalar::<_, Option<i32>>("SELECT scratch_mib FROM tool_manifest WHERE name = 'pandoc'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(col, Some(4096));
    // At the ceiling and below it: no warnings key.
    for ok in [2048, 256, 1] {
        let (s, text) = put_json(&client, url.clone(), &token, &with(serde_json::json!(ok))).await;
        assert_eq!(s, 200, "{ok}: {text}");
        assert!(
            serde_json::from_str::<serde_json::Value>(&text).unwrap().get("warnings").is_none(),
            "{ok}: {text}"
        );
        assert_eq!(get().await["scratch_mib"], ok);
    }
    // Malformed values are 400 and change nothing.
    for bad in [
        serde_json::json!(0),
        serde_json::json!(65537),
        serde_json::json!(1.5),
        serde_json::json!("8"),
    ] {
        let (s, _) = put_json(&client, url.clone(), &token, &with(bad.clone())).await;
        assert_eq!(s, 400, "{bad}");
    }
    assert_eq!(get().await["scratch_mib"], 1, "the failed puts changed nothing");
    // Absent: no warning, and GET omits the key.
    let (s, text) = put_json(&client, url.clone(), &token, &tool_json("pandoc", &[])).await;
    assert_eq!(s, 200, "{text}");
    assert!(serde_json::from_str::<serde_json::Value>(&text).unwrap().get("warnings").is_none());
    assert!(get().await.get("scratch_mib").is_none());
}

const SHM_NO_LIMIT_WARNING: &str =
    "shm_mib is set but resources.limits.memory is not; /dev/shm pages count against the pod's memory and are bounded only by the node";

#[tokio::test]
async fn shm_mib_registers_with_the_right_warnings_and_is_stored_as_submitted() {
    let _ = shared_log_buf();
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:*").await;
    let addr = spawn_admin_server_with_scratch_ceiling(pool.clone(), catalog_with(&[]), 2048, 1024).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let url = format!("http://{addr}/admin/registry/tools/browser");
    let with = |shm: serde_json::Value, resources: serde_json::Value| {
        let mut t = tool_json("browser", &[]);
        if !shm.is_null() {
            t["shm_mib"] = shm;
        }
        t["resources"] = resources;
        t
    };
    let get = || async {
        client.get(&url).bearer_auth(&token).send().await.unwrap().json::<serde_json::Value>().await.unwrap()
    };
    let limited = serde_json::json!({"limits": {"memory": "2Gi"}});
    // Above the ceiling WITH a memory limit: created, ONE warning, the value stored as submitted.
    let (s, text) = put_json(&client, url.clone(), &token, &with(serde_json::json!(4096), limited.clone())).await;
    assert_eq!(s, 201, "{text}");
    let put: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        put["warnings"],
        serde_json::json!(["shm_mib 4096 exceeds the operator ceiling 1024; the tool will get 1024 MiB"])
    );
    assert_eq!(put["shm_mib"], 4096);
    assert_eq!(get().await["shm_mib"], 4096, "GET returns the unclamped value");
    let col = sqlx::query_scalar::<_, Option<i32>>("SELECT shm_mib FROM tool_manifest WHERE name = 'browser'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(col, Some(4096));
    // No memory limit: the memory warning (and no ceiling warning at or below it).
    for shm in [1024, 128, 1] {
        let body = with(serde_json::json!(shm), serde_json::json!({}));
        let (s, text) = put_json(&client, url.clone(), &token, &body).await;
        assert_eq!(s, 200, "{shm}: {text}");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&text).unwrap()["warnings"],
            serde_json::json!([SHM_NO_LIMIT_WARNING]),
            "{shm}"
        );
    }
    // Both warnings, in order.
    let both = with(serde_json::json!(2048), serde_json::json!({"requests": {"memory": "1Gi"}}));
    let (_, text) = put_json(&client, url.clone(), &token, &both).await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&text).unwrap()["warnings"],
        serde_json::json!([
            "shm_mib 2048 exceeds the operator ceiling 1024; the tool will get 1024 MiB",
            SHM_NO_LIMIT_WARNING
        ])
    );
    // At the ceiling with a limit: no warnings key at all.
    let (s, text) = put_json(&client, url.clone(), &token, &with(serde_json::json!(1024), limited.clone())).await;
    assert_eq!(s, 200, "{text}");
    assert!(serde_json::from_str::<serde_json::Value>(&text).unwrap().get("warnings").is_none(), "{text}");
    assert_eq!(get().await["shm_mib"], 1024);
    // Malformed values are 400 and change nothing.
    for bad in [serde_json::json!(0), serde_json::json!(65537), serde_json::json!("128")] {
        let (s, _) = put_json(&client, url.clone(), &token, &with(bad.clone(), limited.clone())).await;
        assert_eq!(s, 400, "{bad}");
    }
    assert_eq!(get().await["shm_mib"], 1024, "the failed puts changed nothing");
    // Absent: no warning, and GET omits the key.
    let (s, text) = put_json(&client, url.clone(), &token, &tool_json("browser", &[])).await;
    assert_eq!(s, 200, "{text}");
    assert!(serde_json::from_str::<serde_json::Value>(&text).unwrap().get("warnings").is_none());
    assert!(get().await.get("shm_mib").is_none());
}

#[tokio::test]
async fn run_as_is_stored_as_submitted_and_out_of_range_values_are_refused() {
    let _ = shared_log_buf();
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:*").await;
    let addr = spawn_admin_server_with_scratch_ceiling(pool.clone(), catalog_with(&[]), 2048, 1024).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let url = format!("http://{addr}/admin/registry/tools/browser");
    let with = |run_as: serde_json::Value| {
        let mut t = tool_json("browser", &[]);
        t["run_as"] = run_as;
        t
    };
    let get = || async {
        client.get(&url).bearer_auth(&token).send().await.unwrap().json::<serde_json::Value>().await.unwrap()
    };
    // run_as alone warns about nothing and is stored as submitted.
    let (s, text) = put_json(&client, url.clone(), &token, &with(serde_json::json!({"uid": 1000, "gid": 1000}))).await;
    assert_eq!(s, 201, "{text}");
    let put: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert!(put.get("warnings").is_none(), "{text}");
    assert_eq!(put["run_as"], serde_json::json!({"uid": 1000, "gid": 1000}));
    let cols: (Option<i32>, Option<i32>) =
        sqlx::query_as("SELECT run_as_uid, run_as_gid FROM tool_manifest WHERE name = 'browser'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(cols, (Some(1000), Some(1000)));
    let (s, text) = put_json(&client, url.clone(), &token, &with(serde_json::json!({"uid": 5, "gid": 6}))).await;
    assert_eq!(s, 200, "{text}");
    assert_eq!(get().await["run_as"], serde_json::json!({"uid": 5, "gid": 6}));
    // Malformed values are 400 and change nothing.
    for bad in [
        serde_json::json!({"uid": 0, "gid": 1000}),
        serde_json::json!({"uid": 1000, "gid": 0}),
        serde_json::json!({"uid": 1000}),
        serde_json::json!({"uid": 1, "gid": 1, "extra": 1}),
    ] {
        let (s, _) = put_json(&client, url.clone(), &token, &with(bad.clone())).await;
        assert_eq!(s, 400, "{bad}");
    }
    assert_eq!(get().await["run_as"], serde_json::json!({"uid": 5, "gid": 6}), "the failed puts changed nothing");
    // Absent: GET omits the key.
    let (s, text) = put_json(&client, url.clone(), &token, &tool_json("browser", &[])).await;
    assert_eq!(s, 200, "{text}");
    assert!(get().await.get("run_as").is_none());
}

async fn spawn_admin_server_with_profiles(
    pool: PgPool,
    catalog: Catalog,
    profiles: &str,
) -> std::net::SocketAddr {
    let state = Arc::new(
        AdminState::new(
            Arc::new(LocalAuthenticator::new(pool.clone())),
            Arc::new(SqlPolicyEngine::new(pool.clone())),
            pool,
            Arc::new(catalog),
            Arc::new(ConnectionRegistry::new()),
            KeyRing::generate("k1"),
            Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
            kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
            kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
        )
        .with_egress_profiles(Arc::new(kubeclaw_coordinator::egress::EgressProfiles::parse(profiles).unwrap())),
    );
    let app = admin_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

/// Review Focus 1 (P10): the PUT is stored as submitted; a bound name with a different image carries the warning.
#[tokio::test]
async fn a_put_of_a_bound_name_with_another_image_warns_and_is_stored() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:*").await;
    let bound_image = format!("ghcr.io/kubeclaw/nmap_scan@sha256:{REAL_DIGEST}");
    let profiles = serde_json::json!({"profiles": [
        {"name": "scan", "tools": [{"name": "nmap_scan", "image": bound_image}]}
    ]})
    .to_string();
    let addr = spawn_admin_server_with_profiles(pool.clone(), catalog_with(&[]), &profiles).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let url = |n: &str| format!("http://{addr}/admin/registry/tools/{n}");
    // The bound image: created, no warnings key.
    let (s, text) = put_json(&client, url("nmap_scan"), &token, &tool_json("nmap_scan", &[])).await;
    assert_eq!(s, 201, "{text}");
    assert!(serde_json::from_str::<serde_json::Value>(&text).unwrap().get("warnings").is_none(), "{text}");
    // A different image under the same name: stored, ONE warning naming the profile and the bound image.
    let other = format!("ghcr.io/kubeclaw/other@sha256:{REAL_DIGEST}");
    let mut moved = tool_json("nmap_scan", &[]);
    moved["image"] = serde_json::json!(other);
    let (s, text) = put_json(&client, url("nmap_scan"), &token, &moved).await;
    assert_eq!(s, 200, "{text}");
    let put: serde_json::Value = serde_json::from_str(&text).unwrap();
    let warnings = put["warnings"].as_array().expect("a warnings array");
    assert_eq!(warnings.len(), 1, "{text}");
    let w = warnings[0].as_str().unwrap();
    assert!(w.contains("'nmap_scan'") && w.contains("'scan'") && w.contains(&bound_image), "{w}");
    assert_eq!(put["image"], other, "the PUT response shows the image as submitted");
    let stored: String = sqlx::query_scalar("SELECT image FROM tool_manifest WHERE name = 'nmap_scan'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, other, "stored as submitted");
    // An unbound name gets no warning, whatever its image.
    let (s, text) = put_json(&client, url("unrelated"), &token, &tool_json("unrelated", &[])).await;
    assert_eq!(s, 201, "{text}");
    assert!(serde_json::from_str::<serde_json::Value>(&text).unwrap().get("warnings").is_none(), "{text}");
}

/// A binding listing several images (a rollout overlap) warns only for an image outside the list; the profiles are read per request, so
/// a reloaded file changes the next PUT's warning without a restart.
#[tokio::test]
async fn an_images_binding_warns_only_for_an_unlisted_image_and_a_reload_applies_to_the_next_put() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:*").await;
    let old = format!("ghcr.io/kubeclaw/old@sha256:{REAL_DIGEST}");
    let bound_image = format!("ghcr.io/kubeclaw/nmap_scan@sha256:{REAL_DIGEST}");
    let parse = |images: &[&str]| {
        kubeclaw_coordinator::egress::EgressProfiles::parse(
            &serde_json::json!({"profiles": [{"name": "scan", "tools": [{"name": "nmap_scan", "images": images}]}]}).to_string(),
        )
        .unwrap()
    };
    let handle = kubeclaw_coordinator::egress::EgressProfilesHandle::from(parse(&[&old, &bound_image]));
    let state = Arc::new(
        AdminState::new(
            Arc::new(LocalAuthenticator::new(pool.clone())),
            Arc::new(SqlPolicyEngine::new(pool.clone())),
            pool.clone(),
            Arc::new(catalog_with(&[])),
            Arc::new(ConnectionRegistry::new()),
            KeyRing::generate("k1"),
            Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
            kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
            kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
        )
        .with_egress_profiles(handle.clone()),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, admin_router(state)).await.unwrap() });
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let url = format!("http://{addr}/admin/registry/tools/nmap_scan");
    // The second listed image: no warning.
    let (s, text) = put_json(&client, url.clone(), &token, &tool_json("nmap_scan", &[])).await;
    assert_eq!(s, 201, "{text}");
    assert!(serde_json::from_str::<serde_json::Value>(&text).unwrap().get("warnings").is_none(), "{text}");
    // An image outside the list: one warning naming every listed image.
    let mut other = tool_json("nmap_scan", &[]);
    other["image"] = serde_json::json!(format!("ghcr.io/kubeclaw/other@sha256:{REAL_DIGEST}"));
    let (s, text) = put_json(&client, url.clone(), &token, &other).await;
    assert_eq!(s, 200, "{text}");
    let put: serde_json::Value = serde_json::from_str(&text).unwrap();
    let w = put["warnings"][0].as_str().expect("a warning");
    assert!(w.contains(&format!("with images '{old}', '{bound_image}'; this")), "{w}");
    assert!(w.contains("a running coordinator picks it up within about a minute"), "{w}");
    // The operator's file drops the registered image (a reload installs it): the next PUT of that image warns.
    handle.install(Arc::new(parse(&[&old])));
    let (s, text) = put_json(&client, url, &token, &tool_json("nmap_scan", &[])).await;
    assert_eq!(s, 200, "{text}");
    let put: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert!(put["warnings"][0].as_str().expect("a warning").contains(&format!("with image '{old}'; this")), "{text}");
}

/// `network: "profile"` is stored and echoed; a PUT with no binding for the tool warns until the operator's file binds it; any other
/// value is refused by the schema; an undeclared tool's GET carries no `network` key.
#[tokio::test]
async fn a_declared_network_is_stored_echoed_and_warned_until_a_binding_exists() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:*").await;
    let handle = kubeclaw_coordinator::egress::EgressProfilesHandle::default();
    let state = Arc::new(
        AdminState::new(
            Arc::new(LocalAuthenticator::new(pool.clone())),
            Arc::new(SqlPolicyEngine::new(pool.clone())),
            pool.clone(),
            Arc::new(catalog_with(&[])),
            Arc::new(ConnectionRegistry::new()),
            KeyRing::generate("k1"),
            Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
            kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
            kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
        )
        .with_egress_profiles(handle.clone()),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, admin_router(state)).await.unwrap() });
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let url = format!("http://{addr}/admin/registry/tools/nmap_scan");
    let get = || async {
        let r = client.get(url.clone()).bearer_auth(&token).send().await.unwrap();
        assert_eq!(r.status(), 200);
        r.json::<serde_json::Value>().await.unwrap()
    };
    let mut declared = tool_json("nmap_scan", &[]);
    declared["network"] = serde_json::json!("profile");
    // No binding: stored, echoed, warned.
    let (s, text) = put_json(&client, url.clone(), &token, &declared).await;
    assert_eq!(s, 201, "{text}");
    let put: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(put["network"], "profile", "{text}");
    assert_eq!(
        put["warnings"],
        serde_json::json!(["network is profile but no egress profile binds tool 'nmap_scan'; calls will be refused until one does"]),
        "{text}"
    );
    assert_eq!(get().await["network"], "profile");
    // The operator binds it (a reload installs the file): the next PUT has no warning.
    handle.install(Arc::new(
        kubeclaw_coordinator::egress::EgressProfiles::parse(
            &serde_json::json!({"profiles": [{"name": "scan", "tools": [{"name": "nmap_scan", "image": declared["image"]}]}]}).to_string(),
        )
        .unwrap(),
    ));
    let (s, text) = put_json(&client, url.clone(), &token, &declared).await;
    assert_eq!(s, 200, "{text}");
    assert!(serde_json::from_str::<serde_json::Value>(&text).unwrap().get("warnings").is_none(), "{text}");
    // Only "profile" is accepted.
    let mut broker = declared.clone();
    broker["network"] = serde_json::json!("broker");
    let (s, text) = put_json(&client, url.clone(), &token, &broker).await;
    assert_eq!(s, 400, "{text}");
    // Undeclared again: GET carries no network key.
    let (s, text) = put_json(&client, url.clone(), &token, &tool_json("nmap_scan", &[])).await;
    assert_eq!(s, 200, "{text}");
    assert!(get().await.get("network").is_none());
}

#[tokio::test]
async fn a_none_to_attested_put_narrows_audits_and_warns() {
    let (pool, _c) = test_pool().await;
    let root = seed_local_user(&pool, "root-flip", "root password 123").await;
    grant(&pool, &root, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "root-flip", "root password 123").await;
    let put = |body: serde_json::Value| {
        let (client, token) = (client.clone(), token.clone());
        async move {
            client
                .put(format!("http://{addr}/admin/registry/channels/dev-flip"))
                .bearer_auth(&token)
                .json(&body)
                .send()
                .await
                .unwrap()
        }
    };
    assert_eq!(
        put(channel_json("dev-flip")).await.status(),
        reqwest::StatusCode::CREATED
    );
    // An instance of the type with a role wider than the (empty) attested-ceiling bound to it.
    sqlx::query("INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ('dev-flip-1', 'dev-flip', '{}'::jsonb, NULL)").execute(&pool).await.unwrap();
    let role: Uuid =
        sqlx::query_scalar("INSERT INTO role (name) VALUES ('flip-role') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', 'tool:x')",
    )
    .bind(role)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'channel_instance', 'dev-flip-1')").bind(role).execute(&pool).await.unwrap();

    let audit = |pool: PgPool| async move {
        sqlx::query_scalar::<_, String>("SELECT reason FROM authz_audit WHERE resource = 'channel-manifest:dev-flip' ORDER BY id").fetch_all(&pool).await.unwrap()
    };
    // A covered role (attested-ceiling is widened for tool:y): bound too, and must NOT be listed.
    kubeclaw_test_support::fixtures::widen_attested_ceiling(&pool, "tool:y").await;
    let covered: Uuid =
        sqlx::query_scalar("INSERT INTO role (name) VALUES ('flip-covered') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', 'tool:y')",
    )
    .bind(covered)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'channel_instance', 'dev-flip-1')")
        .bind(covered)
        .execute(&pool)
        .await
        .unwrap();

    // Positive control for the NO-audit case: an identical re-PUT changes nothing and writes nothing.
    assert_eq!(
        put(channel_json("dev-flip")).await.status(),
        reqwest::StatusCode::OK
    );
    assert!(audit(pool.clone()).await.is_empty());

    let mut attested = channel_json("dev-flip");
    attested["verification"] = serde_json::json!("adapter_attested");
    let resp = put(attested.clone()).await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(
        body["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w == "dev-flip-1: invoke tool:x"),
        "{body}"
    );
    assert_eq!(
        audit(pool.clone()).await,
        vec!["verification:none->adapter_attested".to_string()]
    );
    let who: Option<Uuid> = sqlx::query_scalar(
        "SELECT principal FROM authz_audit WHERE resource = 'channel-manifest:dev-flip'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(who, Some(root.0), "the admin is the principal");

    assert!(
        !body["warnings"].to_string().contains("tool:y"),
        "a covered grant is not warned: {body}"
    );
    // Identical attested re-PUT: not a flip (no second audit row), warnings still returned.
    let again: serde_json::Value = put(attested.clone()).await.json().await.unwrap();
    assert!(
        again["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w == "dev-flip-1: invoke tool:x"),
        "{again}"
    );
    assert_eq!(audit(pool.clone()).await.len(), 1, "no second audit row");

    // Back to none: audited, and one warning that the unverified ceiling may be wider than the attested one.
    let back: serde_json::Value = put(channel_json("dev-flip")).await.json().await.unwrap();
    let back_warnings = back["warnings"].as_array().expect("a warning is returned");
    assert_eq!(back_warnings.len(), 1, "{back}");
    assert!(
        back_warnings[0]
            .as_str()
            .unwrap()
            .contains("unverified ceiling may be wider"),
        "{back}"
    );
    assert_eq!(
        audit(pool.clone()).await.last().map(String::as_str),
        Some("verification:adapter_attested->none")
    );
    // A change between two OTHER schemes is not an attested-posture change: no row.
    let mut oidc = channel_json("dev-flip");
    oidc["verification"] = serde_json::json!("oidc_jwt");
    assert_eq!(put(oidc).await.status(), reqwest::StatusCode::OK);
    assert_eq!(audit(pool.clone()).await.len(), 2);
}

/// A manifest created directly as `adapter_attested` is audited too (reason `verification:(new)->adapter_attested`);
/// a brand-new `none` manifest is not.
#[tokio::test]
async fn creating_a_manifest_directly_as_attested_is_audited() {
    let (pool, _c) = test_pool().await;
    let root = seed_local_user(&pool, "root-new", "root password 123").await;
    grant(&pool, &root, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "root-new", "root password 123").await;
    let put = |body: serde_json::Value, name: &'static str| {
        let (client, token) = (client.clone(), token.clone());
        async move {
            client
                .put(format!("http://{addr}/admin/registry/channels/{name}"))
                .bearer_auth(&token)
                .json(&body)
                .send()
                .await
                .unwrap()
        }
    };
    let audit = |pool: PgPool, name: &'static str| async move {
        sqlx::query_scalar::<_, String>(
            "SELECT reason FROM authz_audit WHERE resource = $1 ORDER BY id",
        )
        .bind(format!("channel-manifest:{name}"))
        .fetch_all(&pool)
        .await
        .unwrap()
    };
    // Control: a new `none` manifest writes nothing.
    assert_eq!(
        put(channel_json("dev-newnone"), "dev-newnone")
            .await
            .status(),
        reqwest::StatusCode::CREATED
    );
    assert!(audit(pool.clone(), "dev-newnone").await.is_empty());
    let mut attested = channel_json("dev-newatt");
    attested["verification"] = serde_json::json!("adapter_attested");
    assert_eq!(
        put(attested, "dev-newatt").await.status(),
        reqwest::StatusCode::CREATED
    );
    assert_eq!(
        audit(pool.clone(), "dev-newatt").await,
        vec!["verification:(new)->adapter_attested".to_string()]
    );
}

/// Forgejo #18/#19/#20: a channel manifest with no `features` and no `image`
/// registers (201) and reads back without either field; `max_message_bytes: 0`
/// ("no limit") registers too; a malformed `image` is still 400.
#[tokio::test]
async fn a_channel_manifest_without_features_or_image_registers_and_zero_max_message_bytes_is_accepted(
) {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:channels").await;
    let addr = spawn_admin_server(pool.clone(), tunnel_catalog()).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let bare = client
        .put(format!("http://{addr}/admin/registry/channels/bare"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "type": "bare", "credential_mode": "brokered", "verification": "none",
            "allowed_entries": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bare.status(), 201);
    let got: serde_json::Value = client
        .get(format!("http://{addr}/admin/registry/channels/bare"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        got.get("image").is_none() && got.get("features").is_none(),
        "{got}"
    );

    let zero = client
        .put(format!("http://{addr}/admin/registry/channels/zero"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "type": "zero", "credential_mode": "brokered", "verification": "none",
            "allowed_entries": [], "features": {"max_message_bytes": 0, "redaction": true}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(zero.status(), 201);

    let bad_image = client
        .put(format!("http://{addr}/admin/registry/channels/badimg"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "type": "badimg", "image": "ghcr.io/x:latest", "credential_mode": "brokered",
            "verification": "none", "allowed_entries": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        bad_image.status(),
        400,
        "image shape is still checked when present"
    );
}

/// #26: a PUT answers with the stored resource (what a GET returns), with `warnings` as an extra field only when there are any.
#[tokio::test]
async fn put_returns_the_stored_manifest_for_tools_capabilities_and_channels() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let tool = tool_json("item_tool", &[]);
    let (s, text) = put_json(
        &client,
        format!("http://{addr}/admin/registry/tools/item_tool"),
        &token,
        &tool,
    )
    .await;
    assert_eq!(s, 201);
    let put: serde_json::Value = serde_json::from_str(&text).unwrap();
    let got: serde_json::Value = client
        .get(format!("http://{addr}/admin/registry/tools/item_tool"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(put, got, "PUT returns exactly what GET returns");

    let channel = channel_json("itemchan");
    let (s, text) = put_json(
        &client,
        format!("http://{addr}/admin/registry/channels/itemchan"),
        &token,
        &channel,
    )
    .await;
    assert_eq!(s, 201);
    let put: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(put["type"], "itemchan", "{text}");
    assert!(put.get("warnings").is_none());
}

#[tokio::test]
async fn capability_user_credentials_are_validated_stored_and_round_trip_on_get() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:capabilities").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let put = |body: serde_json::Value| {
        let (client, token) = (client.clone(), token.clone());
        async move {
            client
                .put(format!("http://{addr}/admin/registry/capabilities/echo"))
                .bearer_auth(&token)
                .json(&body)
                .send()
                .await
                .unwrap()
        }
    };
    let with = |names: Vec<String>| {
        let mut v = capability_json("echo", &[]);
        v["user_credentials"] = serde_json::json!(names);
        v
    };
    let distinct = |n: usize| (0..n).map(|i| format!("svc-{i}")).collect::<Vec<_>>();

    // 17 distinct names -> 400 naming the bound; nothing stored.
    let r = put(with(distinct(17))).await;
    assert_eq!(r.status(), 400);
    let body = r.text().await.unwrap();
    assert!(
        body.contains("user_credentials") && body.contains("16"),
        "{body}"
    );
    // An invalid name -> 400.
    assert_eq!(put(with(vec!["Bad_Name".into()])).await.status(), 400);
    // Not a string -> 400 (schema).
    let mut bad = capability_json("echo", &[]);
    bad["user_credentials"] = serde_json::json!([1]);
    assert_eq!(put(bad).await.status(), 400);
    // 16 distinct + repeats -> accepted (control), and the GET round-trips the field.
    let mut names = distinct(16);
    names.extend(["svc-0".to_string(), "svc-5".to_string()]);
    assert_eq!(put(with(names.clone())).await.status(), 201);
    let got: serde_json::Value = client
        .get(format!("http://{addr}/admin/registry/capabilities/echo"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(got["user_credentials"], serde_json::json!(names));
    // A capability that declares none serialises without the member (byte-identical to before).
    assert_eq!(put(capability_json("echo", &[])).await.status(), 200);
    let got: serde_json::Value = client
        .get(format!("http://{addr}/admin/registry/capabilities/echo"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(got.get("user_credentials").is_none(), "{got}");
}

/// #133 / #134 / #136 harness: an admin with the capability grant.
async fn capability_admin() -> (
    PgPool,
    kubeclaw_test_support::Guard,
    std::net::SocketAddr,
    reqwest::Client,
    String,
) {
    let (pool, guard) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:capabilities").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    (pool, guard, addr, client, token)
}

/// #133: names that would make the `<name>__<tool>` qualified name ambiguous or too long are refused with
/// `field: name`; the boundary (61 chars, single inner underscore) is accepted.
#[tokio::test]
async fn putting_a_capability_with_an_ambiguous_or_overlong_name_is_400_with_field_name() {
    let (_pool, _c, addr, client, token) = capability_admin().await;
    for bad in ["a__b", "_a", "a_", &"a".repeat(62)] {
        let r = client
            .put(format!("http://{addr}/admin/registry/capabilities/{bad}"))
            .bearer_auth(&token)
            .json(&capability_json(bad, &[]))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400, "{bad}");
        let body: serde_json::Value = r.json().await.unwrap();
        assert_eq!(body["field"], "name", "{bad}: {body}");
    }
    for ok in ["a_b", &"a".repeat(61)] {
        let (s, text) = put_json(
            &client,
            format!("http://{addr}/admin/registry/capabilities/{ok}"),
            &token,
            &capability_json(ok, &[]),
        )
        .await;
        assert_eq!(s, 201, "{ok}: {text}");
    }
}

/// Review focus 5: a manifest stored before the rules existed still loads and lists, and a PUT of a different
/// capability still succeeds. Only a new put of the offending name is checked.
#[tokio::test]
async fn a_stored_capability_with_a_now_invalid_name_still_loads_lists_and_does_not_block_other_puts(
) {
    let (pool, _c, addr, client, token) = capability_admin().await;
    let legacy: kubeclaw_store::registry::CapabilityManifest =
        serde_json::from_value(capability_json("legacy__cap", &[])).unwrap();
    kubeclaw_store::registry::put_capability(&pool, &legacy)
        .await
        .unwrap();

    let got = client
        .get(format!(
            "http://{addr}/admin/registry/capabilities/legacy__cap"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(got.status(), 200);
    let list: serde_json::Value = client
        .get(format!("http://{addr}/admin/registry/capabilities"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(list.to_string().contains("legacy__cap"), "{list}");
    assert!(
        kubeclaw_store::registry::get_capability(&pool, "legacy__cap")
            .await
            .unwrap()
            .is_some()
    );

    let (s, text) = put_json(
        &client,
        format!("http://{addr}/admin/registry/capabilities/other"),
        &token,
        &capability_json("other", &[]),
    )
    .await;
    assert_eq!(s, 201, "{text}");
    // Re-putting the legacy name is the one thing that is refused.
    let (s, _) = put_json(
        &client,
        format!("http://{addr}/admin/registry/capabilities/legacy__cap"),
        &token,
        &capability_json("legacy__cap", &[]),
    )
    .await;
    assert_eq!(s, 400);
}

/// #136: a plain-http endpoint is accepted with a warning naming `http`; https carries no such warning.
#[tokio::test]
async fn an_http_capability_endpoint_warns_and_an_https_one_does_not() {
    let (_pool, _c, addr, client, token) = capability_admin().await;
    let url = format!("http://{addr}/admin/registry/capabilities/echo");
    let (s, text) = put_json(&client, url.clone(), &token, &capability_json("echo", &[])).await;
    assert_eq!(s, 201, "{text}");
    let body: serde_json::Value = serde_json::from_str(&text).unwrap();
    let warnings = body["warnings"].as_array().expect("http warns").clone();
    assert!(
        warnings
            .iter()
            .any(|w| w.as_str().unwrap().contains("http")),
        "{warnings:?}"
    );
    let mut https = capability_json("echo", &[]);
    https["endpoint"] = "https://capability-echo:8443/mcp".into();
    let (s, text) = put_json(&client, url, &token, &https).await;
    assert_eq!(s, 200, "{text}");
    let body: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert!(
        body.get("warnings").is_none(),
        "https must not warn: {body}"
    );
}

/// `include_text` is accepted on `on_turn_post` (stored, round-trips on GET) and refused on any other non-`on_turn_pre` hook.
#[tokio::test]
async fn capability_hook_config_include_text_allowed_on_turn_post_refused_on_attachment() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:capabilities").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let url = format!("http://{addr}/admin/registry/capabilities/echo");
    let put = |hook: &str| {
        let mut v = capability_json("echo", &[]);
        v["hooks"] = serde_json::json!([hook]);
        v["hook_config"] = serde_json::json!({ hook: {"include_text": true} });
        client.put(&url).bearer_auth(&token).json(&v).send()
    };
    let r = put("kubeclaw.on_attachment").await.unwrap();
    assert_eq!(r.status(), 400);
    let body = r.text().await.unwrap();
    assert!(
        body.contains(
            "hook_config include_text is only allowed on kubeclaw.on_turn_pre, kubeclaw.on_turn_reply and kubeclaw.on_turn_post, \
             not kubeclaw.on_attachment"
        ),
        "{body}"
    );
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM capability_manifest")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0, "the refused PUT stored nothing");
    assert_eq!(put("kubeclaw.on_turn_post").await.unwrap().status(), 201);
    let got = client
        .get(&url)
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert_eq!(
        got["hook_config"],
        serde_json::json!({"kubeclaw.on_turn_post": {"include_text": true}})
    );
}

/// Guard hooks (spec 3.2): `on_tool_result` and its `on_error` / `include_content` members round-trip PUT -> GET with no migration,
/// and each violation is a 400 naming the member and hook.
#[tokio::test]
async fn capability_guard_hook_config_round_trips_and_each_violation_is_a_400() {
    use serde_json::json;
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:capabilities").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let url = format!("http://{addr}/admin/registry/capabilities/echo");
    let put = |hooks: serde_json::Value, hc: serde_json::Value| {
        let mut v = capability_json("echo", &[]);
        v["hooks"] = hooks;
        v["hook_config"] = hc;
        client.put(&url).bearer_auth(&token).json(&v).send()
    };
    let refused = |r: reqwest::Response, needle: &'static str| async move {
        assert_eq!(r.status(), 400);
        // the body is JSON, so quotes in the message arrive escaped: compare the decoded message
        let body = r.json::<serde_json::Value>().await.unwrap();
        // The message says what is wrong, `field` where (a value of the request is in neither).
        let msg = format!(
            "{} {}",
            body["message"].as_str().unwrap_or_default(),
            body["field"].as_str().unwrap_or_default()
        );
        assert!(msg.contains(needle), "wanted {needle:?} in {body}");
    };
    refused(
        put(json!(["kubeclaw.on_attachment"]), json!({"kubeclaw.on_attachment": {"on_error": "open"}})).await.unwrap(),
        "hook_config on_error is only allowed on kubeclaw.on_turn_pre, kubeclaw.on_turn_reply, kubeclaw.on_tool_result and kubeclaw.on_tool_call, not kubeclaw.on_attachment",
    ).await;
    refused(
        put(
            json!(["kubeclaw.on_turn_pre"]),
            json!({"kubeclaw.on_turn_pre": {"on_error": "close"}}),
        )
        .await
        .unwrap(),
        "hook_config on_error must be \"open\" or \"closed\"",
    )
    .await;
    refused(
        put(
            json!(["kubeclaw.on_turn_pre"]),
            json!({"kubeclaw.on_turn_pre": {"on_error": 5}}),
        )
        .await
        .unwrap(),
        "on_error",
    )
    .await;
    refused(
        put(json!(["kubeclaw.on_turn_pre"]), json!({"kubeclaw.on_turn_pre": {"include_content": true}})).await.unwrap(),
        "hook_config include_content is only allowed on kubeclaw.on_tool_result, not kubeclaw.on_turn_pre",
    ).await;
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM capability_manifest")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0, "refused PUTs stored nothing");
    let hc = json!({
        "kubeclaw.on_turn_pre": {"on_error": "closed", "include_text": true},
        "kubeclaw/on_tool_result": {"on_error": "open", "include_content": true, "budget_secs": 12},
    });
    assert_eq!(
        put(
            json!(["kubeclaw.on_turn_pre", "kubeclaw/on_tool_result"]),
            hc.clone()
        )
        .await
        .unwrap()
        .status(),
        201
    );
    let got = client
        .get(&url)
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert_eq!(
        got["hooks"],
        json!(["kubeclaw.on_turn_pre", "kubeclaw/on_tool_result"])
    );
    assert_eq!(got["hook_config"], hc);
}

/// Hook extensions (spec 3.1-3.2): `on_turn_reply` and `include_metadata` round-trip PUT -> GET with no migration, and
/// `include_metadata` is refused on every other hook with the exact message.
#[tokio::test]
async fn on_turn_reply_and_include_metadata_round_trip_and_are_refused_where_not_allowed() {
    let (pool, _g) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:capabilities").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let url = format!("http://{addr}/admin/registry/capabilities/echo");
    let mut v = capability_json("echo", &[]);
    v["hooks"] = serde_json::json!([
        "kubeclaw.on_turn_pre",
        "kubeclaw/on_turn_reply",
        "kubeclaw.on_turn_post"
    ]);
    v["hook_config"] = serde_json::json!({
        "kubeclaw/on_turn_reply": {"on_error": "open", "include_text": true, "budget_secs": 12},
        "kubeclaw.on_turn_post": {"include_metadata": true},
    });
    assert_eq!(
        client
            .put(&url)
            .bearer_auth(&token)
            .json(&v)
            .send()
            .await
            .unwrap()
            .status(),
        201
    );
    let got: serde_json::Value = client
        .get(&url)
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(got["hooks"], v["hooks"]);
    assert_eq!(got["hook_config"], v["hook_config"]);
    // include_metadata on on_turn_pre: 400 with the exact message, nothing stored
    let mut bad = capability_json("echo2", &[]);
    bad["hooks"] = serde_json::json!(["kubeclaw.on_turn_pre"]);
    bad["hook_config"] = serde_json::json!({"kubeclaw.on_turn_pre": {"include_metadata": true}});
    let r = client
        .put(format!("http://{addr}/admin/registry/capabilities/echo2"))
        .bearer_auth(&token)
        .json(&bad)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let body = r.text().await.unwrap();
    assert!(
        body.contains("hook_config include_metadata is only allowed on kubeclaw.on_turn_post, not kubeclaw.on_turn_pre"),
        "{body}"
    );
    // declaring both spellings of the new hook is the existing doubly-declared 400
    let mut both = capability_json("echo3", &[]);
    both["hooks"] = serde_json::json!(["kubeclaw.on_turn_reply", "kubeclaw/on_turn_reply"]);
    let r = client
        .put(format!("http://{addr}/admin/registry/capabilities/echo3"))
        .bearer_auth(&token)
        .json(&both)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    assert!(r.text().await.unwrap().contains("kubeclaw.on_turn_reply"));
}

/// A guard `hook_config` entry the reader cannot understand (an unknown scope string, an entry that is not an object, a scope that is
/// not a string) is shown by GET as `{"scope": ""}`: the stored value is never echoed. A readable neighbour entry is shown as stored.
#[tokio::test]
async fn an_unreadable_guard_hook_config_entry_is_shown_as_an_empty_scope_and_never_echoed() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:capabilities").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let mut body = capability_json("echo", &[]);
    body["hooks"] = serde_json::json!(["kubeclaw.on_tool_call", "kubeclaw.on_tool_result"]);
    let r = client
        .put(format!("http://{addr}/admin/registry/capabilities/echo"))
        .bearer_auth(&token)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert!(r.status() == 201 || r.status() == 200, "{}", r.status());
    let get = || {
        let (client, token) = (client.clone(), token.clone());
        async move {
            client
                .get(format!("http://{addr}/admin/registry/capabilities/echo"))
                .bearer_auth(&token)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap()
        }
    };
    let seed = |config: serde_json::Value| {
        let pool = pool.clone();
        async move {
            sqlx::query("UPDATE capability_manifest SET hook_config = $1 WHERE name = 'echo'")
                .bind(config)
                .execute(&pool)
                .await
                .unwrap();
        }
    };
    // positive control: a readable scope is shown as stored
    seed(serde_json::json!({"kubeclaw.on_tool_call": {"scope": "all"}})).await;
    let text = get().await;
    let got: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(got["hook_config"]["kubeclaw.on_tool_call"]["scope"], "all", "{text}");

    let secret = "sekrit-scope-value";
    for (what, config) in [
        (
            "an unknown scope string",
            serde_json::json!({"kubeclaw.on_tool_call": {"scope": secret, "on_error": "open"}}),
        ),
        (
            "an entry that is not an object",
            serde_json::json!({"kubeclaw.on_tool_call": secret}),
        ),
        (
            "a scope that is not a string",
            serde_json::json!({"kubeclaw.on_tool_call": {"scope": {"x": secret}}}),
        ),
    ] {
        seed(config).await;
        let text = get().await;
        let got: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            got["hook_config"]["kubeclaw.on_tool_call"]["scope"], "",
            "{what}: {text}"
        );
        assert!(!text.contains(secret), "{what}: the stored value is never echoed: {text}");
    }
}

/// Forgejo #122 #123: `hook_config` is validated at PUT, stored deduplicated, round-trips on GET and is omitted when empty.
#[tokio::test]
async fn capability_hook_config_is_validated_stored_deduplicated_and_round_trips_on_get() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:capabilities").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let put = |body: serde_json::Value| {
        let (client, token) = (client.clone(), token.clone());
        async move {
            client
                .put(format!("http://{addr}/admin/registry/capabilities/echo"))
                .bearer_auth(&token)
                .json(&body)
                .send()
                .await
                .unwrap()
        }
    };
    let get = || {
        let (client, token) = (client.clone(), token.clone());
        async move {
            client
                .get(format!("http://{addr}/admin/registry/capabilities/echo"))
                .bearer_auth(&token)
                .send()
                .await
                .unwrap()
                .json::<serde_json::Value>()
                .await
                .unwrap()
        }
    };
    let with = |hooks: serde_json::Value, hc: serde_json::Value| {
        let mut v = capability_json("echo", &[]);
        v["hooks"] = hooks;
        v["hook_config"] = hc;
        v
    };
    let hooks = serde_json::json!([
        "kubeclaw.on_turn_pre",
        "kubeclaw/on_attachment",
        "kubeclaw.on_principal_erased"
    ]);
    // Refusals (each 400, nothing stored).
    for bad in [
        serde_json::json!({"kubeclaw.on_turn_post": {"budget_secs": 5}}), // not declared
        serde_json::json!({"kubeclaw.on_principal_erased": {"budget_secs": 5}}),
        serde_json::json!({"kubeclaw.on_turn_pre": {"mime": ["image/*"]}}),
        serde_json::json!({"kubeclaw.on_attachment": {"mime": []}}),
        serde_json::json!({"kubeclaw.on_attachment": {"mime": ["*/*"]}}),
        serde_json::json!({"kubeclaw.on_attachment": {"mime": ["Image/PNG"]}}),
        serde_json::json!({"kubeclaw.on_attachment": {"mime": ["image/png;q=1"]}}),
        serde_json::json!({"kubeclaw.on_turn_pre": {"budget_secs": 0}}),
        serde_json::json!({"kubeclaw.on_turn_pre": {"budget_secs": 121}}),
        serde_json::json!({"kubeclaw.on_turn_pre": {"budget_secs": 5}, "kubeclaw/on_turn_pre": {"budget_secs": 6}}),
    ] {
        let r = put(with(hooks.clone(), bad.clone())).await;
        assert_eq!(r.status(), 400, "{bad}: {}", r.text().await.unwrap());
    }
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM capability_manifest")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0);
    // Accepted: either spelling keys a declared hook; duplicate MIME entries are deduplicated.
    let good = serde_json::json!({
        "kubeclaw/on_turn_pre": {"budget_secs": 20},
        "kubeclaw.on_attachment": {"mime": ["image/*", "application/pdf", "image/*"]}
    });
    assert_eq!(put(with(hooks.clone(), good)).await.status(), 201);
    let got = get().await;
    assert_eq!(
        got["hook_config"],
        serde_json::json!({
            "kubeclaw/on_turn_pre": {"budget_secs": 20},
            "kubeclaw.on_attachment": {"mime": ["image/*", "application/pdf"]}
        })
    );
    // Same content, different key order: not a change (health is not reset).
    let health_row = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM capability_health WHERE name = 'echo'")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    sqlx::query("INSERT INTO capability_health (name, status) VALUES ('echo', 'healthy')")
        .execute(&pool)
        .await
        .unwrap();
    let reordered = serde_json::json!({
        "kubeclaw.on_attachment": {"mime": ["image/*", "application/pdf"]},
        "kubeclaw/on_turn_pre": {"budget_secs": 20}
    });
    assert_eq!(put(with(hooks.clone(), reordered)).await.status(), 200);
    assert_eq!(health_row().await, 1, "an identical re-put keeps health");
    // Changing only hook_config resets health.
    let changed = serde_json::json!({"kubeclaw/on_turn_pre": {"budget_secs": 21}});
    assert_eq!(put(with(hooks.clone(), changed)).await.status(), 200);
    assert_eq!(health_row().await, 0, "a hook_config change resets health");
    // Empty / absent hook_config is omitted from GET (byte-identical bodies).
    assert_eq!(
        put(with(hooks.clone(), serde_json::json!({})))
            .await
            .status(),
        200
    );
    assert!(get().await.get("hook_config").is_none());
}

/// on_task_complete: the hook is accepted in both spellings, `include_result` round-trips, and the PUT-time rules hold.
#[tokio::test]
async fn capability_task_complete_hook_and_include_result_are_validated_and_round_trip() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:capabilities").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let put = |body: serde_json::Value| {
        let (client, token) = (client.clone(), token.clone());
        async move {
            client
                .put(format!("http://{addr}/admin/registry/capabilities/echo"))
                .bearer_auth(&token)
                .json(&body)
                .send()
                .await
                .unwrap()
        }
    };
    let with = |hooks: serde_json::Value, hc: serde_json::Value| {
        let mut v = capability_json("echo", &[]);
        v["hooks"] = hooks;
        v["hook_config"] = hc;
        v
    };
    for spelling in ["kubeclaw.on_task_complete", "kubeclaw/on_task_complete"] {
        let r = put(with(
            serde_json::json!([spelling]),
            serde_json::json!({spelling: {"budget_secs": 12, "include_result": true}}),
        ))
        .await;
        assert!(
            r.status() == 201 || r.status() == 200,
            "{spelling}: {}",
            r.status()
        );
        let stored: serde_json::Value =
            sqlx::query_scalar("SELECT hook_config FROM capability_manifest WHERE name = 'echo'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stored[spelling]["include_result"], true, "{spelling}");
    }
    // both spellings of one hook: the existing 400
    let r = put(with(
        serde_json::json!(["kubeclaw.on_task_complete", "kubeclaw/on_task_complete"]),
        serde_json::json!({}),
    ))
    .await;
    assert_eq!(r.status(), 400);
    // refusals: include_result on another hook, a non-boolean, a bad budget, mime on the new hook
    let hooks = serde_json::json!([
        "kubeclaw.on_task_complete",
        "kubeclaw.on_turn_post",
        "kubeclaw.on_principal_erased"
    ]);
    for bad in [
        serde_json::json!({"kubeclaw.on_turn_post": {"include_result": true}}),
        serde_json::json!({"kubeclaw.on_principal_erased": {"include_result": true}}),
        serde_json::json!({"kubeclaw.on_task_complete": {"include_result": "yes"}}),
        serde_json::json!({"kubeclaw.on_task_complete": {"include_result": 1}}),
        serde_json::json!({"kubeclaw.on_task_complete": {"budget_secs": 0}}),
        serde_json::json!({"kubeclaw.on_task_complete": {"mime": ["image/*"]}}),
    ] {
        let r = put(with(hooks.clone(), bad.clone())).await;
        assert_eq!(r.status(), 400, "{bad}: {}", r.text().await.unwrap());
    }
}

/// by_handle: accepted on on_attachment in both spellings and round-trips; refused (exact C12 text) on every other hook; a non-boolean is a 400.
#[tokio::test]
async fn capability_by_handle_is_validated_per_hook_and_round_trips() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:capabilities").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let put = |body: serde_json::Value| {
        let (client, token) = (client.clone(), token.clone());
        async move {
            client
                .put(format!("http://{addr}/admin/registry/capabilities/echo"))
                .bearer_auth(&token)
                .json(&body)
                .send()
                .await
                .unwrap()
        }
    };
    let with = |hooks: serde_json::Value, hc: serde_json::Value| {
        let mut v = capability_json("echo", &[]);
        v["hooks"] = hooks;
        v["hook_config"] = hc;
        v
    };
    // the first PUT creates the capability (201); the second replaces it (200)
    for (spelling, want) in [("kubeclaw.on_attachment", 201), ("kubeclaw/on_attachment", 200)] {
        let r = put(with(serde_json::json!([spelling]), serde_json::json!({spelling: {"by_handle": true}}))).await;
        assert_eq!(r.status(), want, "{spelling}");
        let stored: serde_json::Value = sqlx::query_scalar("SELECT hook_config FROM capability_manifest WHERE name = 'echo'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored[spelling]["by_handle"], true, "{spelling}");
    }
    // the exact C12 text on a hook that is not on_attachment
    let r = put(with(serde_json::json!(["kubeclaw.on_turn_pre"]), serde_json::json!({"kubeclaw.on_turn_pre": {"by_handle": true}}))).await;
    assert_eq!(r.status(), 400);
    let body = r.text().await.unwrap();
    assert!(
        body.contains("hook_config by_handle is only allowed on kubeclaw.on_attachment, not kubeclaw.on_turn_pre"),
        "{body}"
    );
    // a non-boolean is refused by the manifest schema / serde
    for bad in [serde_json::json!("yes"), serde_json::json!(1), serde_json::json!(null)] {
        let r = put(with(serde_json::json!(["kubeclaw.on_attachment"]), serde_json::json!({"kubeclaw.on_attachment": {"by_handle": bad.clone()}}))).await;
        assert_eq!(r.status(), 400, "{bad}");
    }
}

const REPLY_RICH_PLAIN: &str = "on_turn_reply without include_rich: attachments and links in replies are delivered without this guard's review";
const REPLY_RICH_MANDATORY: &str = "mandatory on_turn_reply without include_rich: attachments and links in replies bypass this mandatory review";

/// include_rich: refused (exact text) on any other hook, a non-boolean is a 400, round-trips under both spellings, turning it on is logged
/// once per widening, and a declared reply hook without it warns (plain for granted, stronger for scope all).
#[tokio::test]
async fn capability_include_rich_is_validated_warns_and_logs_the_widening() {
    let log = shared_log_buf();
    let (_pool, _g, addr, c, _caps, both) = two_admins().await;
    let widened = |l: &str| l.contains("admin registry hook include_rich widened") && l.contains("name=rich ") && l.contains("kubeclaw.on_turn_reply");
    let count = |log: &std::sync::Arc<std::sync::Mutex<Vec<u8>>>| String::from_utf8_lossy(&log.lock().unwrap()).lines().filter(|l| widened(l)).count();
    // 1. declared without the member: created with the plain warning, no widening
    let r = put_cap(&c, addr, &both, "rich", &reply_guard("rich", None)).await;
    assert_eq!(r.status(), 201);
    assert_eq!(r.json::<serde_json::Value>().await.unwrap()["warnings"], serde_json::json!([REPLY_RICH_PLAIN]));
    assert_eq!(count(&log), 0);
    // 2. turning it on (dotted spelling): stored, round-trips, no warning, logged once
    let mut on = reply_guard("rich", None);
    on["hook_config"]["kubeclaw.on_turn_reply"]["include_rich"] = serde_json::json!(true);
    let r = put_cap(&c, addr, &both, "rich", &on).await;
    assert_eq!(r.status(), 200);
    assert!(r.json::<serde_json::Value>().await.unwrap().get("warnings").is_none(), "opted in: no rich warning");
    let got = stored(&c, addr, &both, "rich").await.json::<serde_json::Value>().await.unwrap();
    assert_eq!(got["hook_config"]["kubeclaw.on_turn_reply"]["include_rich"], true);
    assert_eq!(count(&log), 1, "positive control: the widening is logged");
    // an identical re-put and a respelling are not events
    assert_eq!(put_cap(&c, addr, &both, "rich", &on).await.status(), 200);
    let mut slash = reply_guard("rich", None);
    slash["hooks"] = serde_json::json!(["kubeclaw/on_turn_reply"]);
    slash["hook_config"] = serde_json::json!({"kubeclaw/on_turn_reply": {"on_error": "closed", "include_rich": true}});
    assert_eq!(put_cap(&c, addr, &both, "rich", &slash).await.status(), 200);
    assert_eq!(count(&log), 1);
    // turning it off, then on again, is a second widening
    let mut off = reply_guard("rich", None);
    off["hook_config"]["kubeclaw.on_turn_reply"]["include_rich"] = serde_json::json!(false);
    let r = put_cap(&c, addr, &both, "rich", &off).await;
    assert_eq!(r.json::<serde_json::Value>().await.unwrap()["warnings"], serde_json::json!([REPLY_RICH_PLAIN]), "false warns like absent");
    assert_eq!(count(&log), 1, "narrowing is not an event");
    assert_eq!(put_cap(&c, addr, &both, "rich", &on).await.status(), 200);
    assert_eq!(count(&log), 2);
    // 3. a mandatory guard: the coverage line, then the stronger warning; opted in, only the coverage line
    let r = put_cap(&c, addr, &both, "richall", &reply_guard("richall", Some("all"))).await;
    let w = r.json::<serde_json::Value>().await.unwrap()["warnings"].clone();
    assert_eq!(w.as_array().unwrap().len(), 2, "{w}");
    assert_eq!(w[1], REPLY_RICH_MANDATORY);
    assert!(!w.as_array().unwrap().iter().any(|x| x == REPLY_RICH_PLAIN), "{w}");
    let mut all_on = reply_guard("richall", Some("all"));
    all_on["hook_config"]["kubeclaw.on_turn_reply"]["include_rich"] = serde_json::json!(true);
    let w = put_cap(&c, addr, &both, "richall", &all_on).await.json::<serde_json::Value>().await.unwrap()["warnings"].clone();
    assert_eq!(w, serde_json::json!(["hook kubeclaw.on_turn_reply is mandatory for all principals, including anonymous and unverified-channel senders"]));
    // 4. a hook that does not declare on_turn_reply gets no rich warning
    let mut pre = capability_json("richpre", &[]);
    pre["hooks"] = serde_json::json!(["kubeclaw.on_turn_pre"]);
    let r = put_cap(&c, addr, &both, "richpre", &pre).await;
    let body = r.json::<serde_json::Value>().await.unwrap();
    assert!(!body["warnings"].to_string().contains("include_rich"), "{body}");
    // 5. refused on any other hook, with the exact text; a non-boolean is a 400
    let mut wrong = capability_json("richbad", &[]);
    wrong["hooks"] = serde_json::json!(["kubeclaw.on_turn_pre"]);
    wrong["hook_config"] = serde_json::json!({"kubeclaw.on_turn_pre": {"include_rich": true}});
    let r = put_cap(&c, addr, &both, "richbad", &wrong).await;
    assert_eq!(r.status(), 400);
    let body = r.text().await.unwrap();
    assert!(body.contains("hook_config include_rich is only allowed on kubeclaw.on_turn_reply, not kubeclaw.on_turn_pre"), "{body}");
    for bad in [serde_json::json!("yes"), serde_json::json!(1), serde_json::json!(null)] {
        let mut m = reply_guard("richbad", None);
        m["hook_config"]["kubeclaw.on_turn_reply"]["include_rich"] = bad.clone();
        assert_eq!(put_cap(&c, addr, &both, "richbad", &m).await.status(), 400, "{bad}");
    }
    assert_eq!(stored(&c, addr, &both, "richbad").await.status(), 404, "nothing was stored");
}

/// A started admin server with a logged-in capability admin; the four retain tests below share this setup.
async fn retain_env() -> (PgPool, kubeclaw_test_support::Guard, std::net::SocketAddr, reqwest::Client, String) {
    let (pool, g) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:capabilities").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    (pool, g, addr, client, token)
}

/// `capability_json(name)` with `hooks` and `hook_config` replaced.
fn retain_body(name: &str, hooks: serde_json::Value, hook_config: serde_json::Value) -> serde_json::Value {
    let mut v = capability_json(name, &[]);
    v["hooks"] = hooks;
    v["hook_config"] = hook_config;
    v
}

#[tokio::test]
async fn put_accepts_retain_on_on_attachment_and_get_returns_it() {
    let (pool, _g, addr, client, token) = retain_env().await;
    let url = format!("http://{addr}/admin/registry/capabilities/echo");
    // the first PUT creates the capability (201); the second replaces it (200); both spellings are accepted and stored as written
    for (spelling, want) in [("kubeclaw.on_attachment", 201), ("kubeclaw/on_attachment", 200)] {
        let body = retain_body("echo", serde_json::json!([spelling]), serde_json::json!({spelling: {"retain": true}}));
        let r = client.put(&url).bearer_auth(&token).json(&body).send().await.unwrap();
        assert_eq!(r.status(), want, "{spelling}");
        let stored: serde_json::Value = sqlx::query_scalar("SELECT hook_config FROM capability_manifest WHERE name = 'echo'").fetch_one(&pool).await.unwrap();
        assert_eq!(stored[spelling]["retain"], true, "{spelling}");
        let got: serde_json::Value = client.get(&url).bearer_auth(&token).send().await.unwrap().json().await.unwrap();
        assert_eq!(got["hook_config"][spelling]["retain"], true, "GET returns it: {got}");
    }
    // retain false is accepted too, and stored
    let body = retain_body("echo", serde_json::json!(["kubeclaw.on_attachment"]), serde_json::json!({"kubeclaw.on_attachment": {"retain": false}}));
    assert_eq!(client.put(&url).bearer_auth(&token).json(&body).send().await.unwrap().status(), 200);
}

#[tokio::test]
async fn put_refuses_retain_on_another_hook_with_the_exact_text() {
    let (_pool, _g, addr, client, token) = retain_env().await;
    let url = format!("http://{addr}/admin/registry/capabilities/echo");
    let body = retain_body("echo", serde_json::json!(["kubeclaw.on_turn_pre"]), serde_json::json!({"kubeclaw.on_turn_pre": {"retain": true}}));
    let r = client.put(&url).bearer_auth(&token).json(&body).send().await.unwrap();
    assert_eq!(r.status(), 400);
    let text = r.text().await.unwrap();
    assert!(text.contains("hook_config retain is only allowed on kubeclaw.on_attachment, not kubeclaw.on_turn_pre"), "{text}");
    // control: the same body on on_attachment is accepted, so the 400 above is the hook rule and nothing else
    let ok = retain_body("echo", serde_json::json!(["kubeclaw.on_attachment"]), serde_json::json!({"kubeclaw.on_attachment": {"retain": true}}));
    assert_eq!(client.put(&url).bearer_auth(&token).json(&ok).send().await.unwrap().status(), 201);
}

#[tokio::test]
async fn put_refuses_a_non_boolean_retain() {
    let (_pool, _g, addr, client, token) = retain_env().await;
    let url = format!("http://{addr}/admin/registry/capabilities/echo");
    for bad in [serde_json::json!("yes"), serde_json::json!(1), serde_json::json!(null)] {
        let body = retain_body("echo", serde_json::json!(["kubeclaw.on_attachment"]), serde_json::json!({"kubeclaw.on_attachment": {"retain": bad.clone()}}));
        assert_eq!(client.put(&url).bearer_auth(&token).json(&body).send().await.unwrap().status(), 400, "{bad}");
    }
}

#[tokio::test]
async fn a_put_that_turns_retain_on_logs_the_widening_once() {
    let log = shared_log_buf();
    let (_pool, _g, addr, client, token) = retain_env().await;
    let put = |retain: bool, spelling: &'static str| {
        let body = retain_body("rtw", serde_json::json!([spelling]), serde_json::json!({spelling: {"retain": retain}}));
        client.put(format!("http://{addr}/admin/registry/capabilities/rtw")).bearer_auth(&token).json(&body).send()
    };
    let count = |log: &std::sync::Arc<std::sync::Mutex<Vec<u8>>>| {
        String::from_utf8_lossy(&log.lock().unwrap())
            .lines()
            .filter(|l| l.contains("admin registry hook retain widened") && l.contains("name=rtw"))
            .count()
    };
    assert_eq!(put(true, "kubeclaw.on_attachment").await.unwrap().status(), 201);
    assert_eq!(count(&log), 1, "positive control: newly on is logged");
    assert_eq!(put(true, "kubeclaw.on_attachment").await.unwrap().status(), 200);
    assert_eq!(count(&log), 1, "an unchanged re-PUT is not an event");
    assert_eq!(put(true, "kubeclaw/on_attachment").await.unwrap().status(), 200);
    assert_eq!(count(&log), 1, "a respelling is not an event");
    assert_eq!(put(false, "kubeclaw.on_attachment").await.unwrap().status(), 200);
    assert_eq!(count(&log), 1, "narrowing is not an event");
    assert_eq!(put(true, "kubeclaw.on_attachment").await.unwrap().status(), 200);
    assert_eq!(count(&log), 2, "turning it on again is");
}

/// Tool approval (spec 3.1/3.2): the flag and the list round-trip through PUT/GET, GET is explicit when absent, and a
/// reserved hook name in `approval_tools` is a 400.
#[tokio::test]
async fn approval_fields_round_trip_default_explicitly_and_refuse_hook_names() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:tools").await;
    grant(&pool, &admin, "admin", "admin:capabilities").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let put = |path: String, body: serde_json::Value| {
        let (client, token) = (client.clone(), token.clone());
        async move {
            client
                .put(format!("http://{addr}/admin/registry/{path}"))
                .bearer_auth(&token)
                .json(&body)
                .send()
                .await
                .unwrap()
                .status()
        }
    };
    let get = |path: String| {
        let (client, token) = (client.clone(), token.clone());
        async move {
            client
                .get(format!("http://{addr}/admin/registry/{path}"))
                .bearer_auth(&token)
                .send()
                .await
                .unwrap()
                .json::<serde_json::Value>()
                .await
                .unwrap()
        }
    };

    let mut gated = tool_json("gated", &[]);
    gated["requires_approval"] = serde_json::json!(true);
    assert_eq!(put("tools/gated".into(), gated).await, 201);
    assert_eq!(get("tools/gated".into()).await["requires_approval"], true);
    assert_eq!(
        put("tools/plain".into(), tool_json("plain", &[])).await,
        201
    );
    assert_eq!(get("tools/plain".into()).await["requires_approval"], false);

    let cap = |approval: Option<serde_json::Value>| {
        let mut c = serde_json::json!({
            "name": "echo", "image": format!("ghcr.io/kubeclaw/echo@sha256:{REAL_DIGEST}"),
            "endpoint": "http://capability-echo:8080/mcp", "credentials": [], "hooks": []
        });
        if let Some(a) = approval {
            c["approval_tools"] = a;
        }
        c
    };
    assert_eq!(
        put(
            "capabilities/echo".into(),
            cap(Some(serde_json::json!(["kubeclaw/on_turn_pre"])))
        )
        .await,
        400
    );
    assert_eq!(put("capabilities/echo".into(), cap(None)).await, 201);
    assert_eq!(
        get("capabilities/echo".into()).await["approval_tools"],
        serde_json::json!([])
    );
    assert_eq!(
        put(
            "capabilities/echo".into(),
            cap(Some(serde_json::json!(["send", "*"])))
        )
        .await,
        200
    );
    assert_eq!(
        get("capabilities/echo".into()).await["approval_tools"],
        serde_json::json!(["send", "*"])
    );
}

// ---------- mandatory (scope all) guard hooks: docs/specs/2026-10-30-v2-mandatory-hook-coverage.md 4.1-4.3 ----------

/// Two operators: `capsadmin` holds only `admin:capabilities`, `rolesadmin` holds `admin:capabilities` AND `admin:roles`.
async fn two_admins() -> (PgPool, kubeclaw_test_support::Guard, std::net::SocketAddr, reqwest::Client, String, String) {
    let (pool, g) = test_pool().await;
    let caps = seed_local_user(&pool, "capsadmin", "capsadmin password 1").await;
    grant(&pool, &caps, "admin", "admin:capabilities").await;
    let both = seed_local_user(&pool, "rolesadmin", "rolesadmin password 1").await;
    grant(&pool, &both, "admin", "admin:capabilities").await;
    grant(&pool, &both, "admin", "admin:roles").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let caps_token = login(&client, addr, "capsadmin", "capsadmin password 1").await;
    let both_token = login(&client, addr, "rolesadmin", "rolesadmin password 1").await;
    (pool, g, addr, client, caps_token, both_token)
}

/// A reply-guard manifest; `scope` is the value of `hook_config.<hook>.scope` (None = member absent).
fn reply_guard(name: &str, scope: Option<&str>) -> serde_json::Value {
    let mut m = capability_json(name, &[]);
    m["endpoint"] = serde_json::json!("https://tc.caps.svc.cluster.local:8443/mcp");
    m["hooks"] = serde_json::json!(["kubeclaw.on_turn_reply"]);
    let mut entry = serde_json::json!({"on_error": "closed"});
    if let Some(s) = scope {
        entry["scope"] = serde_json::json!(s);
    }
    m["hook_config"] = serde_json::json!({"kubeclaw.on_turn_reply": entry});
    m
}

async fn put_cap(c: &reqwest::Client, addr: std::net::SocketAddr, token: &str, name: &str, body: &serde_json::Value) -> reqwest::Response {
    c.put(format!("http://{addr}/admin/registry/capabilities/{name}")).bearer_auth(token).json(body).send().await.unwrap()
}

async fn stored(c: &reqwest::Client, addr: std::net::SocketAddr, token: &str, name: &str) -> reqwest::Response {
    c.get(format!("http://{addr}/admin/registry/capabilities/{name}")).bearer_auth(token).send().await.unwrap()
}

const ROLES_REFUSAL: &str = "changing a capability with a mandatory (scope all) guard hook requires the `admin admin:roles` permission";

/// Spec 2026-11-29-v2-central-admin-authz A8.2: a second in-handler authorize call (the mandatory-scope role check) is a second,
/// separate audit row after the middleware's own one for the route's grant.
#[tokio::test]
async fn the_mandatory_scope_check_writes_a_second_audit_row_after_the_middleware_grant() {
    let (pool, _g, addr, c, caps, _both) = two_admins().await;
    let r = put_cap(&c, addr, &caps, "rgrows", &reply_guard("rgrows", Some("all"))).await;
    assert_eq!(r.status(), 403);
    assert_eq!(r.json::<serde_json::Value>().await.unwrap()["code"], "escalation_refused");
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        r#"SELECT resource, verb, verdict FROM authz_audit
           WHERE principal = (SELECT id FROM "user" WHERE username = 'capsadmin') AND resource LIKE 'admin:%' ORDER BY id"#,
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![
            ("admin:capabilities".to_string(), "admin".to_string(), "allow".to_string()),
            ("admin:roles".to_string(), "admin".to_string(), "deny".to_string()),
        ]
    );
}

#[tokio::test]
async fn put_all_scope_without_admin_roles_is_403_escalation_refused() {
    let log = shared_log_buf();
    let (_pool, _g, addr, c, caps, _both) = two_admins().await;
    let r = put_cap(&c, addr, &caps, "rgref", &reply_guard("rgref", Some("all"))).await;
    assert_eq!(r.status(), 403);
    let body = r.json::<serde_json::Value>().await.unwrap();
    assert_eq!(body["code"], "escalation_refused", "{body}");
    assert_eq!(body["message"], ROLES_REFUSAL);
    assert_eq!(body["required_permission"], "admin:roles");
    assert_eq!(stored(&c, addr, &caps, "rgref").await.status(), 404, "nothing was stored");
    let refusals = |log: &std::sync::Arc<std::sync::Mutex<Vec<u8>>>| {
        String::from_utf8_lossy(&log.lock().unwrap())
            .lines()
            .filter(|l| l.contains("admin escalation guard refused") && l.contains("set_mandatory_scope") && l.contains("rgref") && l.contains("admin admin:roles"))
            .count()
    };
    assert_eq!(refusals(&log), 1, "the refusal is logged with the action and the missing grant");
    // positive control: the same admin registers the same guard with scope granted (and with the member absent)
    assert_eq!(put_cap(&c, addr, &caps, "rgref", &reply_guard("rgref", Some("granted"))).await.status(), 201);
    assert_eq!(put_cap(&c, addr, &caps, "rgref2", &reply_guard("rgref2", None)).await.status(), 201);
}

#[tokio::test]
async fn put_all_scope_with_admin_roles_succeeds_warns_and_logs_once() {
    let log = shared_log_buf();
    let (_pool, _g, addr, c, _caps, both) = two_admins().await;
    let want = serde_json::json!([
        "hook kubeclaw.on_turn_reply is mandatory for all principals, including anonymous and unverified-channel senders",
        "mandatory on_turn_reply without include_rich: attachments and links in replies bypass this mandatory review"
    ]);
    let r = put_cap(&c, addr, &both, "rglog", &reply_guard("rglog", Some("all"))).await;
    assert_eq!(r.status(), 201);
    let body = r.json::<serde_json::Value>().await.unwrap();
    assert_eq!(body["warnings"], want);
    assert_eq!(body["hook_config"]["kubeclaw.on_turn_reply"]["scope"], "all", "the PUT response shows scope");
    let got = stored(&c, addr, &both, "rglog").await.json::<serde_json::Value>().await.unwrap();
    assert_eq!(got["hook_config"]["kubeclaw.on_turn_reply"]["scope"], "all", "GET shows scope");
    let set = |l: &str| l.contains("admin registry hook scope all set") && l.contains("name=rglog") && l.contains("kubeclaw.on_turn_reply");
    let count = |log: &std::sync::Arc<std::sync::Mutex<Vec<u8>>>| String::from_utf8_lossy(&log.lock().unwrap()).lines().filter(|l| set(l)).count();
    assert_eq!(count(&log), 1, "positive control: the first PUT logs the event");
    // an identical re-put keeps the warnings (a standing condition) but is not a new event
    let r = put_cap(&c, addr, &both, "rglog", &reply_guard("rglog", Some("all"))).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<serde_json::Value>().await.unwrap()["warnings"], want);
    assert_eq!(count(&log), 1);
    // identity_claims and uses add their lines
    let mut m = reply_guard("rglog", Some("all"));
    m["identity_claims"] = serde_json::json!({"username": true});
    m["uses"] = serde_json::json!({"llm": true});
    let w = put_cap(&c, addr, &both, "rglog", &m).await.json::<serde_json::Value>().await.unwrap()["warnings"].clone();
    assert_eq!(w.as_array().unwrap().len(), 4, "{w}");
    assert_eq!(w[1], "identity_claims disclose the declared username/email/groups of all principals on verified channels to capability rglog (hook kubeclaw.on_turn_reply has scope all)");
    assert_eq!(w[2], "hook kubeclaw.on_turn_reply is mandatory and capability rglog declares uses: its own gateway calls run as svc:rglog, which must exist and be active or the guard fails per its on_error");
    assert_eq!(w[3], "mandatory on_turn_reply without include_rich: attachments and links in replies bypass this mandatory review");
}

#[tokio::test]
async fn replacing_a_capability_that_has_an_all_hook_needs_admin_roles_for_any_field() {
    let (_pool, _g, addr, c, caps, both) = two_admins().await;
    assert_eq!(put_cap(&c, addr, &both, "rg", &reply_guard("rg", Some("all"))).await.status(), 201);
    let original = stored(&c, addr, &both, "rg").await.json::<serde_json::Value>().await.unwrap();
    type Tweak = fn(&mut serde_json::Value);
    let tweaks: [(&str, Tweak); 7] = [
        ("image", |m| m["image"] = serde_json::json!(format!("ghcr.io/kubeclaw/other@sha256:{REAL_DIGEST}"))),
        ("endpoint", |m| m["endpoint"] = serde_json::json!("https://other.caps.svc.cluster.local:8443/mcp")),
        ("include_text", |m| m["hook_config"]["kubeclaw.on_turn_reply"]["include_text"] = serde_json::json!(true)),
        ("hooks", |m| m["hooks"] = serde_json::json!(["kubeclaw.on_turn_reply", "kubeclaw.on_turn_pre"])),
        ("on_error", |m| m["hook_config"]["kubeclaw.on_turn_reply"]["on_error"] = serde_json::json!("open")),
        ("identity_claims", |m| m["identity_claims"] = serde_json::json!({"username": true})),
        ("uses", |m| m["uses"] = serde_json::json!({"llm": true})),
    ];
    for (field, tweak) in tweaks {
        let mut m = reply_guard("rg", Some("all"));
        tweak(&mut m);
        let r = put_cap(&c, addr, &caps, "rg", &m).await;
        assert_eq!(r.status(), 403, "{field}: a capabilities-only admin may not replace a capability holding an all hook");
        assert_eq!(r.json::<serde_json::Value>().await.unwrap()["code"], "escalation_refused", "{field}");
        let now = stored(&c, addr, &both, "rg").await.json::<serde_json::Value>().await.unwrap();
        assert_eq!(now["image"], original["image"], "{field}: nothing was stored");
        assert_eq!(now["hooks"], original["hooks"], "{field}");
        // positive control per field: the roles admin makes the same change
        assert_eq!(put_cap(&c, addr, &both, "rg", &m).await.status(), 200, "{field}");
        assert_eq!(put_cap(&c, addr, &both, "rg", &reply_guard("rg", Some("all"))).await.status(), 200, "{field}: reset");
    }
}

#[tokio::test]
async fn changing_all_to_granted_and_dropping_the_hook_need_admin_roles() {
    let (_pool, _g, addr, c, caps, both) = two_admins().await;
    assert_eq!(put_cap(&c, addr, &both, "rg", &reply_guard("rg", Some("all"))).await.status(), 201);
    let mut dropped = capability_json("rg", &[]);
    dropped["endpoint"] = serde_json::json!("https://tc.caps.svc.cluster.local:8443/mcp");
    for (label, m) in [("all -> granted", reply_guard("rg", Some("granted"))), ("hook dropped", dropped), ("scope member removed", reply_guard("rg", None))] {
        let r = put_cap(&c, addr, &caps, "rg", &m).await;
        assert_eq!(r.status(), 403, "{label}");
    }
    assert_eq!(
        stored(&c, addr, &both, "rg").await.json::<serde_json::Value>().await.unwrap()["hook_config"]["kubeclaw.on_turn_reply"]["scope"],
        "all",
        "still mandatory after every refused attempt"
    );
    assert_eq!(put_cap(&c, addr, &both, "rg", &reply_guard("rg", Some("granted"))).await.status(), 200, "the roles admin may narrow it");
    // positive control: once it is no longer mandatory, the capabilities-only admin is enough again
    assert_eq!(put_cap(&c, addr, &caps, "rg", &reply_guard("rg", None)).await.status(), 200);
}

#[tokio::test]
async fn a_slash_declared_all_hook_keyed_by_the_dotted_name_needs_admin_roles_and_an_undeclared_one_does_not() {
    let (_pool, _g, addr, c, caps, both) = two_admins().await;
    // declared with the slash spelling, configured with the dotted key: still effective all
    let mut slash = reply_guard("sg", Some("all"));
    slash["hooks"] = serde_json::json!(["kubeclaw/on_turn_reply"]);
    assert_eq!(put_cap(&c, addr, &caps, "sg", &slash).await.status(), 403);
    assert_eq!(put_cap(&c, addr, &both, "sg", &slash).await.status(), 201);
    // an all entry for a hook the manifest does not declare is refused as malformed (400), never a 403 and never stored
    let mut undeclared = reply_guard("ug", Some("all"));
    undeclared["hooks"] = serde_json::json!([]);
    let r = put_cap(&c, addr, &caps, "ug", &undeclared).await;
    assert_eq!(r.status(), 400);
    assert!(r.json::<serde_json::Value>().await.unwrap()["message"].as_str().unwrap().contains("which `hooks` does not declare"));
    // a non-guard hook with scope is a 400 for both admins
    let mut ng = capability_json("ng", &[]);
    ng["hooks"] = serde_json::json!(["kubeclaw.on_attachment"]);
    ng["hook_config"] = serde_json::json!({"kubeclaw.on_attachment": {"scope": "all"}});
    for tok in [&caps, &both] {
        let r = put_cap(&c, addr, tok, "ng", &ng).await;
        assert_eq!(r.status(), 400);
        assert!(r.json::<serde_json::Value>().await.unwrap()["message"].as_str().unwrap().contains("hook_config scope is only allowed on"));
    }
}

#[tokio::test]
async fn a_malformed_all_put_is_a_400_for_an_admin_without_roles_not_a_403() {
    let (_pool, _g, addr, c, caps, _both) = two_admins().await;
    // scope all + user_credentials -> mandatory_guard_user_credentials, field user_credentials, for the capabilities-only admin
    let mut m = reply_guard("uc", Some("all"));
    m["user_credentials"] = serde_json::json!(["gh"]);
    let r = put_cap(&c, addr, &caps, "uc", &m).await;
    assert_eq!(r.status(), 400);
    let body = r.json::<serde_json::Value>().await.unwrap();
    assert_eq!(body["code"], "mandatory_guard_user_credentials", "{body}");
    assert_eq!(body["field"], "user_credentials");
    assert_eq!(body["message"], "capability uc declares user_credentials and a mandatory (scope all) guard hook; a mandatory guard never receives user credentials");
    // the URL name != manifest name check also comes first
    let r = put_cap(&c, addr, &caps, "other-name", &reply_guard("rg", Some("all"))).await;
    assert_eq!(r.status(), 400);
    // positive controls: user_credentials with scope granted is fine, and the well-formed all PUT is the 403 of the first test
    let mut ok = reply_guard("uc", Some("granted"));
    ok["user_credentials"] = serde_json::json!(["gh"]);
    assert_eq!(put_cap(&c, addr, &caps, "uc", &ok).await.status(), 201);
    assert_eq!(put_cap(&c, addr, &caps, "rg", &reply_guard("rg", Some("all"))).await.status(), 403);
}

#[tokio::test]
async fn deleting_a_capability_with_an_all_hook_needs_admin_roles_and_a_refused_delete_does_not_retire_the_service_principal() {
    let (pool, _g, addr, c, caps, both) = two_admins().await;
    assert_eq!(put_cap(&c, addr, &both, "rg", &reply_guard("rg", Some("all"))).await.status(), 201);
    sqlx::query(r#"INSERT INTO "user" (username, kind, status) VALUES ('svc:rg', 'service', 'active')"#).execute(&pool).await.unwrap();
    let svc = || sqlx::query_as::<_, (String, i32)>(r#"SELECT status, token_epoch FROM "user" WHERE username = 'svc:rg'"#).fetch_one(&pool);
    let url = format!("http://{addr}/admin/registry/capabilities/rg");
    let r = c.delete(&url).bearer_auth(&caps).send().await.unwrap();
    assert_eq!(r.status(), 403);
    assert_eq!(r.json::<serde_json::Value>().await.unwrap()["code"], "escalation_refused");
    assert_eq!(svc().await.unwrap(), ("active".to_string(), 0), "a refused delete must not retire the principal");
    assert_eq!(stored(&c, addr, &both, "rg").await.status(), 200, "and must not delete the manifest");
    // a capability WITHOUT an all hook is still deletable by the capabilities-only admin (retiring its principal)
    assert_eq!(put_cap(&c, addr, &both, "plain", &reply_guard("plain", Some("granted"))).await.status(), 201);
    assert_eq!(c.delete(format!("http://{addr}/admin/registry/capabilities/plain")).bearer_auth(&caps).send().await.unwrap().status(), 204);
    // the roles admin deletes the mandatory one, and the principal is retired
    assert_eq!(c.delete(&url).bearer_auth(&both).send().await.unwrap().status(), 204);
    assert_eq!(svc().await.unwrap(), ("disabled".to_string(), 1), "retired by the allowed delete");
}

#[tokio::test]
async fn an_existing_all_hook_stays_in_force_after_the_setter_loses_admin_roles() {
    let (pool, _g, addr, c, _caps, both) = two_admins().await;
    assert_eq!(put_cap(&c, addr, &both, "rg", &reply_guard("rg", Some("all"))).await.status(), 201);
    sqlx::query("DELETE FROM role_permission WHERE resource = 'admin:roles'").execute(&pool).await.unwrap();
    let got = stored(&c, addr, &both, "rg").await.json::<serde_json::Value>().await.unwrap();
    assert_eq!(got["hook_config"]["kubeclaw.on_turn_reply"]["scope"], "all", "nothing re-evaluates past writes");
    // and removing it now needs the grant the setter no longer has
    assert_eq!(put_cap(&c, addr, &both, "rg", &reply_guard("rg", Some("granted"))).await.status(), 403);
}

/// docs/specs/2026-11-26-v2-exec-templates.md E15: `PUT` validates `exec` with field-specific 400s and GET returns it.
#[tokio::test]
async fn putting_an_exec_tool_validates_the_template_and_get_returns_it() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:tools").await;
    let addr = spawn_admin_server(pool.clone(), catalog_with(&[])).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let exec_tool = |exec: serde_json::Value| {
        let mut t = tool_json("exec_tool", &[]);
        t["args_json_schema"] = serde_json::json!({
            "type": "object", "required": ["q"],
            "properties": {"q": {"type": "string"}, "flag": {"type": "boolean"}, "n": {"type": "integer"}}
        });
        t["exec"] = exec;
        t
    };
    let put = |body: serde_json::Value| {
        let client = client.clone();
        let token = token.clone();
        async move {
            let r = client
                .put(format!("http://{addr}/admin/registry/tools/exec_tool"))
                .bearer_auth(&token)
                .json(&body)
                .send()
                .await
                .unwrap();
            (r.status().as_u16(), r.text().await.unwrap())
        }
    };

    let good = serde_json::json!({"argv": ["/bin/echo", "{q}", {"if": "flag", "then": ["-v"]}], "timeout_seconds": 20});
    let (status, text) = put(exec_tool(good.clone())).await;
    assert_eq!(status, 201, "{text}");
    let get = client
        .get(format!("http://{addr}/admin/registry/tools/exec_tool"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    let fetched: serde_json::Value = get.json().await.unwrap();
    assert_eq!(fetched["exec"], good, "GET returns exec exactly as submitted");

    // a wrapper tool has no `exec` key
    let (status, _) = put(tool_json("exec_tool", &[])).await;
    assert_eq!(status, 200);
    let fetched: serde_json::Value = client
        .get(format!("http://{addr}/admin/registry/tools/exec_tool"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(fetched.get("exec").is_none(), "{fetched}");

    for (exec, want) in [
        (serde_json::json!({"argv": []}), "exec.argv"),
        (serde_json::json!({"argv": ["echo"]}), "absolute path"),
        (serde_json::json!({"argv": ["/bin/echo", "--q={q}"]}), "exec.argv[1]"),
        (serde_json::json!({"argv": ["/bin/echo", "{missing}"]}), "not a property"),
        (serde_json::json!({"argv": ["/bin/echo", "{workspace}"]}), "needs_workspace"),
        (serde_json::json!({"argv": ["/bin/echo"], "timeout_seconds": 30}), "exec.timeout_seconds"),
        (serde_json::json!({"argv": ["/bin/echo"], "paths": {"q": "workspace"}}), "exec.paths requires needs_workspace"),
        (serde_json::json!({"argv": ["/bin/echo"], "allow_dash": ["n"]}), "allow_dash"),
        (serde_json::json!({"argv": ["/bin/echo"], "extra": 1}), "exec"),
    ] {
        let (status, text) = put(exec_tool(exec.clone())).await;
        assert_eq!(status, 400, "{exec}: {text}");
        assert!(text.contains(want), "{exec}: {text:?} should mention {want:?}");
    }

    // a background tool's deadline is the background lifetime, not timeout_seconds
    let mut bg = exec_tool(serde_json::json!({"argv": ["/bin/echo"], "timeout_seconds": 100}));
    bg["background"] = serde_json::json!({"deadline_seconds": 600});
    let (status, text) = put(bg).await;
    assert_eq!(status, 200, "{text}");
}

// ---------- scope own_runs: no admin:roles on the way in, but replacing or deleting an `all` or unreadable guard still needs it ----------

/// A tool-call guard manifest; `scope` is the value of `hook_config.kubeclaw.on_tool_call.scope` (None = no hook declared).
fn tool_call_guard(name: &str, scope: Option<&str>) -> serde_json::Value {
    let mut m = capability_json(name, &[]);
    m["endpoint"] = serde_json::json!("https://tc.caps.svc.cluster.local:8443/mcp");
    if let Some(s) = scope {
        m["hooks"] = serde_json::json!(["kubeclaw.on_tool_call"]);
        m["hook_config"] = serde_json::json!({"kubeclaw.on_tool_call": {"on_error": "closed", "scope": s}});
    }
    m
}

/// Seeds `name` with the given stored scope, written directly so that a value the PUT refuses can be stored too.
async fn seed_stored_scope(pool: &PgPool, c: &reqwest::Client, addr: std::net::SocketAddr, roles_token: &str, name: &str, scope: serde_json::Value) {
    let r = put_cap(c, addr, roles_token, name, &tool_call_guard(name, Some("granted"))).await;
    assert_eq!(r.status(), 201, "seeding {name}");
    sqlx::query("UPDATE capability_manifest SET hook_config = $2 WHERE name = $1")
        .bind(name)
        .bind(serde_json::json!({"kubeclaw.on_tool_call": {"on_error": "closed", "scope": scope}}))
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn registry_put_roles_table() {
    use serde_json::json;
    let (pool, _g, addr, c, caps, both) = two_admins().await;
    // (old stored scope: None = not registered yet / no hook, new scope, needs admin:roles)
    let rows: [(Option<serde_json::Value>, Option<&str>, bool); 9] = [
        (None, Some("own_runs"), false),
        (Some(json!("granted")), Some("own_runs"), false),
        (Some(json!("own_runs")), Some("own_runs"), false),
        (Some(json!("own_runs")), None, false),
        (Some(json!("all")), Some("own_runs"), true),
        (Some(json!("all")), Some("granted"), true),
        (Some(json!("own_runs")), Some("all"), true),
        (Some(json!("alll")), Some("own_runs"), true),
        (Some(json!(7)), Some("granted"), true),
    ];
    for (i, (old, new, needs_roles)) in rows.iter().enumerate() {
        let name = format!("rt{i}");
        if let Some(old) = old {
            seed_stored_scope(&pool, &c, addr, &both, &name, old.clone()).await;
        }
        let body = tool_call_guard(&name, *new);
        if *needs_roles {
            let r = put_cap(&c, addr, &caps, &name, &body).await;
            assert_eq!(r.status(), 403, "row {i}: {old:?} -> {new:?} without admin:roles");
            assert_eq!(r.json::<serde_json::Value>().await.unwrap()["code"], "escalation_refused", "row {i}");
            assert_eq!(put_cap(&c, addr, &both, &name, &body).await.status(), 200, "row {i} with admin:roles");
        } else {
            let want = if old.is_some() { 200 } else { 201 };
            assert_eq!(put_cap(&c, addr, &caps, &name, &body).await.status(), want, "row {i}: {old:?} -> {new:?} needs only admin:capabilities");
        }
    }
    // delete: an `all` or unreadable guard needs admin:roles; an own_runs one does not
    for (name, scope, needs_roles) in [("dall", json!("all"), true), ("dunk", json!("nope"), true), ("down", json!("own_runs"), false)] {
        seed_stored_scope(&pool, &c, addr, &both, name, scope).await;
        let del = |t: &str| c.delete(format!("http://{addr}/admin/registry/capabilities/{name}")).bearer_auth(t.to_string()).send();
        if needs_roles {
            assert_eq!(del(&caps).await.unwrap().status(), 403, "delete {name} without admin:roles");
            assert_eq!(del(&both).await.unwrap().status(), 204, "delete {name} with admin:roles");
        } else {
            assert_eq!(del(&caps).await.unwrap().status(), 204, "delete {name}");
        }
    }
}

#[tokio::test]
async fn own_runs_on_the_wrong_hook_is_400_with_the_fixed_text() {
    let (_pool, _g, addr, c, caps, _both) = two_admins().await;
    let mut m = reply_guard("orwrong", Some("own_runs"));
    let r = put_cap(&c, addr, &caps, "orwrong", &m).await;
    assert_eq!(r.status(), 400);
    let body = r.json::<serde_json::Value>().await.unwrap();
    assert_eq!(
        body["message"],
        "hook_config scope own_runs is only allowed on kubeclaw.on_tool_call and kubeclaw.on_tool_result, not kubeclaw.on_turn_reply",
        "{body}"
    );
    // control: the same manifest with a permitted hook
    m = tool_call_guard("orwrong", Some("own_runs"));
    assert_eq!(put_cap(&c, addr, &caps, "orwrong", &m).await.status(), 201);
}

#[tokio::test]
async fn a_get_shows_own_runs_as_stored() {
    let (_pool, _g, addr, c, caps, _both) = two_admins().await;
    assert_eq!(put_cap(&c, addr, &caps, "orget", &tool_call_guard("orget", Some("own_runs"))).await.status(), 201);
    let got = stored(&c, addr, &caps, "orget").await.json::<serde_json::Value>().await.unwrap();
    assert_eq!(got["hook_config"]["kubeclaw.on_tool_call"]["scope"], "own_runs", "{got}");
}
