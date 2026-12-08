//! Tool output rule storage (docs/specs/2026-11-29-v2-tool-output-rules.md 6.1, 6.2): CRUD, the CHECKs, the 100-rule limit
//! under concurrent writers, and the fingerprint.
use kubeclaw_store::tool_output_rule::{self as rules, Matcher, NewRule, PutResult};
use sqlx::PgPool;

fn rule(name: &str) -> NewRule {
    NewRule {
        name: name.to_string(),
        matcher: Matcher { kind: "literal".into(), value: "hunter2".into() },
        action: "redact".into(),
        tools: vec!["echo__lookup".into()],
        label: None,
        rich: "keep".into(),
        enabled: true,
        apply_to_nested: false,
    }
}

#[tokio::test]
async fn crud_round_trip() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    assert!(rules::list(&pool).await.unwrap().is_empty());
    assert!(rules::get(&pool, "b").await.unwrap().is_none());
    let PutResult::Created(b) = rules::put(&pool, &rule("b")).await.unwrap() else { panic!("expected Created") };
    assert_eq!((b.name.as_str(), b.matcher.value.as_str(), b.rich.as_str(), b.enabled), ("b", "hunter2", "keep", true));
    let PutResult::Created(_) = rules::put(&pool, &rule("a")).await.unwrap() else { panic!() };
    let mut changed = rule("b");
    changed.action = "withhold".into();
    let PutResult::Updated { rule: updated, changed: fields } = rules::put(&pool, &changed).await.unwrap() else {
        panic!("expected Updated")
    };
    assert_eq!(fields, ["action"]);
    assert_eq!(updated.action, "withhold");
    assert_eq!(updated.created_at, b.created_at);
    assert!(updated.updated_at > b.updated_at);
    let mut many = rule("b");
    many.action = "withhold".into();
    many.matcher = Matcher { kind: "regex".into(), value: "x+".into() };
    many.tools = vec!["a".into(), "b".into()];
    many.label = Some("Key".into());
    many.rich = "drop".into();
    many.enabled = false;
    let PutResult::Updated { changed: fields, .. } = rules::put(&pool, &many).await.unwrap() else { panic!() };
    assert_eq!(fields, ["matcher", "tools", "label", "rich", "enabled"]);
    let PutResult::Updated { changed: fields, .. } = rules::put(&pool, &many).await.unwrap() else { panic!() };
    assert!(fields.is_empty());
    assert_eq!(rules::get(&pool, "b").await.unwrap().unwrap().label.as_deref(), Some("Key"));
    let names: Vec<String> = rules::list(&pool).await.unwrap().into_iter().map(|r| r.name).collect();
    assert_eq!(names, ["a", "b"]);
    assert!(rules::delete(&pool, "a").await.unwrap());
    assert!(!rules::delete(&pool, "a").await.unwrap());
}

async fn insert_raw(
    pool: &PgPool,
    name: &str,
    kind: &str,
    value: &str,
    action: &str,
    tools: &[String],
    label: Option<&str>,
    rich: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO tool_output_rule (name, matcher_kind, matcher_value, action, tools, label, rich) \
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(name)
    .bind(kind)
    .bind(value)
    .bind(action)
    .bind(tools)
    .bind(label)
    .bind(rich)
    .execute(pool)
    .await
    .map(|_| ())
}

#[tokio::test]
async fn checks_reject_bad_rows() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let ok_tools = vec!["t".to_string()];
    macro_rules! ins {
        ($($a:expr),+) => {
            insert_raw(&pool, $($a),+)
        };
    }
    ins!("good", "literal", "v", "redact", &ok_tools, Some("A b_c-1"), "keep").await.unwrap();
    for bad in ["", "Upper", "has space", "dot.name", &"n".repeat(65)] {
        assert!(ins!(bad, "literal", "v", "redact", &ok_tools, None, "keep").await.is_err(), "name {bad:?}");
    }
    ins!(&"n".repeat(64), "literal", "v", "redact", &ok_tools, None, "keep").await.unwrap();
    assert!(ins!("e1", "literal", "", "redact", &ok_tools, None, "keep").await.is_err(), "empty value");
    assert!(ins!("e2", "literal", &"v".repeat(1025), "redact", &ok_tools, None, "keep").await.is_err(), "1025 bytes");
    ins!("e3", "literal", &"v".repeat(1024), "redact", &ok_tools, None, "keep").await.unwrap();
    // The limit is in bytes: 512 two-byte characters are 1024 bytes and pass, one more byte fails.
    ins!("e4", "literal", &"é".repeat(512), "redact", &ok_tools, None, "keep").await.unwrap();
    assert!(ins!("e5", "literal", &format!("{}a", "é".repeat(512)), "redact", &ok_tools, None, "keep").await.is_err(), "1025 bytes");
    assert!(ins!("e6", "glob", "v", "redact", &ok_tools, None, "keep").await.is_err(), "kind");
    assert!(ins!("e7", "literal", "v", "mask", &ok_tools, None, "keep").await.is_err(), "action");
    assert!(ins!("e8", "literal", "v", "redact", &[], None, "keep").await.is_err(), "empty tools");
    let many: Vec<String> = (0..65).map(|i| format!("t{i}")).collect();
    assert!(ins!("e9", "literal", "v", "redact", &many, None, "keep").await.is_err(), "65 tools");
    ins!("e10", "literal", "v", "redact", &many[..64], None, "keep").await.unwrap();
    assert!(ins!("e11", "literal", "v", "redact", &ok_tools, Some(&"l".repeat(41)), "keep").await.is_err(), "41-char label");
    ins!("e12", "literal", "v", "redact", &ok_tools, Some(&"l".repeat(40)), "keep").await.unwrap();
    assert!(ins!("e13", "literal", "v", "redact", &ok_tools, Some(""), "keep").await.is_err(), "empty label");
    assert!(ins!("e14", "literal", "v", "redact", &ok_tools, Some("bad!"), "keep").await.is_err(), "label charset");
    assert!(ins!("e15", "literal", "v", "redact", &ok_tools, None, "maybe").await.is_err(), "rich");
}

