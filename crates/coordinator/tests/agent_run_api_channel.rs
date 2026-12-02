//! The system channel of the external agent-run API (docs/specs/2026-12-02-v2-agent-run-api.md 6): the startup ensure and the reservation of
//! the channel type `api` and the instance `kubeclaw-api` in the admin routes. The reservation holds whether or not the API is enabled
//! (these tests never set `KUBECLAW_AGENT_RUN_API`). Every refusal has a twin that differs only in the property under test.

mod common;
#[path = "common/server_world.rs"]
mod server_world;

use common::admin_http::{admin_with, Admin};
use kubeclaw_broker::Catalog;
use kubeclaw_coordinator::gateway::token_review::FakeTokenReviewer;
use kubeclaw_store::registry::{self, ensure_api_channel, API_CHANNEL_INSTANCE, API_CHANNEL_TYPE};
use serde_json::{json, Value};
use server_world::{config, wiring};

const GRANTS: [(&str, &str); 3] = [
    ("admin", "admin:channels"),
    ("admin", "admin:channel_instances"),
    ("admin", "admin:channel_tokens"),
];

async fn admin() -> Admin {
    let a = admin_with(&GRANTS).await;
    ensure_api_channel(&a.pool).await.unwrap();
    a
}

async fn call(a: &Admin, method: reqwest::Method, path: &str, body: Option<Value>) -> (u16, Value) {
    let mut r = a
        .client
        .request(method, format!("http://{}{path}", a.addr))
        .bearer_auth(&a.token);
    if let Some(b) = body {
        r = r.json(&b);
    }
    let resp = r.send().await.unwrap();
    (
        resp.status().as_u16(),
        resp.json().await.unwrap_or(Value::Null),
    )
}

fn reserved(status: u16, body: &Value) -> bool {
    status == 409 && body["code"] == "reserved_channel"
}

fn manifest(ty: &str) -> Value {
    json!({"type": ty, "credential_mode": "local", "verification": "none", "allowed_entries": []})
}

fn instance(id: &str, ty: &str) -> Value {
    json!({"id": id, "type": ty, "config": {}})
}

// ------------------------------------------------------------------------------------------------ the manifest

#[tokio::test]
async fn the_api_channel_manifest_cannot_be_replaced_or_deleted() {
    let a = admin().await;
    let (s, b) = call(
        &a,
        reqwest::Method::PUT,
        "/admin/registry/channels/api",
        Some(manifest("api")),
    )
    .await;
    assert!(reserved(s, &b), "PUT: {s} {b}");
    let (s, b) = call(
        &a,
        reqwest::Method::DELETE,
        "/admin/registry/channels/api",
        None,
    )
    .await;
    assert!(reserved(s, &b), "DELETE: {s} {b}");
    // The stored manifest is untouched.
    let stored = registry::get_channel(&a.pool, API_CHANNEL_TYPE)
        .await
        .unwrap()
        .expect("still there");
    assert_eq!(stored.type_, "api");
    // Twin: another local channel type is an ordinary write.
    let (s, b) = call(
        &a,
        reqwest::Method::PUT,
        "/admin/registry/channels/localchan",
        Some(manifest("localchan")),
    )
    .await;
    assert!(s == 201 || s == 200, "{s} {b}");
    let (s, b) = call(
        &a,
        reqwest::Method::DELETE,
        "/admin/registry/channels/localchan",
        None,
    )
    .await;
    assert_eq!(s, 204, "{b}");
}

// ------------------------------------------------------------------------------------------------ the instance

