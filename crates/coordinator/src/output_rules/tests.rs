//! Engine and result-shaping tests (docs/specs/2026-11-29-v2-tool-output-rules.md 14).

use std::time::{Duration, Instant};

use chrono::Utc;
use kubeclaw_store::tool_output_rule::{Matcher, ToolOutputRule};
use serde_json::{json, Value};

use super::*;

fn rule(name: &str, kind: &str, value: &str, action: &str, tools: &[&str], label: Option<&str>, rich: &str) -> ToolOutputRule {
    ToolOutputRule {
        name: name.to_string(),
        matcher: Matcher { kind: kind.to_string(), value: value.to_string() },
        action: action.to_string(),
        tools: tools.iter().map(|t| t.to_string()).collect(),
        label: label.map(str::to_string),
        rich: rich.to_string(),
        enabled: true,
        apply_to_nested: false,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }
}

fn lit(name: &str, value: &str, label: Option<&str>) -> ToolOutputRule {
    rule(name, "literal", value, "redact", &["*"], label, "keep")
}

fn re(name: &str, value: &str, label: Option<&str>) -> ToolOutputRule {
    rule(name, "regex", value, "redact", &["*"], label, "keep")
}

fn handle(rows: Vec<ToolOutputRule>) -> Arc<OutputRules> {
    let rules = OutputRules::empty();
    rules.install_rows(rows);
    rules
}

async fn plain(rules: &OutputRules, text: &str) -> Applied {
    rules.apply(Value::String(text.to_string()), Shape::Plain, Some("t")).await
}

fn text(a: &Applied) -> &str {
    a.value.as_str().expect("a plain string")
}

fn mcp(blocks: Value) -> Value {
    json!({"content": blocks, "isError": false})
}

#[tokio::test]
async fn literal_and_regex_hits() {
    let rules = handle(vec![lit("l", "hunter2", None), re("r", "sk-[a-z0-9]{6}", Some("Key"))]);
    let a = plain(&rules, "pw hunter2 and sk-abc123 here").await;
    assert_eq!(text(&a), "pw [redacted] and [redacted: Key] here");
    assert_eq!(a.filtered, Filtered::Redacted);
    assert_eq!(a.hits, vec![Hit { rule: "l".into(), withhold: false }, Hit { rule: "r".into(), withhold: false }]);
    assert!(!a.overrun);
    let clean = plain(&rules, "nothing to see").await;
    assert_eq!(clean.filtered, Filtered::None);
    assert!(clean.hits.is_empty());
}

#[tokio::test]
async fn case_sensitive_and_inline_flag() {
    let rules = handle(vec![lit("l", "Secret", None), re("r", "(?i)token", None)]);
    let a = plain(&rules, "secret Secret TOKEN Token").await;
    assert_eq!(text(&a), "secret [redacted] [redacted] [redacted]");
}

#[tokio::test]
async fn literal_metacharacters_are_literal() {
    let rules = handle(vec![lit("l", "a.b(c)+[x]", None)]);
    let a = plain(&rules, "a.b(c)+[x] aXb(c)+[x] abcc").await;
    assert_eq!(text(&a), "[redacted] aXb(c)+[x] abcc");
}

#[tokio::test]
async fn overlapping_touching_nested_spans_merge_to_one_marker() {
    // Overlapping: "abcd" and "cdef" over "xxabcdefyy".
    let rules = handle(vec![lit("a", "abcd", Some("A")), lit("b", "cdef", Some("B"))]);
    assert_eq!(text(&plain(&rules, "xxabcdefyy").await), "xx[redacted: A]yy");
    // Touching: "ab" then "cd".
    let rules = handle(vec![lit("a", "ab", Some("A")), lit("b", "cd", Some("B"))]);
    assert_eq!(text(&plain(&rules, "xabcdy").await), "x[redacted: A]y");
    // The later-starting span's label never wins even when listed first by name.
    let rules = handle(vec![lit("a", "cd", Some("A")), lit("b", "ab", Some("B"))]);
    assert_eq!(text(&plain(&rules, "xabcdy").await), "x[redacted: B]y");
    // Nested: the outer span starts first.
    let rules = handle(vec![lit("a", "cd", Some("A")), lit("b", "abcdef", Some("B"))]);
    assert_eq!(text(&plain(&rules, "xabcdefy").await), "x[redacted: B]y");
    // Same start: the longer span supplies the label.
    let rules = handle(vec![lit("a", "ab", Some("A")), lit("b", "abcd", Some("B"))]);
    assert_eq!(text(&plain(&rules, "xabcdy").await), "x[redacted: B]y");
    // Same start and length: rule name order.
    let rules = handle(vec![lit("zz", "ab", Some("Z")), re("aa", "ab", Some("A"))]);
    assert_eq!(text(&plain(&rules, "xaby").await), "x[redacted: A]y");
}

