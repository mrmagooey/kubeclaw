//! The prober's surface record and drift audit (docs/specs/2026-11-09-v2-capability-tools.md section 6), against Postgres with a
//! switchable fake capability.

mod common;

use async_trait::async_trait;
use chrono::Utc;
use kubeclaw_broker::KeyRing;
use kubeclaw_coordinator::capability::health::CapabilityHealth;
use kubeclaw_coordinator::capability::probe::{probe_once, ProbeConfig};
use kubeclaw_coordinator::capability::tool_policy::{tool_digest, ToolSurface};
use kubeclaw_coordinator::capability::{CallContext, CallResult, CapabilityClient, ListReport, McpTarget, McpTool};
use kubeclaw_store::capability_health::{self, HealthRow};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A capability whose listing a test switches between probes.
struct Switch {
    tools: Mutex<Vec<McpTool>>,
    complete: Mutex<bool>,
    fail: Mutex<bool>,
    /// Runs inside every listing (a test bumps the health epoch here to simulate a re-PUT during the dial).
    on_list: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
}

impl Switch {
    fn new(tools: Vec<McpTool>) -> Arc<Self> {
        Arc::new(Switch { tools: Mutex::new(tools), complete: Mutex::new(true), fail: Mutex::new(false), on_list: Mutex::new(None) })
    }
    fn set(&self, tools: Vec<McpTool>) {
        *self.tools.lock().unwrap() = tools;
    }
}

#[async_trait]
impl CapabilityClient for Switch {
    async fn list_tools(&self, _endpoint: &str, _token: &str) -> anyhow::Result<Vec<McpTool>> {
        Ok(self.list_tools_report_at(&McpTarget::direct("x"), "").await?.tools)
    }
    async fn list_tools_report_at(&self, _t: &McpTarget, _token: &str) -> anyhow::Result<ListReport> {
        if let Some(f) = self.on_list.lock().unwrap().as_ref() {
            f();
        }
        if *self.fail.lock().unwrap() {
            anyhow::bail!("down");
        }
        Ok(ListReport { tools: self.tools.lock().unwrap().clone(), complete: *self.complete.lock().unwrap() })
    }
    async fn call_tool(&self, _e: &str, _t: &str, _tool: &str, _a: Value, _d: Option<&str>, _c: &CallContext) -> anyhow::Result<CallResult> {
        anyhow::bail!("the prober never calls tools")
    }
}

fn t(name: &str, description: &str) -> McpTool {
    McpTool { name: name.into(), description: description.into(), input_schema: json!({"type": "object"}), title: None, output_schema: None, annotations: None }
}

fn cfg() -> ProbeConfig {
    ProbeConfig { timeout: Duration::from_secs(5), ..ProbeConfig::default() }
}

async fn seed(pool: &PgPool, tools_column: Option<Value>) {
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, tools) VALUES ('cap', $1, 'http://cap.test/mcp', '{}', '{}', $2)")
        .bind(format!("registry.example/cap@sha256:{}", "0".repeat(64)))
        .bind(tools_column)
        .execute(pool)
        .await
        .unwrap();
    // The health row the surface UPDATE needs. (In production the first probe's health write creates it; until then the
    // surface UPDATE matches nothing and the next probe retries.)
    capability_health::upsert(
        pool,
        &HealthRow { name: "cap".into(), status: "healthy".into(), consecutive_failures: 0, last_ok_at: Some(Utc::now()), last_checked_at: Some(Utc::now()), last_error: None, seq: 0, writer: None, updated_at: Utc::now() },
    )
    .await
    .unwrap();
}

async fn probe(pool: &PgPool, health: &CapabilityHealth, client: &Switch) {
    probe_once(pool, health, client, &KeyRing::generate("k1"), &cfg()).await.unwrap();
    health.wait_for_writes().await;
}

async fn surface(pool: &PgPool) -> Option<ToolSurface> {
    capability_health::get_tool_surface(pool, "cap").await.unwrap().and_then(|r| r.tool_surface).map(|v| serde_json::from_value(v).unwrap())
}

async fn changed_at(pool: &PgPool) -> Option<chrono::DateTime<Utc>> {
    capability_health::get_tool_surface(pool, "cap").await.unwrap().and_then(|r| r.changed_at)
}

