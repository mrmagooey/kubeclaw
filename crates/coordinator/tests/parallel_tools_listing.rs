//! The listing-time `parallel_tools` typo WARN (docs/specs/2026-11-08-v2-parallel-tool-calls.md 11): a WARN per unmatched item on
//! each listing, none for a listed name or for `"*"`, and the tool list itself is unchanged.

mod common;

use std::collections::HashMap;

use common::{grant_both, insert_channel, insert_user, seed_capability, shared_log_buf, turn_ctx};
use kubeclaw_broker::KeyRing;
use kubeclaw_coordinator::capability::health::CapabilityHealth;
use kubeclaw_coordinator::turn::tools::visible_tool_list;
use kubeclaw_coordinator::{CallResult, FakeCapability, McpTool};
use kubeclaw_policy::SqlPolicyEngine;
use serde_json::json;

#[tokio::test]
async fn a_parallel_tools_item_naming_no_listed_tool_logs_a_warn_on_each_listing() {
    let log = shared_log_buf();
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, "chan-1").await;
    seed_capability(&pool, "echo", "http://echo.test/mcp", &[]).await;
    sqlx::query(r#"UPDATE capability_manifest SET parallel_tools = '["sleep", "ghost-typo", "*"]'::jsonb WHERE name = 'echo'"#)
        .execute(&pool)
        .await
        .unwrap();
    grant_both(&pool, &alice, "chan-1", "capability:echo").await;
    let tool = |n: &str| McpTool { name: n.into(), description: "d".into(), input_schema: json!({"type": "object"}), title: None, output_schema: None, annotations: None };
    let cap = FakeCapability::new(
        vec![tool("sleep")],
        HashMap::from([("sleep".to_string(), CallResult { content: json!([]), is_error: false, structured_content: None })]),
    );
    let ctx = turn_ctx(&pool, alice, "chan-1", "c1").await;
    let policy = SqlPolicyEngine::new(pool.clone());
    let ring = KeyRing::generate("k1");
    let health = CapabilityHealth::disabled();
    for _ in 0..2 {
        let tools = visible_tool_list(&pool, &policy, &ctx, &[], &cap, Some(&ring), std::time::Duration::from_secs(60), &health)
            .await
            .unwrap();
        assert_eq!(tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), vec!["echo__sleep"], "the listing is unchanged");
    }
    let logged = String::from_utf8(log.lock().unwrap().clone()).unwrap();
    let lines: Vec<&str> = logged.lines().filter(|l| l.contains("parallel_tools item matches no tool in this listing")).collect();
    assert_eq!(lines.len(), 2, "one WARN per listing for the one typo: {logged}");
    assert!(lines.iter().all(|l| l.contains("item=ghost-typo") && l.contains("capability=echo")), "{lines:?}");
    assert!(!logged.contains("item=sleep") && !logged.contains("item=*"), r#"a listed name and "*" are never reported"#);
}
