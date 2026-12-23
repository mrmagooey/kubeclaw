//! Capability `tools`, store half (docs/specs/2026-11-09-v2-capability-tools.md sections 3 and 6): the columns, the typed member,
//! normalisation, closed reads, change detection, and the surface write.

use chrono::Utc;
use kubeclaw_store::capability::{load_all_capability_manifests, load_capability_manifest};
use kubeclaw_store::capability_health::{self, HealthRow};
use kubeclaw_store::registry::{
    get_capability, normalize_tools, put_capability, tools_from_db, CapabilityManifest, PutOutcome, ToolPolicy,
};
use serde_json::json;
use std::collections::BTreeMap;

const DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn cap(tools: Option<ToolPolicy>) -> CapabilityManifest {
    CapabilityManifest {
        tools,
        upstream: None,
        parallel_tools: Vec::new(),
        approval_tools: Vec::new(),
        uses: Default::default(),
        name: "toolcap".to_string(),
        image: format!("ghcr.io/kubeclaw/toolcap@sha256:{DIGEST}"),
        endpoint: "http://toolcap.test/mcp".to_string(),
        credentials: vec![],
        user_credentials: Vec::new(),
        hooks: vec![],
        hook_config: Default::default(),
        identity_claims: None,
        workload: None,
        tool_timeouts: Default::default(),
    }
}

fn policy(allow: Option<&[&str]>, pins: &[(&str, &str)], descriptions: &[(&str, &str)]) -> ToolPolicy {
    ToolPolicy {
        allow: allow.map(|a| a.iter().map(|s| s.to_string()).collect()),
        pins: pins.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<BTreeMap<_, _>>(),
        descriptions: descriptions.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<BTreeMap<_, _>>(),
    }
}

fn health_row(name: &str) -> HealthRow {
    HealthRow {
        name: name.to_string(),
        status: "healthy".to_string(),
        consecutive_failures: 0,
        last_ok_at: Some(Utc::now()),
        last_checked_at: Some(Utc::now()),
        last_error: None,
        seq: 1,
        writer: None,
        updated_at: Utc::now(),
    }
}

#[test]
fn normalisation_drops_empty_maps_and_an_empty_policy_but_keeps_allow_nothing() {
    assert_eq!(normalize_tools(None), None);
    assert_eq!(normalize_tools(Some(ToolPolicy::default())), None, "tools: {{}} equals absent");
    assert_eq!(normalize_tools(Some(policy(None, &[], &[]))), None, "{{pins: {{}}}} equals absent");
    assert_eq!(normalize_tools(Some(policy(Some(&[]), &[], &[]))), Some(policy(Some(&[]), &[], &[])), "allow: [] is kept");
    let p = policy(Some(&["a"]), &[("a", &"0".repeat(64))], &[]);
    assert_eq!(normalize_tools(Some(p.clone())), Some(p));
    // The wire shape: empty members are not serialised, so `{pins: {}}` and `{}` store the same bytes.
    assert_eq!(serde_json::to_value(policy(Some(&[]), &[], &[])).unwrap(), json!({"allow": []}));
    assert_eq!(serde_json::to_value(ToolPolicy::default()).unwrap(), json!({}));
}

#[test]
fn tools_from_db_fails_closed_to_allow_nothing_never_to_no_policy() {
    let nothing = Some(policy(Some(&[]), &[], &[]));
    assert_eq!(tools_from_db("c", None), None);
    assert_eq!(tools_from_db("c", Some(json!(null))), None, "a JSON null is the same as absent");
    assert_eq!(tools_from_db("c", Some(json!({}))), None, "an empty object is the same as absent");
    assert_eq!(tools_from_db("c", Some(json!({"allow": ["a"]}))), Some(policy(Some(&["a"]), &[], &[])));
    assert_eq!(tools_from_db("c", Some(json!({"allow": []}))), nothing, "allow: [] stays allow nothing");
    for bad in [
        json!("junk"),
        json!([]),
        json!([["a"]]),
        json!(7),
        json!({"allow": "a"}),
        json!({"allow": [1]}),
        json!({"pins": []}),
        json!({"deny": ["a"]}),
        json!({"pins": {"a": 5}}),
    ] {
        assert_eq!(tools_from_db("c", Some(bad.clone())), nothing, "{bad}");
    }
}