#[tokio::test]
async fn markers_are_never_rematched() {
    let rules = handle(vec![lit("a", "secret", None), lit("b", "redacted", None)]);
    // `b` matches the original word, never the marker `a` produced.
    assert_eq!(text(&plain(&rules, "secret redacted").await), "[redacted] [redacted]");
    assert_eq!(text(&plain(&rules, "secret").await), "[redacted]");
    let rules = handle(vec![lit("a", "secret", Some("redacted")), re("b", r"\[redacted\]", None)]);
    assert_eq!(text(&plain(&rules, "secret").await), "[redacted: redacted]");
}

#[tokio::test]
async fn replacement_is_independent_of_rule_order() {
    let rows = || vec![lit("a", "abc", Some("A")), re("b", "b[cd]e", Some("B")), lit("c", "xyz", None), re("d", "[0-9]{3}", None)];
    let mut reversed = rows();
    reversed.reverse();
    let (one, two) = (handle(rows()), handle(reversed));
    for input in ["abcde 123 xyz", "zabcdexyz4567", "xyzabc", "no hit"] {
        let (a, b) = (plain(&one, input).await, plain(&two, input).await);
        assert_eq!(text(&a), text(&b), "{input}");
    }
}

#[tokio::test]
async fn utf8_boundaries() {
    let rules = handle(vec![lit("l", "é", None), re("r", "日", Some("Cjk"))]);
    assert_eq!(text(&plain(&rules, "aéb").await), "a[redacted]b");
    assert_eq!(text(&plain(&rules, "éé").await), "[redacted]");
    assert_eq!(text(&plain(&rules, "x日y日本").await), "x[redacted: Cjk]y[redacted: Cjk]本");
    let rules = handle(vec![re("r", r"\p{L}", None)]);
    let a = plain(&rules, "日本語").await;
    assert_eq!(text(&a), "[redacted]");
    assert!(String::from_utf8(text(&a).as_bytes().to_vec()).is_ok());
    let rules = handle(vec![lit("l", "語", None)]);
    assert_eq!(text(&plain(&rules, "日本語語日").await), "日本[redacted]日");
}

#[tokio::test]
async fn each_text_unit_is_scanned_once() {
    let rules = handle(vec![re("hit", "needle[0-9]", None), re("miss", "absent[0-9]", None), lit("lit", "zzz", None)]);
    let value = mcp(json!([{"type": "text", "text": "a needle7 b"}, {"type": "text", "text": "clean text"}]));
    let a = rules.apply(value, Shape::McpResult, Some("t")).await;
    assert_eq!(a.filtered, Filtered::Redacted);
    // Detection: the set and the automaton once per unit; spans only for the one regex that hit.
    assert_eq!(rules.scan_counts(), (2, 2, 1));
}

#[tokio::test]
async fn no_hit_returns_input_untouched() {
    let rules = handle(vec![re("r", "needle[0-9]", None)]);
    let s = "a long enough text without the secret shape".to_string();
    let ptr = s.as_ptr();
    let a = rules.apply(Value::String(s), Shape::Plain, Some("t")).await;
    assert_eq!(a.filtered, Filtered::None);
    assert_eq!(text(&a).as_ptr(), ptr, "the same allocation comes back");
    let value = mcp(json!([{"type": "text", "text": "no hit here at all"}, {"type": "image", "data": "x"}]));
    let ptr = value["content"][0]["text"].as_str().unwrap().as_ptr();
    let a = rules.apply(value.clone(), Shape::McpResult, Some("t")).await;
    assert_eq!(a.value, value);
    let moved = rules.apply(value, Shape::McpResult, Some("t")).await;
    assert_eq!(moved.value["content"][0]["text"].as_str().unwrap().as_ptr(), ptr, "the same block text comes back");
}

