//! Parallel tool calls, store half (docs/specs/2026-11-08-v2-parallel-tool-calls.md 4, 10, 14): `parallel_safe` and `parallel_tools`
//! persist, default to "nothing runs in parallel", are always serialized, and the folded `requires_approval` / `parallel_safe`
//! column reads each bit on its own.

use kubeclaw_store::capability::load_all_capability_manifests;
use kubeclaw_store::registry::{
    get_capability, get_tool, list_tools, parallel_list_allows, parallel_tools_from_db, put_capability, put_tool,
    tool_gates_from_db, CapabilityManifest, PutOutcome, ToolManifest,
};
use serde_json::json;

const DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn tool(requires_approval: bool, parallel_safe: bool) -> ToolManifest {
    ToolManifest {
        requires_approval,
        parallel_safe,
        uses: Default::default(),
        name: "t".to_string(),
        image: format!("ghcr.io/kubeclaw/t@sha256:{DIGEST}"),
        description: "t".to_string(),
        args_json_schema: json!({"type": "object"}),
        credentials: vec![],
        resources: json!({}),
        timeout_seconds: 30,
        needs_workspace: false,
        identity_claims: None,
        background: None,
        scratch_mib: None,
        run_as: None,
        shm_mib: None,
        user_services: false,
        exec: None,
        volumes: vec![],
        network: None,
    }
}

fn cap(parallel_tools: Vec<String>) -> CapabilityManifest {
    CapabilityManifest {
        upstream: None,
        tools: None,
        parallel_tools,
        approval_tools: Vec::new(),
        uses: Default::default(),
        name: "echo".to_string(),
        image: format!("ghcr.io/kubeclaw/echo@sha256:{DIGEST}"),
        endpoint: "http://capability-echo:8080/mcp".to_string(),
        credentials: vec![],
        user_credentials: Vec::new(),
        hooks: vec![],
        hook_config: Default::default(),
        identity_claims: None,
        workload: None,
        tool_timeouts: Default::default(),
    }
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[tokio::test]
async fn migration_0064_adds_both_columns_with_the_documented_defaults() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT table_name::text, column_name::text, is_nullable::text, column_default::text FROM information_schema.columns \
         WHERE (table_name = 'tool_manifest' AND column_name = 'parallel_safe') \
            OR (table_name = 'capability_manifest' AND column_name = 'parallel_tools') ORDER BY table_name",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![
            ("capability_manifest".into(), "parallel_tools".into(), "NO".into(), "'[]'::jsonb".into()),
            ("tool_manifest".into(), "parallel_safe".into(), "NO".into(), "false".into()),
        ]
    );
}

#[tokio::test]
async fn parallel_safe_round_trips_through_put_get_and_list() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    put_tool(&pool, &tool(false, true)).await.unwrap();
    assert!(get_tool(&pool, "t").await.unwrap().unwrap().parallel_safe);
    assert!(list_tools(&pool).await.unwrap()[0].parallel_safe, "the list reader carries it too");
    put_tool(&pool, &tool(false, false)).await.unwrap();
    let got = get_tool(&pool, "t").await.unwrap().unwrap();
    assert!(!got.parallel_safe, "an update can drop it");
    assert_eq!(serde_json::to_value(&got).unwrap()["parallel_safe"], false, "GET returns an explicit false");
}

#[tokio::test]
async fn the_folded_gates_column_keeps_requires_approval_and_parallel_safe_independent() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    for (ra, ps) in [(false, false), (true, false), (false, true), (true, true)] {
        put_tool(&pool, &tool(ra, ps)).await.unwrap();
        let got = get_tool(&pool, "t").await.unwrap().unwrap();
        assert_eq!((got.requires_approval, got.parallel_safe), (ra, ps), "get_tool");
        let listed = &list_tools(&pool).await.unwrap()[0];
        assert_eq!((listed.requires_approval, listed.parallel_safe), (ra, ps), "list_tools");
    }
}

#[test]
fn parallel_safe_defaults_false_and_is_always_serialized() {
    let m: ToolManifest = serde_json::from_value(json!({
        "name": "t", "image": format!("r.example/t@sha256:{DIGEST}"), "description": "d",
        "args_json_schema": {"type": "object"}, "timeout_seconds": 5, "needs_workspace": false
    }))
    .unwrap();
    assert!(!m.parallel_safe);
    assert_eq!(serde_json::to_value(&m).unwrap()["parallel_safe"], false);
}

#[tokio::test]
async fn parallel_tools_round_trips_and_a_change_counts_as_a_manifest_change() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    put_capability(&pool, &cap(strings(&["sleep"]))).await.unwrap();
    assert_eq!(get_capability(&pool, "echo").await.unwrap().unwrap().parallel_tools, strings(&["sleep"]));
    // identical re-put: not a change (health is not reset by a helm re-apply)
    assert!(matches!(
        put_capability(&pool, &cap(strings(&["sleep"]))).await.unwrap(),
        PutOutcome::Updated { manifest_changed: false, .. }
    ));
    // a changed list IS a change, exactly as a changed approval_tools is
    assert!(matches!(
        put_capability(&pool, &cap(strings(&["*"]))).await.unwrap(),
        PutOutcome::Updated { manifest_changed: true, .. }
    ));
    put_capability(&pool, &cap(vec![])).await.unwrap();
    let got = get_capability(&pool, "echo").await.unwrap().unwrap();
    assert_eq!(serde_json::to_value(&got).unwrap()["parallel_tools"], json!([]), "GET always returns an array");
}

