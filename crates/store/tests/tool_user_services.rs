//! `tool_manifest.user_services` (spec 5.1): stored, read back, defaulting to false, omitted from JSON when false.

use kubeclaw_store::registry::{get_tool, list_tools, put_tool, ToolManifest};

const DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn tool(name: &str, user_services: bool) -> ToolManifest {
    ToolManifest {
        requires_approval: false,
        parallel_safe: false,
        uses: Default::default(),
        name: name.to_string(),
        image: format!("ghcr.io/kubeclaw/{name}@sha256:{DIGEST}"),
        description: "t".to_string(),
        args_json_schema: serde_json::json!({"type": "object", "properties": {"service": {"type": "string"}}}),
        credentials: vec![],
        resources: serde_json::json!({}),
        timeout_seconds: 30,
        needs_workspace: false,
        identity_claims: None,
        background: None,
        scratch_mib: None,
        run_as: None,
        shm_mib: None,
        user_services,
        exec: None,
        volumes: vec![],
        network: None,
    }
}

#[tokio::test]
async fn the_flag_round_trips_and_updates() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    put_tool(&pool, &tool("http_request", true)).await.unwrap();
    put_tool(&pool, &tool("plain", false)).await.unwrap();
    assert!(
        get_tool(&pool, "http_request")
            .await
            .unwrap()
            .unwrap()
            .user_services
    );
    assert!(
        !get_tool(&pool, "plain")
            .await
            .unwrap()
            .unwrap()
            .user_services
    );
    let all = list_tools(&pool).await.unwrap();
    assert_eq!(all.iter().filter(|t| t.user_services).count(), 1);
    // An update that drops the flag really drops it.
    put_tool(&pool, &tool("http_request", false)).await.unwrap();
    assert!(
        !get_tool(&pool, "http_request")
            .await
            .unwrap()
            .unwrap()
            .user_services
    );
}

#[test]
fn the_flag_defaults_to_false_and_is_omitted_when_false() {
    let json = serde_json::json!({
        "name": "t", "image": format!("r.example/t@sha256:{DIGEST}"), "description": "d",
        "args_json_schema": {}, "timeout_seconds": 30, "needs_workspace": false
    });
    let m: ToolManifest = serde_json::from_value(json).unwrap();
    assert!(!m.user_services);
    assert!(serde_json::to_value(&m)
        .unwrap()
        .get("user_services")
        .is_none());
    let on = tool("t", true);
    assert_eq!(serde_json::to_value(&on).unwrap()["user_services"], true);
}
