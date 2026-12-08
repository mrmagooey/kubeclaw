//! The rule snapshot against a real database (docs/specs/2026-11-29-v2-tool-output-rules.md 7.5): reload serialization, a failed
//! refresh, the periodic refresher and an uncompilable stored rule.

use std::time::{Duration, Instant};

use kubeclaw_coordinator::output_rules::{Filtered, OutputRules, Shape, WITHHELD};
use kubeclaw_store::tool_output_rule::{self as store, Matcher, NewRule};
use serde_json::Value;
use sqlx::PgPool;

fn new_rule(name: &str, value: &str, tools: &[&str]) -> NewRule {
    NewRule {
        name: name.to_string(),
        matcher: Matcher { kind: "literal".into(), value: value.to_string() },
        action: "redact".into(),
        tools: tools.iter().map(|t| t.to_string()).collect(),
        label: None,
        rich: "keep".into(),
        enabled: true,
        apply_to_nested: false,
    }
}

async fn insert_raw(pool: &PgPool, name: &str, kind: &str, value: &str, tools: &[Option<&str>]) {
    sqlx::query(
        "INSERT INTO tool_output_rule (name, matcher_kind, matcher_value, action, tools, rich) VALUES ($1, $2, $3, 'redact', $4, 'keep')",
    )
    .bind(name)
    .bind(kind)
    .bind(value)
    .bind(tools)
    .execute(pool)
    .await
    .unwrap();
}

async fn run(rules: &OutputRules, text: &str, tool: &str) -> (Filtered, String) {
    let a = rules.apply(Value::String(text.to_string()), Shape::Plain, Some(tool)).await;
    (a.filtered, a.value.as_str().unwrap().to_string())
}

async fn until<F: FnMut() -> bool>(limit: Duration, mut done: F) -> bool {
    let end = Instant::now() + limit;
    while Instant::now() < end {
        if done() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    done()
}

#[tokio::test]
async fn reload_is_serialized_and_last_read_wins() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    store::put(&pool, &new_rule("a", "ONE", &["t"])).await.unwrap();
    let rules = OutputRules::load(&pool, Duration::from_secs(2)).await.unwrap();
    assert_eq!(run(&rules, "ONE TWO", "t").await.1, "[redacted] TWO");
    // Two reloads race around a write; the final snapshot reflects the last committed state, never the older read.
    let (r1, r2) = (rules.clone(), rules.clone());
    let (p1, p2) = (pool.clone(), pool.clone());
    let first = tokio::spawn(async move { r1.reload(&p1).await });
    store::put(&pool, &new_rule("a", "TWO", &["t"])).await.unwrap();
    let second = tokio::spawn(async move { r2.reload(&p2).await });
    first.await.unwrap().unwrap();
    second.await.unwrap().unwrap();
    assert_eq!(run(&rules, "ONE TWO", "t").await.1, "ONE [redacted]");
    // A reload after the last write is the last read.
    store::put(&pool, &new_rule("a", "ONE", &["t"])).await.unwrap();
    rules.reload(&pool).await.unwrap();
    assert_eq!(run(&rules, "ONE TWO", "t").await.1, "[redacted] TWO");
}

#[tokio::test]
async fn failed_refresh_keeps_the_snapshot() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    store::put(&pool, &new_rule("a", "SECRET", &["t"])).await.unwrap();
    let rules = OutputRules::load(&pool, Duration::from_secs(2)).await.unwrap();
    let generation = rules.generation();
    pool.close().await;
    assert!(rules.reload(&pool).await.is_err());
    assert_eq!(rules.generation(), generation);
    assert_eq!(run(&rules, "a SECRET b", "t").await, (Filtered::Redacted, "a [redacted] b".to_string()));
}