#[tokio::test]
async fn load_all_capability_manifests_carries_parallel_tools() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    put_capability(&pool, &cap(strings(&["sleep"]))).await.unwrap();
    let rows = load_all_capability_manifests(&pool).await.unwrap();
    assert_eq!(rows[0].parallel_tools, strings(&["sleep"]));
    assert!(rows[0].parallel_allowed("sleep") && !rows[0].parallel_allowed("sleep_serial"));
}

#[tokio::test]
async fn rows_that_predate_migration_0064_read_not_parallel() {
    // Raw SQL naming neither new column: the DEFAULTs, not the writer, produce the values read back.
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    sqlx::query(
        "INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace) \
         VALUES ('old', $1, 'old', '{}'::jsonb, '{}', '{}'::jsonb, 30, false)",
    )
    .bind(format!("registry.example/old@sha256:{}", "0".repeat(64)))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks) VALUES ('oldcap', $1, 'http://oldcap.test/mcp', '{}', '{}')",
    )
    .bind(format!("registry.example/oldcap@sha256:{}", "0".repeat(64)))
    .execute(&pool)
    .await
    .unwrap();
    let t = get_tool(&pool, "old").await.unwrap().unwrap();
    assert_eq!((t.requires_approval, t.parallel_safe), (false, false));
    let c = get_capability(&pool, "oldcap").await.unwrap().unwrap();
    assert!(c.parallel_tools.is_empty());
    let row = &load_all_capability_manifests(&pool).await.unwrap()[0];
    assert!(row.parallel_tools.is_empty() && !row.parallel_allowed("anything"));
}

#[test]
fn parallel_list_allows_matches_star_and_exact_names_case_sensitively() {
    assert!(parallel_list_allows(&strings(&["sleep"]), "sleep"));
    assert!(parallel_list_allows(&strings(&["*"]), "anything"));
    assert!(parallel_list_allows(&strings(&["a", "sleep"]), "sleep"));
    assert!(!parallel_list_allows(&strings(&["sleep"]), "other"));
    assert!(!parallel_list_allows(&strings(&["Sleep"]), "sleep"), "case-sensitive");
    assert!(!parallel_list_allows(&strings(&["sleep"]), "Sleep"));
    assert!(!parallel_list_allows(&[], "sleep"), "empty opts nothing in");
    assert!(!parallel_list_allows(&strings(&["sleep"]), "sleep_serial"), "a near miss is not a match");
}

#[test]
fn parallel_tools_from_db_is_tolerant() {
    assert_eq!(parallel_tools_from_db("c", json!(["a", "*"])), strings(&["a", "*"]));
    assert!(parallel_tools_from_db("c", json!({"x": 1})).is_empty(), "a non-array is empty");
    assert_eq!(parallel_tools_from_db("c", json!(["a", 5, null])), strings(&["a"]), "a non-string member is skipped");
}

#[test]
fn tool_gates_from_db_reads_an_object_member_by_member() {
    assert_eq!(tool_gates_from_db("t", json!({"requires_approval": false, "parallel_safe": true})), (false, true));
    assert_eq!(tool_gates_from_db("t", json!({"requires_approval": true, "parallel_safe": false})), (true, false));
    assert_eq!(tool_gates_from_db("t", json!({"requires_approval": true, "parallel_safe": true})), (true, true));
    assert_eq!(tool_gates_from_db("t", json!({"requires_approval": false, "parallel_safe": false})), (false, false));
}

#[test]
fn tool_gates_from_db_reads_a_non_object_as_gated_and_serial() {
    for v in [json!(null), json!("x"), json!(1), json!([true, true]), json!(true)] {
        assert_eq!(tool_gates_from_db("t", v.clone()), (true, false), "{v}");
    }
}

#[test]
fn a_malformed_requires_approval_alone_reads_true_and_keeps_a_valid_parallel_safe() {
    assert_eq!(tool_gates_from_db("t", json!({"requires_approval": "no", "parallel_safe": true})), (true, true));
    assert_eq!(tool_gates_from_db("t", json!({"requires_approval": null, "parallel_safe": false})), (true, false));
}

#[test]
fn a_malformed_parallel_safe_alone_reads_false_and_keeps_a_valid_requires_approval() {
    assert_eq!(tool_gates_from_db("t", json!({"requires_approval": false, "parallel_safe": "yes"})), (false, false));
    assert_eq!(tool_gates_from_db("t", json!({"requires_approval": true, "parallel_safe": 1})), (true, false));
}

#[test]
fn a_missing_member_behaves_as_a_malformed_one() {
    assert_eq!(tool_gates_from_db("t", json!({"parallel_safe": true})), (true, true), "missing requires_approval is gated");
    assert_eq!(tool_gates_from_db("t", json!({"requires_approval": false})), (false, false), "missing parallel_safe is serial");
    assert_eq!(tool_gates_from_db("t", json!({})), (true, false));
}