#[tokio::test]
async fn applicability_by_tool() {
    let rules = handle(vec![
        rule("x_only", "literal", "AAA", "redact", &["X"], None, "keep"),
        rule("all", "literal", "BBB", "redact", &["*"], None, "keep"),
    ]);
    let run = |tool: Option<&'static str>| {
        let rules = rules.clone();
        async move { rules.apply(Value::String("AAA BBB".into()), Shape::Plain, tool).await }
    };
    assert_eq!(text(&run(Some("X")).await), "[redacted] [redacted]");
    assert_eq!(text(&run(Some("Y")).await), "AAA [redacted]");
    let none = run(None).await;
    assert_eq!(text(&none), "AAA [redacted]");
    assert_eq!(none.hits, vec![Hit { rule: "all".into(), withhold: false }]);
    // Only a rule for X exists: another tool is not scanned or counted.
    let only_x = handle(vec![rule("x_only", "literal", "AAA", "redact", &["X"], None, "keep")]);
    let a = only_x.apply(Value::String("AAA".into()), Shape::Plain, Some("Y")).await;
    assert_eq!((text(&a), a.filtered), ("AAA", Filtered::None));
    assert_eq!(only_x.scan_counts(), (0, 0, 0));
    assert!(only_x.rule_hits().is_empty());
}

#[tokio::test]
async fn shaping_redact_keeps_non_text_blocks_and_is_error() {
    let rules = handle(vec![lit("l", "SECRET", None)]);
    let value = json!({"content": [
        {"type": "text", "text": "has SECRET"},
        {"type": "image", "data": "SECRET", "mimeType": "image/png"},
        {"type": "text", "text": "clean"},
    ], "isError": true});
    let a = rules.apply(value, Shape::McpResult, Some("t")).await;
    assert_eq!(a.filtered, Filtered::Redacted);
    assert!(!a.dropped_rich);
    assert_eq!(
        a.value,
        json!({"content": [
            {"type": "text", "text": "has [redacted]"},
            {"type": "image", "data": "SECRET", "mimeType": "image/png"},
            {"type": "text", "text": "clean"},
        ], "isError": true})
    );
}

#[tokio::test]
async fn shaping_rich_drop_removes_non_text_blocks() {
    let rules = handle(vec![rule("l", "literal", "SECRET", "redact", &["*"], None, "drop")]);
    let value = mcp(json!([{"type": "text", "text": "SECRET"}, {"type": "image", "data": "x"}, {"type": "resource", "resource": {}}]));
    let a = rules.apply(value, Shape::McpResult, Some("t")).await;
    assert_eq!(a.value, json!({"content": [{"type": "text", "text": "[redacted]"}], "isError": false}));
    assert!(a.dropped_rich);
    // Nothing to drop: not reported.
    let a = rules.apply(mcp(json!([{"type": "text", "text": "SECRET"}])), Shape::McpResult, Some("t")).await;
    assert!(!a.dropped_rich);
    // A rule that did not hit never drops.
    let a = rules.apply(mcp(json!([{"type": "text", "text": "fine"}, {"type": "image", "data": "x"}])), Shape::McpResult, Some("t")).await;
    assert_eq!(a.filtered, Filtered::None);
    assert!(!a.dropped_rich);
    assert_eq!(a.value["content"].as_array().unwrap().len(), 2);
}

fn text_resource(text: &str) -> Value {
    json!({"type": "resource", "resource": {"uri": "file:///a.txt", "mimeType": "text/plain", "text": text}})
}

#[tokio::test]
async fn text_resource_is_redacted_in_place_and_keeps_its_metadata() {
    let rules = handle(vec![lit("l", "SECRET", None)]);
    let a = rules.apply(mcp(json!([text_resource("has SECRET inside")])), Shape::McpResult, Some("t")).await;
    assert_eq!(a.filtered, Filtered::Redacted);
    assert_eq!(a.value, mcp(json!([text_resource("has [redacted] inside")])));
}

#[tokio::test]
async fn text_resource_hit_withholds() {
    let rules = handle(vec![rule("w", "literal", "SECRET", "withhold", &["*"], None, "keep")]);
    let a = rules.apply(mcp(json!([{"type": "text", "text": "fine"}, text_resource("SECRET")])), Shape::McpResult, Some("t")).await;
    assert_eq!(a.filtered, Filtered::Withheld);
    assert_eq!(a.value, super::apply::withheld_value(Shape::McpResult));
}