#[tokio::test]
async fn only_an_edit_of_the_existing_system_instance_is_allowed() {
    let a = admin().await;
    // Another instance of type `api` is refused.
    let (s, b) = call(
        &a,
        reqwest::Method::PUT,
        "/admin/channel-instances/kubeclaw-api-2",
        Some(instance("kubeclaw-api-2", "api")),
    )
    .await;
    assert!(reserved(s, &b), "{s} {b}");
    // `kubeclaw-api` with another type, while it exists, is the generic type-change 409 (not the reservation).
    sqlx::query("INSERT INTO channel_manifest (type, credential_mode, verification, allowed_entries) VALUES ('localchan', 'local', 'none', '{}')").execute(&a.pool).await.unwrap();
    let (s, b) = call(
        &a,
        reqwest::Method::PUT,
        "/admin/channel-instances/kubeclaw-api",
        Some(instance("kubeclaw-api", "localchan")),
    )
    .await;
    assert_eq!(s, 409, "{b}");
    assert_ne!(b["code"], "reserved_channel", "{b}");
    // Twin: an instance of another type under another id is an ordinary create.
    let (s, b) = call(
        &a,
        reqwest::Method::PUT,
        "/admin/channel-instances/other",
        Some(instance("other", "localchan")),
    )
    .await;
    assert!(s == 201 || s == 200, "{s} {b}");

    // An edit of the existing instance with type `api`: `ceiling_role` and `conversation_retention_days` are accepted and persist.
    sqlx::query("INSERT INTO role (name) VALUES ('api-ceiling')")
        .execute(&a.pool)
        .await
        .unwrap();
    let body = json!({"id": "kubeclaw-api", "type": "api", "config": {}, "ceiling_role": "api-ceiling", "conversation_retention_days": 30});
    let (s, b) = call(
        &a,
        reqwest::Method::PUT,
        "/admin/channel-instances/kubeclaw-api",
        Some(body),
    )
    .await;
    assert_eq!(s, 200, "{b}");
    let stored = registry::get_channel_instance(&a.pool, API_CHANNEL_INSTANCE)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (stored.type_.as_str(), stored.ceiling_role.as_deref()),
        ("api", Some("api-ceiling"))
    );
    let days: Option<i32> = sqlx::query_scalar(
        "SELECT conversation_retention_days FROM channel_instance WHERE id = 'kubeclaw-api'",
    )
    .fetch_one(&a.pool)
    .await
    .unwrap();
    assert_eq!(days, Some(30));

    // A second ensure (the next coordinator start) overwrites nothing.
    let outcome = ensure_api_channel(&a.pool).await.unwrap();
    assert!(
        (outcome.manifest_created, outcome.instance_created) == (false, false),
        "{outcome:?}"
    );
    let stored = registry::get_channel_instance(&a.pool, API_CHANNEL_INSTANCE)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stored.ceiling_role.as_deref(),
        Some("api-ceiling"),
        "the operator's edit survives a restart"
    );
}

#[tokio::test]
async fn the_system_instance_cannot_be_created_by_hand_and_can_be_deleted() {
    let a = admin().await;
    // Deleting it is allowed (it cascades its conversations and runs); until the next start it is absent.
    let (s, b) = call(
        &a,
        reqwest::Method::DELETE,
        "/admin/channel-instances/kubeclaw-api",
        None,
    )
    .await;
    assert_eq!(s, 204, "{b}");
    // Re-creating it mid-process is refused: by `type: api` and by another type alike.
    let (s, b) = call(
        &a,
        reqwest::Method::PUT,
        "/admin/channel-instances/kubeclaw-api",
        Some(instance("kubeclaw-api", "api")),
    )
    .await;
    assert!(reserved(s, &b), "type api: {s} {b}");
    sqlx::query("INSERT INTO channel_manifest (type, credential_mode, verification, allowed_entries) VALUES ('localchan', 'local', 'none', '{}')").execute(&a.pool).await.unwrap();
    let (s, b) = call(
        &a,
        reqwest::Method::PUT,
        "/admin/channel-instances/kubeclaw-api",
        Some(instance("kubeclaw-api", "localchan")),
    )
    .await;
    assert!(reserved(s, &b), "another type: {s} {b}");
    assert!(
        registry::get_channel_instance(&a.pool, API_CHANNEL_INSTANCE)
            .await
            .unwrap()
            .is_none()
    );
    // The next coordinator start's ensure creates it again.
    let outcome = ensure_api_channel(&a.pool).await.unwrap();
    assert!(
        !outcome.manifest_created && outcome.instance_created,
        "{outcome:?}"
    );
}

// ------------------------------------------------------------------------------------------------ credentials and tokens

#[tokio::test]
async fn no_credential_or_channel_token_can_be_issued_for_the_system_channel() {
    let a = admin().await;
    let (s, b) = call(
        &a,
        reqwest::Method::POST,
        "/admin/channel-instances/kubeclaw-api/credential",
        None,
    )
    .await;
    assert!(reserved(s, &b), "rotate: {s} {b}");
    let mint = |channel_type: &str, workload: &str| json!({"channel_type": channel_type, "workload": workload, "principal": "ops", "entries": ["x"]});
    let (s, b) = call(
        &a,
        reqwest::Method::POST,
        "/admin/channel-tokens",
        Some(mint("api", "kubeclaw-api")),
    )
    .await;
    assert!(reserved(s, &b), "type api: {s} {b}");
    // Either field alone is enough.
    sqlx::query("INSERT INTO channel_manifest (type, credential_mode, verification, allowed_entries) VALUES ('localchan', 'local', 'none', '{x}')").execute(&a.pool).await.unwrap();
    sqlx::query("INSERT INTO channel_instance (id, type, config) VALUES ('other', 'localchan', '{}'::jsonb)").execute(&a.pool).await.unwrap();
    let (s, b) = call(
        &a,
        reqwest::Method::POST,
        "/admin/channel-tokens",
        Some(mint("api", "other")),
    )
    .await;
    assert!(reserved(s, &b), "channel_type api alone: {s} {b}");
    let (s, b) = call(
        &a,
        reqwest::Method::POST,
        "/admin/channel-tokens",
        Some(mint("localchan", "kubeclaw-api")),
    )
    .await;
    assert!(reserved(s, &b), "workload kubeclaw-api alone: {s} {b}");
    // Twins: the same routes for an ordinary instance are not the reservation (the rotation succeeds, the mint gets past the guard).
    let (s, b) = call(
        &a,
        reqwest::Method::POST,
        "/admin/channel-instances/other/credential",
        None,
    )
    .await;
    assert_eq!(s, 200, "{b}");
    let (s, b) = call(
        &a,
        reqwest::Method::POST,
        "/admin/channel-tokens",
        Some(mint("localchan", "other")),
    )
    .await;
    assert!(!reserved(s, &b), "{s} {b}");
}