async fn drift_rows(pool: &PgPool) -> Vec<(Option<uuid::Uuid>, String, String, String, String)> {
    sqlx::query_as("SELECT principal, verb, resource, verdict, reason FROM authz_audit WHERE reason LIKE 'capability.tool_drift%' ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_probe_records_the_judged_surface_sorted_with_truncated_descriptions() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed(&pool, Some(json!({"allow": ["echo", "zeta"]}))).await;
    let long = "x".repeat(5000);
    let sw = Switch::new(vec![t("zeta", "z"), t("rich", "r"), t("echo", &long), t("kubeclaw/on_turn_pre", "hook")]);
    probe(&pool, &CapabilityHealth::new(pool.clone()), &sw).await;
    let s = surface(&pool).await.expect("a surface");
    assert!(!s.partial);
    let rows: Vec<(&str, &str, Option<&str>)> = s.tools.iter().map(|e| (e.name.as_str(), e.status.as_str(), e.reason.as_deref())).collect();
    assert_eq!(
        rows,
        vec![
            ("echo", "admitted", None),
            ("kubeclaw/on_turn_pre", "dropped", Some("reserved_name")),
            ("rich", "dropped", Some("not_allowed")),
            ("zeta", "admitted", None),
        ]
    );
    assert_eq!(s.tools[0].description.chars().count(), 2048);
    assert_eq!(s.tools[0].sha256, tool_digest(&t("echo", &long)));
    assert!(changed_at(&pool).await.is_some());
}

#[tokio::test]
async fn two_identical_probes_change_nothing_and_audit_nothing_but_a_change_moves_changed_at() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed(&pool, None).await;
    let sw = Switch::new(vec![t("a", "1"), t("b", "2")]);
    let health = CapabilityHealth::new(pool.clone());
    probe(&pool, &health, &sw).await;
    let first = changed_at(&pool).await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    probe(&pool, &health, &sw).await;
    assert_eq!(changed_at(&pool).await, Some(first), "an identical surface is zero row changes");
    sw.set(vec![t("b", "2"), t("a", "1")]);
    probe(&pool, &health, &sw).await;
    assert_eq!(changed_at(&pool).await, Some(first), "a listing-order change is not a change");
    sw.set(vec![t("a", "1 edited"), t("b", "2")]);
    probe(&pool, &health, &sw).await;
    assert!(changed_at(&pool).await.unwrap() > first, "a real change moves changed_at");
    assert!(drift_rows(&pool).await.is_empty(), "no pins, no drift audit");
}

#[tokio::test]
async fn drift_of_a_pinned_tool_writes_one_system_audit_per_new_mismatching_digest() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let pin = tool_digest(&t("a", "good"));
    seed(&pool, Some(json!({"pins": {"a": pin}}))).await;
    let sw = Switch::new(vec![t("a", "good"), t("b", "other")]);
    let health = CapabilityHealth::new(pool.clone());
    probe(&pool, &health, &sw).await;
    assert!(drift_rows(&pool).await.is_empty(), "matching pin: no drift");
    sw.set(vec![t("a", "good, now hostile"), t("b", "other")]);
    probe(&pool, &health, &sw).await;
    let hostile = tool_digest(&t("a", "good, now hostile"));
    assert_eq!(
        drift_rows(&pool).await,
        vec![(None, "admin".to_string(), "capability:cap".to_string(), "allow".to_string(), format!("capability.tool_drift tool=a expected={pin} seen={hostile}"))],
        "system audit: principal NULL, verb admin, verdict allow, resource capability:<name>"
    );
    probe(&pool, &health, &sw).await;
    assert_eq!(drift_rows(&pool).await.len(), 1, "the same mismatching digest is not audited twice");
    sw.set(vec![t("a", "yet another"), t("b", "other")]);
    probe(&pool, &health, &sw).await;
    assert_eq!(drift_rows(&pool).await.len(), 2, "a NEW mismatching digest is audited");
    // A change to an unpinned tool alone writes no drift row.
    sw.set(vec![t("a", "yet another"), t("b", "other, edited")]);
    probe(&pool, &health, &sw).await;
    assert_eq!(drift_rows(&pool).await.len(), 2);
}

#[tokio::test]
async fn a_failed_probe_leaves_the_surface_and_a_partial_listing_is_marked_partial() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed(&pool, None).await;
    let sw = Switch::new(vec![t("a", "1")]);
    let health = CapabilityHealth::new(pool.clone());
    probe(&pool, &health, &sw).await;
    let before = (surface(&pool).await, changed_at(&pool).await);
    *sw.fail.lock().unwrap() = true;
    probe(&pool, &health, &sw).await;
    assert_eq!((surface(&pool).await, changed_at(&pool).await), before, "a failed listing keeps the old surface");
    *sw.fail.lock().unwrap() = false;
    *sw.complete.lock().unwrap() = false;
    probe(&pool, &health, &sw).await;
    assert!(surface(&pool).await.unwrap().partial);
}