#[tokio::test]
async fn text_resource_survives_rich_drop() {
    let rules = handle(vec![rule("l", "literal", "SECRET", "redact", &["*"], None, "drop")]);
    let value = mcp(json!([
        text_resource("SECRET"),
        {"type": "image", "data": "x"},
        {"type": "resource", "resource": {"uri": "file:///b", "mimeType": "image/png", "blob": "SECRET"}},
        {"type": "resource_link", "uri": "https://example.com/a"},
    ]));
    let a = rules.apply(value, Shape::McpResult, Some("t")).await;
    assert_eq!(a.value, mcp(json!([text_resource("[redacted]")])));
    assert!(a.dropped_rich);
}

#[tokio::test]
async fn blob_resource_is_not_scanned() {
    let rules = handle(vec![lit("l", "SECRET", None)]);
    let blob = json!({"type": "resource", "resource": {"uri": "file:///b", "mimeType": "image/png", "blob": "SECRET"}});
    let a = rules.apply(mcp(json!([blob.clone()])), Shape::McpResult, Some("t")).await;
    assert_eq!(a.filtered, Filtered::None);
    assert_eq!(a.value, mcp(json!([blob])));
}

#[tokio::test]
async fn resource_link_uri_and_title_are_scanned() {
    let rules = handle(vec![lit("l", "SECRET", None)]);
    let link = json!({"type": "resource_link", "uri": "https://example.com/SECRET", "title": "t SECRET", "name": "n SECRET"});
    let a = rules.apply(mcp(json!([link])), Shape::McpResult, Some("t")).await;
    assert_eq!(a.filtered, Filtered::Redacted);
    assert_eq!(
        a.value,
        mcp(json!([{"type": "resource_link", "uri": "https://example.com/[redacted]", "title": "t [redacted]", "name": "n [redacted]"}]))
    );
    let w = handle(vec![rule("w", "literal", "SECRET", "withhold", &["*"], None, "keep")]);
    let link = json!({"type": "resource_link", "uri": "https://example.com/SECRET"});
    let a = w.apply(mcp(json!([link])), Shape::McpResult, Some("t")).await;
    assert_eq!(a.filtered, Filtered::Withheld);
}

#[tokio::test]
async fn shaping_withhold_forms_per_shape() {
    let rules = handle(vec![rule("w", "literal", "SECRET", "withhold", &["*"], None, "keep")]);
    let a = rules
        .apply(json!({"content": [{"type": "text", "text": "SECRET"}, {"type": "image", "data": "x"}], "isError": false, "extra": 1}), Shape::McpResult, Some("t"))
        .await;
    assert_eq!(a.filtered, Filtered::Withheld);
    assert_eq!(a.value, json!({"content": [{"type": "text", "text": WITHHELD}], "isError": true}));
    assert_eq!(a.hits, vec![Hit { rule: "w".into(), withhold: true }]);
    assert!(!a.overrun);
    let a = rules.apply(json!([{"type": "text", "text": "SECRET"}, {"type": "image", "data": "x"}]), Shape::Blocks, Some("t")).await;
    assert_eq!(a.value, json!([{"type": "text", "text": WITHHELD}]));
    let a = rules.apply(Value::String("a SECRET b".into()), Shape::Plain, Some("t")).await;
    assert_eq!(a.value, Value::String(WITHHELD.into()));
}

#[tokio::test]
async fn shaping_blocks_shape_and_no_empty_text_block() {
    let rules = handle(vec![lit("l", "SECRET", None)]);
    let a = rules.apply(json!([{"type": "text", "text": "SECRET"}, {"type": "text", "text": ""}]), Shape::Blocks, Some("t")).await;
    assert_eq!(a.value, json!([{"type": "text", "text": "[redacted]"}, {"type": "text", "text": ""}]));
    // A redacted unit is never empty.
    for block in a.value.as_array().unwrap().iter().take(1) {
        assert!(!block["text"].as_str().unwrap().is_empty());
    }
    // Blocks that are not text blocks (no string text) are never scanned.
    let a = rules.apply(json!([{"type": "text", "text": 5}, "SECRET", {"type": "other", "text": "SECRET"}]), Shape::Blocks, Some("t")).await;
    assert_eq!(a.filtered, Filtered::None);
}