#[tokio::test]
async fn direct_insert_applies_within_the_refresh() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let rules = OutputRules::load(&pool, Duration::from_secs(2)).await.unwrap();
    rules.spawn_refresher(pool.clone(), Duration::from_millis(200));
    assert_eq!(run(&rules, "SECRET", "t").await.0, Filtered::None);
    insert_raw(&pool, "direct", "literal", "SECRET", &[Some("t")]).await;
    let rules2 = rules.clone();
    let applied = async {
        let end = Instant::now() + Duration::from_secs(1);
        while Instant::now() < end {
            if run(&rules2, "SECRET", "t").await.0 == Filtered::Redacted {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        false
    }
    .await;
    assert!(applied, "a direct INSERT applies within the refresh");
    // An unchanged fingerprint installs nothing.
    let generation = rules.generation();
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(rules.generation(), generation);
    // A direct DELETE stops applying.
    sqlx::query("DELETE FROM tool_output_rule WHERE name = 'direct'").execute(&pool).await.unwrap();
    assert!(until(Duration::from_secs(1), || rules.generation() > generation).await);
    assert_eq!(run(&rules, "SECRET", "t").await.0, Filtered::None);
}

#[tokio::test]
async fn failed_refreshes_are_counted_and_keep_the_rules() {
    use kubeclaw_coordinator::output_rules::metrics;
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    store::put(&pool, &new_rule("a", "SECRET", &["t"])).await.unwrap();
    let rules = OutputRules::load(&pool, Duration::from_secs(2)).await.unwrap();
    rules.spawn_refresher(pool.clone(), Duration::from_millis(30));
    // Healthy ticks (nothing changed) count nothing: the other tests of this binary never fail a refresh.
    tokio::time::sleep(Duration::from_millis(150)).await;
    let healthy = metrics::refresh_failures_total();
    pool.close().await;
    // Four failed ticks pass the error threshold; the counter is one per failed refresh.
    assert!(until(Duration::from_secs(3), || metrics::refresh_failures_total() >= healthy + 4).await, "{}", metrics::refresh_failures_total());
    assert_eq!(run(&rules, "a SECRET b", "t").await, (Filtered::Redacted, "a [redacted] b".to_string()), "the last good rules stay");
    let text = metrics::render();
    assert!(text.contains("# TYPE kubeclaw_tool_output_rule_refresh_failures_total counter\n"), "{text}");
    assert!(text.lines().any(|l| l.starts_with("kubeclaw_tool_output_rule_refresh_failures_total ") && !l.contains('{')), "no labels: {text}");
}

#[tokio::test]
async fn refresher_stops_when_the_handle_is_dropped() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let rules = OutputRules::load(&pool, Duration::from_secs(2)).await.unwrap();
    let weak = std::sync::Arc::downgrade(&rules);
    rules.spawn_refresher(pool.clone(), Duration::from_millis(50));
    drop(rules);
    assert!(until(Duration::from_secs(1), || weak.upgrade().is_none()).await, "the refresher holds no strong reference");
}

#[tokio::test]
async fn snapshot_uncompilable_stored_rule_withholds() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_raw(&pool, "broken", "regex", "(unclosed", &[Some("T")]).await;
    store::put(&pool, &new_rule("fine", "SECRET", &["U"])).await.unwrap();
    let before = kubeclaw_coordinator::output_rules::metrics::build_errors_total();
    let rules = OutputRules::load(&pool, Duration::from_secs(2)).await.unwrap();
    assert!(kubeclaw_coordinator::output_rules::metrics::build_errors_total() > before);
    assert!(rules.generation() >= 1, "the snapshot is installed");
    let (filtered, text) = run(&rules, "perfectly harmless text", "T").await;
    assert_eq!((filtered, text.as_str()), (Filtered::Withheld, WITHHELD));
    assert_eq!(run(&rules, "x", "T").await.0, Filtered::Withheld);
    // Other tools are unaffected.
    assert_eq!(run(&rules, "perfectly harmless text", "V").await.0, Filtered::None);
    assert_eq!(run(&rules, "a SECRET b", "U").await, (Filtered::Redacted, "a [redacted] b".to_string()));
}

#[tokio::test]
async fn snapshot_tolerates_null_and_empty_tool_elements() {
    // The CHECK on `tools` lets a NULL or empty element through a direct INSERT; the stored rule is invalid, so the tools it does
    // name are withheld and the snapshot still builds.
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_raw(&pool, "nulls", "literal", "SECRET", &[Some("T"), None]).await;
    insert_raw(&pool, "empties", "literal", "SECRET", &[Some("U"), Some("")]).await;
    let rules = OutputRules::load(&pool, Duration::from_secs(2)).await.unwrap();
    assert_eq!(run(&rules, "harmless", "T").await.0, Filtered::Withheld);
    assert_eq!(run(&rules, "harmless", "U").await.0, Filtered::Withheld);
    assert_eq!(run(&rules, "harmless", "V").await.0, Filtered::None);
}

#[tokio::test]
async fn load_fails_when_the_database_is_unreadable() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    pool.close().await;
    assert!(OutputRules::load(&pool, Duration::from_secs(2)).await.is_err());
}
