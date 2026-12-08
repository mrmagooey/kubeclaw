//! The engine over a large result (docs/specs/2026-11-29-v2-tool-output-rules.md 14, performance). Release mode only:
//! `cargo test --release -p kubeclaw-coordinator --test tool_output_rules_perf`.
#![cfg(not(debug_assertions))]

use std::time::{Duration, Instant};

use chrono::Utc;
use kubeclaw_coordinator::output_rules::{Filtered, OutputRules, Shape, WITHHELD};
use kubeclaw_store::tool_output_rule::{Matcher, ToolOutputRule};
use serde_json::Value;

const SIZE: usize = 8 * 1024 * 1024;

fn row(name: String, kind: &str, value: String) -> ToolOutputRule {
    ToolOutputRule {
        name,
        matcher: Matcher { kind: kind.to_string(), value },
        action: "redact".into(),
        tools: vec!["*".into()],
        label: Some("Key".into()),
        rich: "keep".into(),
        enabled: true,
        apply_to_nested: false,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }
}

/// 50 regex rules of typical key shapes and 50 literals.
fn rules() -> Vec<ToolOutputRule> {
    let shapes = [
        r"sk-[A-Za-z0-9]{32}",
        r"AKIA[0-9A-Z]{16}",
        r"ghp_[A-Za-z0-9]{36}",
        r"xox[bp]-[0-9]{10,13}-[A-Za-z0-9]{24}",
        r"AIza[0-9A-Za-z_-]{35}",
        r"eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}",
        r"-----BEGIN [A-Z ]*PRIVATE KEY-----",
        r"(?i)bearer [a-z0-9._-]{20,}",
        r"[0-9]{3}-[0-9]{2}-[0-9]{4}",
        r"(?i)password\s*[:=]\s*\S{6,}",
    ];
    let mut out = Vec::new();
    for i in 0..50 {
        let shape = shapes[i % shapes.len()];
        // A distinct prefix per rule keeps the 50 patterns different without changing their shape.
        out.push(row(format!("re-{i:02}"), "regex", format!("(?:k{i:02}-)?{shape}")));
    }
    for i in 0..50 {
        out.push(row(format!("lit-{i:02}"), "literal", format!("literal-secret-value-{i:02}-xyzzy")));
    }
    out
}

/// 8 MiB of printable ASCII (a cheap xorshift, so no rule shape occurs by accident) with about 200 planted hits.
fn text() -> String {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut bytes = Vec::with_capacity(SIZE);
    while bytes.len() < SIZE {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        bytes.push(b' ' + (state % 95) as u8);
    }
    let plants: [&str; 4] = ["sk-abcdefghijklmnopqrstuvwxyz012345", "AKIAABCDEFGHIJKLMNOP", "literal-secret-value-07-xyzzy", "-----BEGIN RSA PRIVATE KEY-----"];
    for i in 0..200 {
        let p = plants[i % plants.len()].as_bytes();
        let at = (i + 1) * (SIZE / 201);
        bytes[at..at + p.len()].copy_from_slice(p);
    }
    String::from_utf8(bytes).unwrap()
}

#[tokio::test]
async fn hundred_rules_over_8mib_within_budget() {
    let rules = OutputRules::empty();
    rules.install_rows(rules_rows());
    let input = text();
    assert_eq!(input.len(), SIZE);
    let started = Instant::now();
    let a = rules.apply(Value::String(input), Shape::Plain, Some("any__tool")).await;
    let took = started.elapsed();
    eprintln!("100 rules over 8 MiB: {took:?}");
    assert!(!a.overrun, "an overrun after {took:?}");
    assert_eq!(a.filtered, Filtered::Redacted);
    assert!(took < Duration::from_millis(2000), "{took:?}");
    let out = a.value.as_str().unwrap();
    assert!(out.contains("[redacted: Key]") && !out.contains("sk-abcdefghijklmnopqrstuvwxyz012345") && !out.contains("xyzzy"));
}

fn rules_rows() -> Vec<ToolOutputRule> {
    rules()
}

#[tokio::test]
async fn same_input_with_a_5000ms_scan_delay_overruns() {
    let rules = OutputRules::empty();
    rules.install_rows(rules_rows());
    rules.set_test_scan_delay(Duration::from_millis(5000));
    let started = Instant::now();
    let a = rules.apply(Value::String(text()), Shape::Plain, Some("any__tool")).await;
    assert!(a.overrun);
    assert_eq!(a.filtered, Filtered::Withheld);
    assert_eq!(a.value, Value::String(WITHHELD.into()));
    assert!(started.elapsed() < Duration::from_millis(3500), "{:?}", started.elapsed());
}
