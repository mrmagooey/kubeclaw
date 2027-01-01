//! Tool approval (docs/specs/2026-10-22-v2-tool-approval.md 3.1-3.3): `requires_approval` and `approval_tools` persist,
//! default to "nothing gated", and are always serialized.

use kubeclaw_store::registry::{
    approval_tools_from_db, get_capability, get_tool, put_capability, put_tool, CapabilityManifest, ToolManifest,
};

const DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn tool(requires_approval: bool) -> ToolManifest {
    ToolManifest {
        requires_approval,
        parallel_safe: false,
        uses: Default::default(),
        name: "t".to_string(),
        image: format!("ghcr.io/kubeclaw/t@sha256:{DIGEST}"),
        description: "t".to_string(),
        args_json_schema: serde_json::json!({"type": "object"}),
        credentials: vec![],
        resources: serde_json::json!({}),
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

fn cap(approval_tools: Vec<String>) -> CapabilityManifest {
    CapabilityManifest {
        upstream: None,
        tools: None,
        approval_tools,
        parallel_tools: Vec::new(),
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

#[tokio::test]
async fn requires_approval_round_trips_and_an_update_can_drop_it() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    put_tool(&pool, &tool(true)).await.unwrap();
    assert!(get_tool(&pool, "t").await.unwrap().unwrap().requires_approval);
    put_tool(&pool, &tool(false)).await.unwrap();
    assert!(!get_tool(&pool, "t").await.unwrap().unwrap().requires_approval);
}

#[test]
fn requires_approval_defaults_false_and_is_always_serialized() {
    let m: ToolManifest = serde_json::from_value(serde_json::json!({
        "name": "t", "image": format!("r.example/t@sha256:{DIGEST}"), "description": "d",
        "args_json_schema": {"type": "object"}, "timeout_seconds": 5, "needs_workspace": false
    }))
    .unwrap();
    assert!(!m.requires_approval);
    assert_eq!(serde_json::to_value(&m).unwrap()["requires_approval"], false);
}

#[tokio::test]
async fn approval_tools_round_trip_and_default_to_an_explicit_empty_array() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    put_capability(&pool, &cap(vec!["echo".into()])).await.unwrap();
    let got = get_capability(&pool, "echo").await.unwrap().unwrap();
    assert_eq!(got.approval_tools, vec!["echo".to_string()]);
    // A changed list is a change (the change-detection tuple includes it).
    let outcome = put_capability(&pool, &cap(vec!["*".into()])).await.unwrap();
    assert!(matches!(
        outcome,
        kubeclaw_store::registry::PutOutcome::Updated { manifest_changed: true, .. }
    ));
    put_capability(&pool, &cap(vec![])).await.unwrap();
    let got = get_capability(&pool, "echo").await.unwrap().unwrap();
    assert_eq!(serde_json::to_value(&got).unwrap()["approval_tools"], serde_json::json!([]));
}

#[test]
fn approval_tools_from_db_is_tolerant() {
    use serde_json::json;
    assert_eq!(approval_tools_from_db("c", json!(["a", "*"])), vec!["a", "*"]);
    assert!(approval_tools_from_db("c", json!({"x": 1})).is_empty());
    assert_eq!(approval_tools_from_db("c", json!(["a", 5, null])), vec!["a"]);
}