#[tokio::test]
async fn migration_0067_adds_the_nullable_jsonb_columns_with_no_default() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let rows: Vec<(String, String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT table_name::text, column_name::text, data_type::text, is_nullable::text, column_default::text \
         FROM information_schema.columns \
         WHERE (table_name = 'capability_manifest' AND column_name = 'tools') \
            OR (table_name = 'capability_health' AND column_name IN ('tool_surface', 'tool_surface_changed_at')) \
         ORDER BY table_name, column_name",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let t = |a: &str, b: &str, c: &str| (a.to_string(), b.to_string(), c.to_string(), "YES".to_string(), None);
    assert_eq!(
        rows,
        vec![
            t("capability_health", "tool_surface", "jsonb"),
            t("capability_health", "tool_surface_changed_at", "timestamp with time zone"),
            t("capability_manifest", "tools", "jsonb"),
        ]
    );
}

#[tokio::test]
async fn tools_round_trip_through_put_get_and_the_loader() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let p = policy(Some(&["echo", "rich"]), &[("echo", &"a".repeat(64))], &[("rich", "Do the rich thing.")]);
    assert!(matches!(put_capability(&pool, &cap(Some(p.clone()))).await.unwrap(), PutOutcome::Created));
    assert_eq!(get_capability(&pool, "toolcap").await.unwrap().unwrap().tools, Some(p.clone()));
    assert_eq!(load_all_capability_manifests(&pool).await.unwrap()[0].tools, Some(p.clone()));
    assert_eq!(load_capability_manifest(&pool, "toolcap").await.unwrap().unwrap().tools, Some(p));
    let got = serde_json::to_value(get_capability(&pool, "toolcap").await.unwrap().unwrap()).unwrap();
    assert_eq!(got["tools"]["allow"], json!(["echo", "rich"]), "GET echoes tools");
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
    assert_eq!(m.tools, None);
    assert!(serde_json::to_value(&m).unwrap().get("tools").is_none());
    assert_eq!(load_all_capability_manifests(&pool).await.unwrap()[0].tools, None);
}

#[tokio::test]
async fn a_damaged_stored_tools_value_reaches_every_reader_as_allow_nothing() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, tools) VALUES ('bad', $1, 'http://bad.test/mcp', '{}', '{}', '\"junk\"'::jsonb)")
        .bind(format!("registry.example/bad@sha256:{}", "0".repeat(64)))
        .execute(&pool)
        .await
        .unwrap();
    let nothing = Some(policy(Some(&[]), &[], &[]));
    assert_eq!(get_capability(&pool, "bad").await.unwrap().unwrap().tools, nothing);
    assert_eq!(load_all_capability_manifests(&pool).await.unwrap()[0].tools, nothing);
    assert_eq!(load_capability_manifest(&pool, "bad").await.unwrap().unwrap().tools, nothing);
}

#[tokio::test]
async fn a_tools_change_resets_health_and_clears_the_surface_but_an_identical_reapply_does_not() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    put_capability(&pool, &cap(Some(policy(Some(&["a"]), &[], &[])))).await.unwrap();
    capability_health::upsert(&pool, &health_row("toolcap")).await.unwrap();
    capability_health::write_tool_surface(&pool, "toolcap", &json!({"partial": false, "tools": []})).await.unwrap();
    // An identical re-apply is not a change.
    match put_capability(&pool, &cap(Some(policy(Some(&["a"]), &[], &[])))).await.unwrap() {
        PutOutcome::Updated { manifest_changed, .. } => assert!(!manifest_changed),
        other => panic!("{other:?}"),
    }
    assert!(capability_health::get(&pool, "toolcap").await.unwrap().is_some(), "health kept");
    assert!(capability_health::get_tool_surface(&pool, "toolcap").await.unwrap().unwrap().tool_surface.is_some());
    // A tools-only change resets health (the row is deleted, taking the surface with it).
    match put_capability(&pool, &cap(Some(policy(Some(&["a", "b"]), &[], &[])))).await.unwrap() {
        PutOutcome::Updated { manifest_changed, .. } => assert!(manifest_changed),
        other => panic!("{other:?}"),
    }
    assert!(capability_health::get(&pool, "toolcap").await.unwrap().is_none());
    assert!(capability_health::get_tool_surface(&pool, "toolcap").await.unwrap().is_none());
    // Dropping the policy by an empty spelling is one change; then `{}` equals absent, so re-applying either is none.
    capability_health::upsert(&pool, &health_row("toolcap")).await.unwrap();
    match put_capability(&pool, &cap(Some(policy(None, &[], &[])))).await.unwrap() {
        PutOutcome::Updated { manifest_changed, .. } => assert!(manifest_changed, "dropping the policy is a change"),
        other => panic!("{other:?}"),
    }
    capability_health::upsert(&pool, &health_row("toolcap")).await.unwrap();
    match put_capability(&pool, &cap(None)).await.unwrap() {
        PutOutcome::Updated { manifest_changed, .. } => assert!(!manifest_changed, "an empty policy equals absent"),
        other => panic!("{other:?}"),
    }
    assert!(capability_health::get(&pool, "toolcap").await.unwrap().is_some(), "health kept");
    assert_eq!(get_capability(&pool, "toolcap").await.unwrap().unwrap().tools, None);
    // `allow: []` is a real policy, distinct from absent.
    match put_capability(&pool, &cap(Some(policy(Some(&[]), &[], &[])))).await.unwrap() {
        PutOutcome::Updated { manifest_changed, .. } => assert!(manifest_changed),
        other => panic!("{other:?}"),
    }
    assert_eq!(get_capability(&pool, "toolcap").await.unwrap().unwrap().tools, Some(policy(Some(&[]), &[], &[])));
}

