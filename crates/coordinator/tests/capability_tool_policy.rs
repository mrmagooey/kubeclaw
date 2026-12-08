//! The turn tool list under a capability's `tools` policy (docs/specs/2026-11-09-v2-capability-tools.md sections 2, 5 and 10): allow
//! hides, a pin mismatch drops one tool, an override reaches the model, a damaged stored value offers nothing.

mod common;

use common::{grant_both, insert_channel, insert_user, seed_capability, tool, turn_ctx};
use kubeclaw_broker::KeyRing;
use kubeclaw_coordinator::capability::health::CapabilityHealth;
use kubeclaw_coordinator::capability::tool_policy::tool_digest;
use kubeclaw_coordinator::turn::tools::visible_tool_list;
use kubeclaw_coordinator::{FakeCapability, McpTool};
use kubeclaw_policy::SqlPolicyEngine;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Duration;

const TTL: Duration = Duration::from_secs(60);

/// Registers `rag` with the given stored `tools` column, lists as alice and returns `(qualified name, description)` pairs and the
/// number of dials.
async fn listing(tools_column: Option<Value>, listed: Vec<McpTool>) -> (Vec<(String, String)>, usize) {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let principal = insert_user(&pool, "alice").await;
    insert_channel(&pool, "chan-a").await;
    seed_capability(&pool, "rag", "http://rag.test/mcp", &[]).await;
    sqlx::query("UPDATE capability_manifest SET tools = $1 WHERE name = 'rag'").bind(tools_column).execute(&pool).await.unwrap();
    grant_both(&pool, &principal, "chan-a", "capability:rag").await;
    let ctx = turn_ctx(&pool, principal, "chan-a", "thread-1").await;
    let fake = FakeCapability::new(listed, HashMap::new());
    let visible = visible_tool_list(
        &pool,
        &SqlPolicyEngine::new(pool.clone()),
        &ctx,
        &[],
        &fake,
        Some(&KeyRing::generate("test")),
        TTL,
        &CapabilityHealth::disabled(),
    )
    .await
    .unwrap();
    let mut out: Vec<(String, String)> = visible.iter().map(|v| (v.name.clone(), v.description.clone())).collect();
    out.sort();
    (out, fake.calls().len())
}

fn names(v: &[(String, String)]) -> Vec<&str> {
    v.iter().map(|(n, _)| n.as_str()).collect()
}

#[tokio::test]
async fn no_policy_offers_every_valid_tool_as_before() {
    let (v, dials) = listing(None, vec![tool("a"), tool("b")]).await;
    assert_eq!(names(&v), vec!["rag__a", "rag__b"]);
    assert_eq!(dials, 1);
}

#[tokio::test]
async fn allow_hides_the_other_tools_and_an_empty_allow_hides_everything() {
    let (v, _) = listing(Some(json!({"allow": ["a"]})), vec![tool("a"), tool("b")]).await;
    assert_eq!(names(&v), vec!["rag__a"]);
    let (v, _) = listing(Some(json!({"allow": []})), vec![tool("a"), tool("b")]).await;
    assert!(v.is_empty(), "allow: [] offers nothing: {v:?}");
}

#[tokio::test]
async fn a_pin_mismatch_drops_that_tool_only_and_a_match_keeps_it() {
    let pins = json!({"pins": {"a": tool_digest(&tool("a")), "b": "0".repeat(64)}});
    let (v, _) = listing(Some(pins), vec![tool("a"), tool("b"), tool("c")]).await;
    assert_eq!(names(&v), vec!["rag__a", "rag__c"]);
}

#[tokio::test]
async fn a_description_override_reaches_the_model_tool_list_and_the_other_tools_are_untouched() {
    let (v, _) = listing(Some(json!({"descriptions": {"a": "Operator text."}})), vec![tool("a"), tool("b")]).await;
    assert_eq!(v, vec![("rag__a".to_string(), "Operator text.".to_string()), ("rag__b".to_string(), "d".to_string())]);
}

#[tokio::test]
async fn a_damaged_stored_policy_offers_no_tool() {
    let (v, _) = listing(Some(json!("junk")), vec![tool("a")]).await;
    assert!(v.is_empty(), "a damaged column must read as allow nothing: {v:?}");
    let (v, _) = listing(Some(json!({"allow": "a"})), vec![tool("a")]).await;
    assert!(v.is_empty(), "{v:?}");
}

#[tokio::test]
async fn hooks_are_hidden_with_or_without_a_policy() {
    let hook = McpTool { name: "kubeclaw/on_turn_pre".into(), description: "h".into(), input_schema: json!({"type": "object"}), title: None, output_schema: None, annotations: None };
    let (v, _) = listing(Some(json!({"allow": ["a"]})), vec![hook.clone(), tool("a")]).await;
    assert_eq!(names(&v), vec!["rag__a"]);
    let (v, _) = listing(None, vec![hook, tool("a")]).await;
    assert_eq!(names(&v), vec!["rag__a"]);
}