#[tokio::test]
async fn withheld_text_names_nothing() {
    let rules = handle(vec![rule("very_secret_rule_name", "literal", "TOPSECRETVALUE", "withhold", &["my__tool"], Some("Label"), "keep")]);
    let a = rules.apply(Value::String("x TOPSECRETVALUE y".into()), Shape::Plain, Some("my__tool")).await;
    let shown = a.value.to_string();
    for needle in ["very_secret_rule_name", "TOPSECRETVALUE", "my__tool", "Label"] {
        assert!(!shown.contains(needle), "{needle}: {shown}");
    }
    assert_eq!(a.value, Value::String(WITHHELD.into()));
    assert_eq!(WITHHELD, "tool output withheld");
}

#[tokio::test]
async fn a_match_never_spans_two_blocks() {
    let rules = handle(vec![lit("l", "ab", None), re("r", "cd+", None)]);
    let a = rules.apply(json!([{"type": "text", "text": "xa"}, {"type": "text", "text": "bx"}, {"type": "text", "text": "c"}, {"type": "text", "text": "d"}]), Shape::Blocks, Some("t")).await;
    assert_eq!(a.filtered, Filtered::None);
}

#[tokio::test]
async fn per_rule_hits_are_counted_in_process() {
    let rules = handle(vec![lit("a", "AAA", None), rule("w", "literal", "WWW", "withhold", &["*"], None, "keep"), lit("off", "OFF", None)]);
    let before_redact = metrics::hits_total("redact");
    let before_withhold = metrics::hits_total("withhold");
    plain(&rules, "AAA AAA AAA").await; // five matches would still be one hit
    plain(&rules, "AAA").await;
    plain(&rules, "WWW").await;
    plain(&rules, "clean").await;
    let hits = rules.rule_hits();
    assert_eq!(hits.get("a"), Some(&2));
    assert_eq!(hits.get("w"), Some(&1));
    assert!(!hits.contains_key("off"));
    assert!(metrics::hits_total("redact") >= before_redact + 2);
    assert!(metrics::hits_total("withhold") > before_withhold);
    // Rules that no longer exist stop being reported.
    rules.install_rows(vec![lit("a", "AAA", None)]);
    assert_eq!(rules.rule_hits().keys().collect::<Vec<_>>(), ["a"]);
}

#[tokio::test]
async fn disabled_rules_are_ignored_and_generation_moves() {
    let rules = OutputRules::empty();
    assert_eq!(rules.generation(), 0);
    let mut off = lit("off", "AAA", None);
    off.enabled = false;
    rules.install_rows(vec![off]);
    assert_eq!(rules.generation(), 1);
    assert_eq!(plain(&rules, "AAA").await.filtered, Filtered::None);
}

#[tokio::test]
async fn invalid_stored_tools_withhold_what_they_name() {
    // A NULL element reads back as "", an invalid name for the CHECK-bypassing direct INSERT.
    let before = metrics::build_errors_total();
    let mut bad = lit("bad", "AAA", None);
    bad.tools = vec!["good__tool".into(), String::new()];
    let mixed = rule("mixed", "literal", "BBB", "redact", &["*", "x"], None, "keep");
    let rules = handle(vec![bad, mixed]);
    assert!(metrics::build_errors_total() >= before + 2);
    let a = rules.apply(Value::String("hello".into()), Shape::Plain, Some("good__tool")).await;
    assert_eq!(a.value, Value::String(WITHHELD.into()));
    // `*` among others names every tool.
    let a = rules.apply(Value::String("hello".into()), Shape::Plain, Some("other")).await;
    assert_eq!(a.value, Value::String(WITHHELD.into()));
}

#[tokio::test]
async fn a_row_with_only_invalid_tools_applies_to_no_tool() {
    let mut bad = lit("bad", "AAA", None);
    bad.tools = vec![String::new()];
    let rules = handle(vec![bad]);
    for tool in [Some("any__tool"), None] {
        let a = rules.apply(Value::String("AAA".into()), Shape::Plain, tool).await;
        assert_eq!((a.filtered, a.value), (Filtered::None, Value::String("AAA".into())), "{tool:?}");
    }
}