#[tokio::test]
async fn write_tool_surface_reports_the_prior_value_only_when_the_row_changed() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    put_capability(&pool, &cap(None)).await.unwrap();
    let s1 = json!({"partial": false, "tools": [{"name": "a", "sha256": "0", "status": "admitted", "reason": null, "description": "d"}]});
    assert_eq!(capability_health::write_tool_surface(&pool, "toolcap", &s1).await.unwrap(), None, "no health row: nothing written");
    assert!(capability_health::get_tool_surface(&pool, "toolcap").await.unwrap().is_none());
    capability_health::upsert(&pool, &health_row("toolcap")).await.unwrap();
    assert_eq!(capability_health::write_tool_surface(&pool, "toolcap", &s1).await.unwrap(), Some(None), "first write: prior was NULL");
    let first = capability_health::get_tool_surface(&pool, "toolcap").await.unwrap().unwrap();
    assert_eq!(first.tool_surface, Some(s1.clone()));
    let at = first.changed_at.expect("changed_at set on change");
    assert!(first.last_ok_at.is_some());
    assert_eq!(capability_health::write_tool_surface(&pool, "toolcap", &s1).await.unwrap(), None, "identical: no change");
    assert_eq!(capability_health::get_tool_surface(&pool, "toolcap").await.unwrap().unwrap().changed_at, Some(at), "changed_at untouched");
    let s2 = json!({"partial": true, "tools": []});
    assert_eq!(capability_health::write_tool_surface(&pool, "toolcap", &s2).await.unwrap(), Some(Some(s1)), "prior returned atomically");
    assert!(capability_health::get_tool_surface(&pool, "toolcap").await.unwrap().unwrap().changed_at.unwrap() >= at);
}

#[tokio::test]
async fn the_health_upsert_never_clobbers_the_tool_surface() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    put_capability(&pool, &cap(None)).await.unwrap();
    capability_health::upsert(&pool, &health_row("toolcap")).await.unwrap();
    let s = json!({"partial": false, "tools": []});
    capability_health::write_tool_surface(&pool, "toolcap", &s).await.unwrap();
    let before = capability_health::get_tool_surface(&pool, "toolcap").await.unwrap().unwrap();
    let mut next = health_row("toolcap");
    next.seq = 2;
    next.status = "degraded".to_string();
    capability_health::upsert(&pool, &next).await.unwrap();
    let after = capability_health::get_tool_surface(&pool, "toolcap").await.unwrap().unwrap();
    assert_eq!((after.tool_surface, after.changed_at), (before.tool_surface, before.changed_at));
    assert_eq!(capability_health::get(&pool, "toolcap").await.unwrap().unwrap().status, "degraded", "the upsert itself still wrote");
}

#[tokio::test]
async fn deleting_the_capability_removes_its_surface() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    put_capability(&pool, &cap(None)).await.unwrap();
    capability_health::upsert(&pool, &health_row("toolcap")).await.unwrap();
    capability_health::write_tool_surface(&pool, "toolcap", &json!({"partial": false, "tools": []})).await.unwrap();
    assert!(kubeclaw_store::registry::delete_capability(&pool, "toolcap").await.unwrap());
    assert!(capability_health::get_tool_surface(&pool, "toolcap").await.unwrap().is_none(), "ON DELETE CASCADE");
}