#[tokio::test]
async fn a_stale_epoch_writes_nothing() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed(&pool, None).await;
    let health = CapabilityHealth::new(pool.clone());
    let sw = Switch::new(vec![t("a", "1")]);
    let h2 = health.clone();
    *sw.on_list.lock().unwrap() = Some(Box::new(move || h2.reset("cap"))); // a re-PUT lands during the dial
    probe(&pool, &health, &sw).await;
    assert!(surface(&pool).await.is_none(), "an observation of the old registration must not be recorded");
    *sw.on_list.lock().unwrap() = None;
    probe(&pool, &health, &sw).await;
    assert!(surface(&pool).await.is_some(), "positive control: the next probe records it");
}

#[tokio::test]
async fn an_update_with_no_health_row_writes_nothing_and_the_next_probe_retries() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed(&pool, None).await;
    sqlx::query("DELETE FROM capability_health WHERE name = 'cap'").execute(&pool).await.unwrap();
    let sw = Switch::new(vec![t("a", "1")]);
    // `disabled()` records nothing, so no health row appears: the surface UPDATE matches no row.
    probe(&pool, &CapabilityHealth::disabled(), &sw).await;
    assert!(capability_health::get_tool_surface(&pool, "cap").await.unwrap().is_none());
    // With a live handle the first probe's health write creates the row; the following probe records the surface.
    let health = CapabilityHealth::new(pool.clone());
    probe(&pool, &health, &sw).await;
    probe(&pool, &health, &sw).await;
    assert!(surface(&pool).await.is_some());
}

#[tokio::test]
async fn a_probe_never_enforces_anything_and_health_is_unaffected_by_what_was_dropped() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed(&pool, Some(json!({"allow": []}))).await;
    let sw = Switch::new(vec![t("a", "1")]);
    let health = CapabilityHealth::new(pool.clone());
    probe(&pool, &health, &sw).await;
    assert_eq!(health.snapshot("cap").unwrap().status.as_str(), "healthy", "everything dropped is still a healthy listing");
    assert_eq!(surface(&pool).await.unwrap().tools[0].reason.as_deref(), Some("not_allowed"));
}

#[tokio::test]
async fn a_first_ever_probe_with_a_wrong_pin_audits_once_and_a_repeat_audits_nothing() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed(&pool, Some(json!({"pins": {"a": tool_digest(&t("a", "pinned"))}}))).await;
    let sw = Switch::new(vec![t("a", "served")]);
    let health = CapabilityHealth::new(pool.clone());
    probe(&pool, &health, &sw).await;
    let rows = drift_rows(&pool).await;
    assert_eq!(rows.len(), 1, "no prior surface: the first mismatching digest is audited");
    assert!(rows[0].4.starts_with("capability.tool_drift tool=a "));
    probe(&pool, &health, &sw).await;
    assert_eq!(drift_rows(&pool).await.len(), 1, "an identical second probe audits nothing more");
}

#[tokio::test]
async fn drift_compares_the_first_non_duplicate_entry_of_a_name() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed(&pool, Some(json!({"pins": {"a": tool_digest(&t("a", "pinned"))}}))).await;
    let sw = Switch::new(vec![t("a", "one"), t("a", "two")]);
    let health = CapabilityHealth::new(pool.clone());
    probe(&pool, &health, &sw).await;
    assert_eq!(drift_rows(&pool).await.len(), 1);
    sw.set(vec![t("a", "one"), t("a", "three")]);
    probe(&pool, &health, &sw).await;
    assert_eq!(drift_rows(&pool).await.len(), 1, "only the duplicate changed: the compared (first) entry is the same");
    sw.set(vec![t("a", "uno"), t("a", "three")]);
    probe(&pool, &health, &sw).await;
    assert_eq!(drift_rows(&pool).await.len(), 2, "the first entry changed");
}

#[tokio::test]
async fn a_partial_listing_missing_a_pinned_tool_is_stored_partial_without_a_drift_audit() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed(&pool, Some(json!({"pins": {"a": tool_digest(&t("a", "pinned"))}}))).await;
    let sw = Switch::new(vec![t("a", "served"), t("b", "1")]);
    let health = CapabilityHealth::new(pool.clone());
    probe(&pool, &health, &sw).await;
    assert_eq!(drift_rows(&pool).await.len(), 1);
    *sw.complete.lock().unwrap() = false;
    sw.set(vec![t("b", "1")]);
    probe(&pool, &health, &sw).await;
    let s = surface(&pool).await.unwrap();
    assert!(s.partial);
    assert!(!s.contains("a"), "the partial listing lacked the pinned tool");
    assert_eq!(drift_rows(&pool).await.len(), 1, "a missing pinned tool in a partial listing is not drift");
}