#[tokio::test]
async fn a_disabled_rule_among_enabled_literal_and_regex_rules_keeps_the_indexes_straight() {
    let mut off_lit = lit("a_off_lit", "AAA", Some("Off"));
    off_lit.enabled = false;
    let mut off_re = re("c_off_re", "c+d", Some("Off"));
    off_re.enabled = false;
    let rules = handle(vec![off_lit, lit("b_lit", "BBB", Some("B")), off_re, re("d_re", "ee+", Some("E")), lit("e_lit", "FFF", None)]);
    let a = plain(&rules, "AAA BBB ccd eee FFF").await;
    assert_eq!(text(&a), "AAA [redacted: B] ccd [redacted: E] [redacted]");
    let hits: Vec<_> = a.hits.iter().map(|h| h.rule.as_str()).collect();
    assert_eq!(hits, ["b_lit", "d_re", "e_lit"]);
}

#[tokio::test]
async fn a_synthetic_rule_beside_indexed_rules() {
    let mut broken = lit("broken", "x", None);
    broken.tools = vec!["only__this".into(), String::new()];
    let rules = handle(vec![broken, lit("lit", "AAA", None), re("rx", "B+", None)]);
    // The synthetic withhold hits any text of its tool; the indexed rules keep working on the others.
    let a = rules.apply(Value::String("clean".into()), Shape::Plain, Some("only__this")).await;
    assert_eq!((a.filtered, a.hits.iter().map(|h| h.rule.as_str()).collect::<Vec<_>>()), (Filtered::Withheld, vec!["broken"]));
    let a = rules.apply(Value::String("AAA and BB".into()), Shape::Plain, Some("other")).await;
    assert_eq!(a.value, Value::String("[redacted] and [redacted]".into()));
    assert_eq!(a.hits.iter().map(|h| h.rule.as_str()).collect::<Vec<_>>(), ["lit", "rx"]);
    // Empty text is never a hit, synthetic or not.
    let a = rules.apply(Value::String(String::new()), Shape::Plain, Some("only__this")).await;
    assert_eq!(a.filtered, Filtered::None);
}

#[tokio::test]
async fn more_spans_than_the_cap_is_a_growth_overrun() {
    let rules = OutputRules::with_budget(Duration::from_secs(60));
    rules.install_rows(vec![lit("l", "a", None)]);
    // One span per byte: one over the cap.
    let a = rules.apply(Value::String("a".repeat((1 << 20) + 1)), Shape::Plain, Some("t")).await;
    assert!(a.overrun);
    assert_eq!((a.filtered, a.value), (Filtered::Withheld, Value::String(WITHHELD.into())));
    // At the cap the scan still completes (and is within the growth bound: one marker replaces the merged run).
    let a = rules.apply(Value::String("a".repeat(1 << 20)), Shape::Plain, Some("t")).await;
    assert!(!a.overrun);
    assert_eq!(a.value, Value::String("[redacted]".into()));
}

#[tokio::test]
async fn an_unusable_regex_set_withholds_the_regex_rules_only() {
    let rules = handle(vec![re("bad", "(unclosed", None), lit("fine", "AAA", None)]);
    let a = rules.apply(Value::String("hello".into()), Shape::Plain, Some("t")).await;
    assert_eq!(a.filtered, Filtered::Withheld, "the broken rule withholds everything it applies to");
    let only_fine = handle(vec![lit("fine", "AAA", None)]);
    assert_eq!(text(&plain(&only_fine, "AAA").await), "[redacted]");
}

// ---- budget ----

#[tokio::test]
async fn overrun_withholds_and_cancels() {
    let rules = OutputRules::with_budget(Duration::from_millis(100));
    rules.install_rows(vec![lit("l", "SECRET", None)]);
    rules.set_test_scan_delay(Duration::from_millis(300));
    let before = metrics::overruns_total();
    let started = Instant::now();
    let a = rules.apply(Value::String("a SECRET b".into()), Shape::Plain, Some("t")).await;
    assert!(started.elapsed() < Duration::from_millis(280), "the caller is released at the budget: {:?}", started.elapsed());
    assert!(a.overrun);
    assert_eq!(a.filtered, Filtered::Withheld);
    assert_eq!(a.value, Value::String(WITHHELD.into()));
    assert_eq!(rules.overruns(), 1);
    assert!(metrics::overruns_total() > before);
    // The blocking thread notices the cancel flag at its next checkpoint and stops.
    let deadline = Instant::now() + Duration::from_secs(3);
    while rules.cancelled_scans() == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(rules.cancelled_scans(), 1);
}