// ------------------------------------------------------------------------------------------------ the ensure

#[tokio::test]
async fn the_ensure_creates_both_rows_once_and_refuses_a_foreign_type_under_the_instance_id() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let first = ensure_api_channel(&pool).await.unwrap();
    assert!(first.manifest_created && first.instance_created);
    let second = ensure_api_channel(&pool).await.unwrap();
    assert!(
        !second.manifest_created && !second.instance_created,
        "a second call is a no-op"
    );
    // A `kubeclaw-api` of another type aborts startup.
    sqlx::query("DELETE FROM channel_instance WHERE id = 'kubeclaw-api'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO channel_manifest (type, credential_mode, verification, allowed_entries) VALUES ('localchan', 'local', 'none', '{}')").execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO channel_instance (id, type, config) VALUES ('kubeclaw-api', 'localchan', '{}'::jsonb)").execute(&pool).await.unwrap();
    let err = ensure_api_channel(&pool)
        .await
        .expect_err("another type under the system id");
    assert!(err.to_string().contains("kubeclaw-api"), "{err}");
}

// ------------------------------------------------------------------------------------------------ startup

async fn instance_exists(pool: &sqlx::PgPool) -> bool {
    registry::get_channel_instance(pool, API_CHANNEL_INSTANCE)
        .await
        .unwrap()
        .is_some()
}

#[tokio::test]
async fn startup_ensures_the_channel_only_when_the_flag_is_on_and_carries_the_cap() {
    // Off (the default): nothing is created, whatever the cap says.
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let off = config();
    assert!(!off.agent_run_api, "the default is off");
    let w = wiring(
        pool.clone(),
        off,
        Catalog::default(),
        FakeTokenReviewer::trusting(),
    )
    .await
    .unwrap();
    assert!(
        !instance_exists(&pool).await
            && registry::get_channel(&pool, API_CHANNEL_TYPE)
                .await
                .unwrap()
                .is_none()
    );
    assert_eq!(
        w.turn_control.agent_run_limits().api_max_per_principal,
        5,
        "the default cap"
    );
    drop(w);
    // On: both rows exist before any listener, and the configured cap reaches the turn control.
    let mut on = config();
    on.agent_run_api = true;
    on.agent_run_api_max_per_principal = 7;
    let w = wiring(
        pool.clone(),
        on,
        Catalog::default(),
        FakeTokenReviewer::trusting(),
    )
    .await
    .unwrap();
    assert!(
        instance_exists(&pool).await
            && registry::get_channel(&pool, API_CHANNEL_TYPE)
                .await
                .unwrap()
                .is_some()
    );
    assert_eq!(w.turn_control.agent_run_limits().api_max_per_principal, 7);
}

#[tokio::test]
async fn startup_aborts_when_the_system_instance_id_holds_another_type() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    sqlx::query("INSERT INTO channel_manifest (type, credential_mode, verification, allowed_entries) VALUES ('localchan', 'local', 'none', '{}')").execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO channel_instance (id, type, config) VALUES ('kubeclaw-api', 'localchan', '{}'::jsonb)").execute(&pool).await.unwrap();
    // Twin: with the flag off the same database starts.
    wiring(
        pool.clone(),
        config(),
        Catalog::default(),
        FakeTokenReviewer::trusting(),
    )
    .await
    .map(|_| ())
    .expect("flag off starts");
    let mut on = config();
    on.agent_run_api = true;
    let err = wiring(
        pool.clone(),
        on,
        Catalog::default(),
        FakeTokenReviewer::trusting(),
    )
    .await
    .map(|_| ())
    .expect_err("flag on aborts");
    assert!(format!("{err:#}").contains("kubeclaw-api"), "{err:#}");
}
