//! Capability `upstream`, store half (docs/specs/2026-11-09-v2-capability-upstream.md section 3): the column, the typed member,
//! lenient-but-closed reads, and the loader's hook suppression.

use kubeclaw_store::capability::{load_all_capability_manifests, load_capability_manifest};
use kubeclaw_store::registry::{get_capability, put_capability, upstream_from_db, CapabilityManifest, PutOutcome, Upstream};
use serde_json::json;

const DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn cap(upstream: Option<&str>) -> CapabilityManifest {
    CapabilityManifest {
        upstream: upstream.map(|c| Upstream { credential: c.to_string() }),
        tools: None,
        parallel_tools: Vec::new(),
        approval_tools: Vec::new(),
        uses: Default::default(),
        name: "mcpx".to_string(),
        image: format!("ghcr.io/kubeclaw/mcpx@sha256:{DIGEST}"),
        endpoint: "https://mcp.example.com/v1/mcp".to_string(),
        credentials: vec![],
        user_credentials: Vec::new(),
        hooks: vec![],
        hook_config: Default::default(),
        identity_claims: None,
        workload: None,
        tool_timeouts: Default::default(),
    }
}

#[tokio::test]
async fn migration_0066_adds_a_nullable_jsonb_column_with_no_default() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT data_type::text, is_nullable::text, column_default::text FROM information_schema.columns \
         WHERE table_name = 'capability_manifest' AND column_name = 'upstream'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows, vec![("jsonb".to_string(), "YES".to_string(), None)]);
}

#[tokio::test]
async fn upstream_round_trips_through_put_get_and_the_loader_and_removal_is_a_change() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    assert!(matches!(put_capability(&pool, &cap(Some("mcp-static"))).await.unwrap(), PutOutcome::Created));
    assert_eq!(
        get_capability(&pool, "mcpx").await.unwrap().unwrap().upstream,
        Some(Upstream { credential: "mcp-static".into() })
    );
    let row = &load_all_capability_manifests(&pool).await.unwrap()[0];
    assert_eq!(row.upstream, Some(Upstream { credential: "mcp-static".into() }));
    let one = load_capability_manifest(&pool, "mcpx").await.unwrap().unwrap();
    assert_eq!(one.upstream, row.upstream);
    // An identical re-put is not a change; a different credential is; removing the member is.
    for (next, changed) in [(Some("mcp-static"), false), (Some("other"), true), (None, true), (None, false)] {
        match put_capability(&pool, &cap(next)).await.unwrap() {
            PutOutcome::Updated { manifest_changed, .. } => assert_eq!(manifest_changed, changed, "{next:?}"),
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(get_capability(&pool, "mcpx").await.unwrap().unwrap().upstream, None);
}

#[tokio::test]
async fn a_legacy_row_reads_none_and_serialisation_omits_the_member() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks) VALUES ('oldcap', $1, 'http://oldcap.test/mcp', '{}', '{}')")
        .bind(format!("registry.example/oldcap@sha256:{}", "0".repeat(64)))
        .execute(&pool)
        .await
        .unwrap();
    let m = get_capability(&pool, "oldcap").await.unwrap().unwrap();
    assert_eq!(m.upstream, None);
    assert!(serde_json::to_value(&m).unwrap().get("upstream").is_none());
    assert_eq!(load_all_capability_manifests(&pool).await.unwrap()[0].upstream, None);
    let with = serde_json::to_value(cap(Some("mcp-static"))).unwrap();
    assert_eq!(with["upstream"], json!({"credential": "mcp-static"}));
    assert!(serde_json::from_value::<CapabilityManifest>(json!({
        "name": "n", "image": "i", "endpoint": "http://e", "upstream": {"credential": "a", "extra": 1}
    }))
    .is_err());
}

#[test]
fn upstream_from_db_fails_closed_never_to_none_when_something_is_stored() {
    let empty = Some(Upstream { credential: String::new() });
    assert_eq!(upstream_from_db("c", None), None);
    assert_eq!(upstream_from_db("c", Some(json!(null))), None, "a JSON null is the same as absent");
    assert_eq!(upstream_from_db("c", Some(json!({"credential": "ok"}))), Some(Upstream { credential: "ok".into() }));
    for bad in [
        json!({"credential": ""}),
        json!({"credential": 7}),
        json!({"credential": "a", "extra": 1}),
        json!("mcp-static"),
        json!([]),
        json!({}),
    ] {
        assert_eq!(upstream_from_db("c", Some(bad.clone())), empty, "{bad}");
    }
}