#[tokio::test]
async fn join_error_is_an_overrun() {
    let rules = handle(vec![lit("l", "SECRET", None)]);
    rules.set_test_scan_panic();
    let a = rules.apply(json!([{"type": "text", "text": "SECRET"}]), Shape::Blocks, Some("t")).await;
    assert!(a.overrun);
    assert_eq!(a.filtered, Filtered::Withheld);
    assert_eq!(a.value, json!([{"type": "text", "text": WITHHELD}]));
    assert_eq!(rules.overruns(), 1);
    // The slot came back and the hook is spent: the next call scans normally.
    let a = plain(&rules, "SECRET").await;
    assert_eq!((text(&a), a.overrun), ("[redacted]", false));
}

#[tokio::test]
async fn growth_bound_withholds() {
    let rules = handle(vec![re("every_other", "a", None)]);
    let input = "ab".repeat(50_000);
    let a = plain(&rules, &input).await;
    assert!(a.overrun, "the redacted text would be about five times its input");
    assert_eq!(a.filtered, Filtered::Withheld);
    assert_eq!(a.value, Value::String(WITHHELD.into()));
    assert_eq!(rules.overruns(), 1);
    // The same rule over a text it only touches once is fine.
    assert_eq!(text(&plain(&rules, "xxax").await), "xx[redacted]x");
    // Touching spans merge, so a run of matches never inflates.
    let a = plain(&rules, &"a".repeat(100_000)).await;
    assert_eq!((text(&a), a.overrun), ("[redacted]", false));
}

#[tokio::test]
async fn semaphore_wait_counts_against_budget() {
    let rules = OutputRules::with_budget(Duration::from_millis(100));
    rules.install_rows(vec![lit("l", "SECRET", None)]);
    let _held = rules.hold_all_scan_slots();
    let started = Instant::now();
    let a = plain(&rules, "SECRET").await;
    assert!(started.elapsed() < Duration::from_millis(900), "{:?}", started.elapsed());
    assert!(a.overrun);
    assert_eq!(a.filtered, Filtered::Withheld);
    assert_eq!(a.value, Value::String(WITHHELD.into()));
    drop(_held);
    assert_eq!(text(&plain(&rules, "SECRET").await), "[redacted]");
}

#[test]
fn filtered_order_and_names() {
    assert!(Filtered::None < Filtered::Redacted && Filtered::Redacted < Filtered::Withheld);
    assert_eq!(Filtered::None.max(Filtered::Redacted), Filtered::Redacted);
    assert_eq!(Filtered::Withheld.max(Filtered::Redacted), Filtered::Withheld);
    assert_eq!(Filtered::Redacted.as_str(), "redacted");
    assert_eq!(Filtered::Withheld.stored(), kubeclaw_store::task::ResultFiltered::Withheld);
    assert_eq!(Filtered::None.stored(), kubeclaw_store::task::ResultFiltered::None);
}

#[tokio::test]
async fn a_set_too_large_withholds_every_regex_rule() {
    // Each pattern compiles alone; a hundred of them together exceed the one set's limit (a direct edit past the API's check).
    let rows: Vec<_> = (0..100).map(|i| re(&format!("r{i:03}"), &format!(r"\w{{20}}k{i}"), None)).chain([lit("lit", "AAA", None)]).collect();
    let before = metrics::build_errors_total();
    let rules = handle(rows);
    assert!(metrics::build_errors_total() >= before + 100);
    let a = plain(&rules, "harmless").await;
    assert_eq!(a.filtered, Filtered::Withheld, "fail closed");
}

fn odd_blob_resources() -> Vec<Value> {
    [json!(null), json!(5), json!({})]
        .into_iter()
        .map(|blob| json!({"type": "resource", "resource": {"uri": "file:///x", "text": "has SECRET", "blob": blob}}))
        .collect()
}