#[tokio::test]
async fn hundred_rule_limit_under_concurrent_puts() {
    let (pool, _g) =
        kubeclaw_test_support::fresh_db_with(sqlx::postgres::PgPoolOptions::new().max_connections(16)).await;
    for i in 0..95 {
        assert!(matches!(rules::put(&pool, &rule(&format!("r{i:03}"))).await.unwrap(), PutResult::Created(_)));
    }
    // Ten writers contend for the last five slots: without the advisory lock each would see a count below 100.
    let race: Vec<NewRule> = (0..10).map(|i| rule(&format!("c{i}"))).collect();
    let results: Vec<PutResult> = futures::future::join_all(race.iter().map(|r| rules::put(&pool, r)))
        .await
        .into_iter()
        .map(|r| r.unwrap())
        .collect();
    let created = results.iter().filter(|r| matches!(r, PutResult::Created(_))).count();
    let too_many = results.iter().filter(|r| matches!(r, PutResult::TooMany)).count();
    assert_eq!((created, too_many), (5, 5));
    assert_eq!(rules::list(&pool).await.unwrap().len(), 100);
    let mut disabled = rule("r000");
    disabled.enabled = false;
    assert!(matches!(rules::put(&pool, &disabled).await.unwrap(), PutResult::Updated { .. }));
    let extra: Vec<NewRule> = (0..8).map(|i| rule(&format!("x{i}"))).collect();
    for r in futures::future::join_all(extra.iter().map(|r| rules::put(&pool, r))).await {
        assert!(matches!(r.unwrap(), PutResult::TooMany), "disabled rules count toward the limit");
    }
    let PutResult::Updated { changed, .. } = rules::put(&pool, &rule("r050")).await.unwrap() else { panic!() };
    assert!(changed.is_empty());
    assert_eq!(rules::list(&pool).await.unwrap().len(), 100);
}

#[tokio::test]
async fn fingerprint_changes_on_update_delete_and_direct_edit() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    assert_eq!(rules::fingerprint(&pool).await.unwrap(), "");
    rules::put(&pool, &rule("a")).await.unwrap();
    let f1 = rules::fingerprint(&pool).await.unwrap();
    assert_eq!(f1.len(), 32);
    assert_eq!(rules::fingerprint(&pool).await.unwrap(), f1, "stable without change");
    rules::put(&pool, &rule("b")).await.unwrap();
    let f2 = rules::fingerprint(&pool).await.unwrap();
    assert_ne!(f2, f1);
    let mut changed = rule("b");
    changed.action = "withhold".into();
    rules::put(&pool, &changed).await.unwrap();
    let f3 = rules::fingerprint(&pool).await.unwrap();
    assert_ne!(f3, f2);
    sqlx::query("UPDATE tool_output_rule SET enabled = false WHERE name = 'a'").execute(&pool).await.unwrap();
    let f4 = rules::fingerprint(&pool).await.unwrap();
    assert_ne!(f4, f3, "a direct edit");
    assert!(rules::delete(&pool, "b").await.unwrap());
    let f5 = rules::fingerprint(&pool).await.unwrap();
    assert_ne!(f5, f4);
    assert!(rules::delete(&pool, "a").await.unwrap());
    assert_eq!(rules::fingerprint(&pool).await.unwrap(), "");
}

#[tokio::test]
async fn rule_apply_to_nested_round_trips_and_defaults_false() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let PutResult::Created(a) = rules::put(&pool, &rule("a")).await.unwrap() else { panic!("expected Created") };
    assert!(!a.apply_to_nested, "a rule that does not say so is model-only");
    let mut on = rule("a");
    on.apply_to_nested = true;
    let PutResult::Updated { rule: stored, changed } = rules::put(&pool, &on).await.unwrap() else { panic!("expected Updated") };
    assert!(stored.apply_to_nested);
    assert_eq!(changed, ["apply_to_nested"]);
    assert!(rules::get(&pool, "a").await.unwrap().unwrap().apply_to_nested);
    assert!(rules::list(&pool).await.unwrap()[0].apply_to_nested);
    // A direct INSERT without the column takes the database default.
    sqlx::query("INSERT INTO tool_output_rule (name, matcher_kind, matcher_value, action, tools) VALUES ('raw', 'literal', 'x', 'redact', '{*}')")
        .execute(&pool)
        .await
        .unwrap();
    assert!(!rules::get(&pool, "raw").await.unwrap().unwrap().apply_to_nested);
}