#[tokio::test]
async fn a_malformed_stored_upstream_reaches_every_reader_as_an_empty_credential() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, upstream) VALUES ('bad', $1, 'https://mcp.example.com/mcp', '{}', '{}', '{\"credential\": 7}'::jsonb)")
        .bind(format!("registry.example/bad@sha256:{}", "0".repeat(64)))
        .execute(&pool)
        .await
        .unwrap();
    let empty = Some(Upstream { credential: String::new() });
    assert_eq!(get_capability(&pool, "bad").await.unwrap().unwrap().upstream, empty);
    assert_eq!(load_all_capability_manifests(&pool).await.unwrap()[0].upstream, empty);
}

#[tokio::test]
async fn a_malformed_upstream_also_empties_the_loader_hooks() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, upstream) VALUES ('bh', $1, 'https://mcp.example.com/mcp', '{}', '{kubeclaw.on_turn_pre}', '{\"credential\": \"\"}'::jsonb)")
        .bind(format!("registry.example/bh@sha256:{}", "0".repeat(64)))
        .execute(&pool)
        .await
        .unwrap();
    let row = &load_all_capability_manifests(&pool).await.unwrap()[0];
    assert_eq!(row.upstream, Some(Upstream { credential: String::new() }));
    assert!(row.hooks.is_empty(), "an empty credential is still upstream-routed: never a hook target");
}

#[tokio::test]
async fn the_loader_hides_hooks_of_an_upstream_capability_but_the_admin_view_keeps_them() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, upstream) VALUES ('hk', $1, 'https://mcp.example.com/mcp', '{}', '{kubeclaw.on_turn_pre}', '{\"credential\": \"mcp-static\"}'::jsonb)")
        .bind(format!("registry.example/hk@sha256:{}", "0".repeat(64)))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks) VALUES ('plain', $1, 'http://plain.test/mcp', '{}', '{kubeclaw.on_turn_pre}')")
        .bind(format!("registry.example/plain@sha256:{}", "0".repeat(64)))
        .execute(&pool)
        .await
        .unwrap();
    let rows = load_all_capability_manifests(&pool).await.unwrap();
    let hk = rows.iter().find(|r| r.name == "hk").unwrap();
    let plain = rows.iter().find(|r| r.name == "plain").unwrap();
    assert!(hk.hooks.is_empty(), "an upstream capability is never a hook target (stored manifests are not re-validated)");
    assert_eq!(plain.hooks, vec!["kubeclaw.on_turn_pre".to_string()], "positive control");
    assert!(load_capability_manifest(&pool, "hk").await.unwrap().unwrap().hooks.is_empty());
    assert_eq!(get_capability(&pool, "hk").await.unwrap().unwrap().hooks, vec!["kubeclaw.on_turn_pre".to_string()]);
}

#[tokio::test]
async fn a_stored_upstream_row_with_hooks_gets_no_lifecycle_outbox_rows_and_is_not_a_by_handle_hook() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let user = kubeclaw_test_support::fixtures::insert_user(&pool, "u-upstream", None, "active").await;
    let hooks = "'{kubeclaw.on_principal_disabled,kubeclaw.on_attachment}'";
    let cfg = "'{\"kubeclaw.on_attachment\": {\"by_handle\": true}}'::jsonb";
    for (name, upstream) in [("hk", "'{\"credential\": \"mcp-static\"}'::jsonb"), ("plain", "NULL")] {
        sqlx::query(&format!(
            "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, hook_config, upstream) \
             VALUES ('{name}', $1, 'https://mcp.example.com/mcp', '{{}}', {hooks}, {cfg}, {upstream})"
        ))
        .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
        .execute(&pool)
        .await
        .unwrap();
    }
    let mut tx = pool.begin().await.unwrap();
    let n = kubeclaw_store::lifecycle_outbox::enqueue_in_tx(&mut tx, user, "disabled", chrono::Utc::now()).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(n, 1, "only the plain row is a hook target");
    let caps: Vec<String> = sqlx::query_scalar("SELECT capability FROM principal_lifecycle_outbox").fetch_all(&pool).await.unwrap();
    assert_eq!(caps, vec!["plain".to_string()]);
    assert!(kubeclaw_store::capability::any_by_handle_attachment_hook(&pool).await.unwrap(), "positive control: the plain row");
    sqlx::query("DELETE FROM capability_manifest WHERE name = 'plain'").execute(&pool).await.unwrap();
    assert!(!kubeclaw_store::capability::any_by_handle_attachment_hook(&pool).await.unwrap(), "an upstream row never runs hooks");
}