#[tokio::test]
async fn non_string_blob_resource_is_scanned_as_text() {
    for res in odd_blob_resources() {
        let rules = handle(vec![lit("l", "SECRET", None)]);
        let a = rules.apply(mcp(json!([res.clone()])), Shape::McpResult, Some("t")).await;
        assert_eq!(a.filtered, Filtered::Redacted, "{res}");
        let mut want = res.clone();
        want["resource"]["text"] = json!("has [redacted]");
        assert_eq!(a.value, mcp(json!([want])));

        let rules = handle(vec![rule("w", "literal", "SECRET", "withhold", &["*"], None, "keep")]);
        let a = rules.apply(mcp(json!([res.clone()])), Shape::McpResult, Some("t")).await;
        assert_eq!(a.filtered, Filtered::Withheld, "{res}");

        let rules = handle(vec![rule("d", "literal", "SECRET", "redact", &["*"], None, "drop")]);
        let a = rules.apply(mcp(json!([res.clone()])), Shape::McpResult, Some("t")).await;
        assert_eq!(a.value["content"].as_array().unwrap().len(), 1, "{res}");
    }
}

#[tokio::test]
async fn string_blob_resource_with_text_stays_exempt() {
    let rules = handle(vec![lit("l", "SECRET", None)]);
    let res = json!({"type": "resource", "resource": {"uri": "file:///x/SECRET", "text": "SECRET", "blob": "AAAA"}});
    let a = rules.apply(mcp(json!([res.clone()])), Shape::McpResult, Some("t")).await;
    assert_eq!(a.filtered, Filtered::None);
    assert_eq!(a.value, mcp(json!([res])));
}

#[tokio::test]
async fn text_resource_uri_is_scanned() {
    let res = json!({"type": "resource", "resource": {"uri": "file:///x/SECRET.txt", "text": "fine"}});
    let rules = handle(vec![lit("l", "SECRET", None)]);
    let a = rules.apply(mcp(json!([res.clone()])), Shape::McpResult, Some("t")).await;
    assert_eq!(a.filtered, Filtered::Redacted);
    assert_eq!(a.value, mcp(json!([{"type": "resource", "resource": {"uri": "file:///x/[redacted].txt", "text": "fine"}}])));

    let rules = handle(vec![rule("w", "literal", "SECRET", "withhold", &["*"], None, "keep")]);
    let a = rules.apply(mcp(json!([res])), Shape::McpResult, Some("t")).await;
    assert_eq!(a.filtered, Filtered::Withheld);
}

fn nested(mut r: ToolOutputRule) -> ToolOutputRule {
    r.apply_to_nested = true;
    r
}

#[tokio::test]
async fn nested_scope_ignores_rules_without_the_flag() {
    let rules = handle(vec![lit("plain-rule", "alpha", None), nested(lit("nested-rule", "beta", None))]);
    let value = || Value::String("alpha beta".to_string());
    let a = rules.apply_scoped(value(), Shape::Plain, Some("t"), Scope::Nested).await;
    assert_eq!(text(&a), "alpha [redacted]");
    assert_eq!(a.hits.len(), 1);
    // No flagged rule applies to the tool: no scan at all.
    let only_plain = handle(vec![lit("plain-rule", "alpha", None)]);
    let b = only_plain.apply_scoped(value(), Shape::Plain, Some("t"), Scope::Nested).await;
    assert_eq!((text(&b), b.filtered), ("alpha beta", Filtered::None));
    assert_eq!(only_plain.scan_counts(), (0, 0, 0));
    assert!(only_plain.rule_hits().is_empty());
}

#[tokio::test]
async fn model_scope_applies_flagged_and_unflagged_rules() {
    let rules = handle(vec![lit("plain-rule", "alpha", None), nested(lit("nested-rule", "beta", None))]);
    let a = rules.apply_scoped(Value::String("alpha beta".to_string()), Shape::Plain, Some("t"), Scope::Model).await;
    assert_eq!(text(&a), "[redacted] [redacted]");
    // `apply` is the model scope.
    let b = plain(&rules, "alpha beta").await;
    assert_eq!(text(&b), "[redacted] [redacted]");
}

#[test]
fn any_nested_for_needs_a_flagged_rule_applying_to_the_tool() {
    let other = handle(vec![nested(rule("n", "literal", "x", "redact", &["cap__other"], None, "keep"))]);
    assert!(other.any_nested_for("cap__other"));
    assert!(!other.any_nested_for("cap__tool"));
    let unflagged = handle(vec![rule("u", "literal", "x", "redact", &["cap__tool"], None, "keep")]);
    assert!(!unflagged.any_nested_for("cap__tool"));
    let star = handle(vec![nested(rule("s", "literal", "x", "redact", &["*"], None, "keep"))]);
    assert!(star.any_nested_for("cap__tool"));
}
