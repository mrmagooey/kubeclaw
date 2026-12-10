//! The tool output rules on a nested `/mcp tools/call` result (docs/specs/2026-12-07-v2-tool-execution-hardening.md N1 step 13;
//! docs/specs/2026-11-29-v2-tool-output-rules.md D4/D10, amended for C6). Only rules flagged `apply_to_nested` take part
//! (`Scope::Nested`). `content` is scanned as an MCP result, each string leaf of `structuredContent` as plain text, then every object key and number of it (decimal form) in a second, withhold-only pass (any hit withholds, as neither can be redacted in place); a withhold of
//! any part replaces the whole result with the fixed withhold form and drops `structuredContent` (no partial data), an overrun does
//! the same (fail closed). Rule names reach only the audit rows.
//!
//! One scan budget per call (not per leaf): every scan gets what remains of the rules' budget, and none left is an overrun. At most
//! [`MAX_NESTED_LEAVES`] string leaves, keys and numbers together are scanned; more withholds the result. Hit metrics count per scanned string (the content
//! and each leaf that hit), while the audit writes one row per rule per call. With no `apply_to_nested` rule applying to the tool the pass is a no-op (the leaf cap included).

use std::collections::BTreeMap;

use kubeclaw_broker::DelegationClaims;
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};

use super::GatewayState;
use crate::output_rules::{withheld_value, Filtered, Hit, Scope, Shape};
use crate::task::store_result::{record_pass, AuditSubject};

/// The most string leaves, object keys and numbers of a `structuredContent` one pass scans; more withholds the whole result (fail closed).
pub(crate) const MAX_NESTED_LEAVES: usize = 4096;

/// Filters `result` (`{content, isError, structuredContent?}`) for the caller. `qualified` is `<Y>__<raw>`, the tool name rules match.
/// Returns at once, untouched, when no rule with `apply_to_nested` applies to `qualified`. Otherwise all scans of the call share ONE budget (the rules' scan
/// budget); writes the audit rows (subject `gateway:<via>`); returns the filtered result and the strongest outcome over all parts.
pub(crate) async fn filter_nested(
    state: &GatewayState,
    claims: &DelegationClaims,
    principal: PrincipalId,
    qualified: &str,
    mut result: Value,
) -> (Value, Filtered) {
    let rules = state.output_rules();
    if !rules.any_nested_for(qualified) {
        return (result, Filtered::None);
    }
    let subject = AuditSubject {
        principal: Some(principal.0),
        subject: format!("gateway:{}", claims.via),
        tool: Some(qualified.to_string()),
        agent_run: super::run_of(claims),
    };
    let mut structured = result
        .as_object_mut()
        .and_then(|o| o.remove("structuredContent"));
    let mut scalars = Vec::new();
    if let Some(tree) = structured.as_ref() {
        collect_scalars(tree, &mut scalars);
    }
    let mut leaves = Vec::new();
    if let Some(tree) = structured.as_mut() {
        collect_leaves(tree, &mut leaves);
    }
    if leaves.len() + scalars.len() > MAX_NESTED_LEAVES {
        crate::output_rules::metrics::record_overrun();
        crate::task::store_result::record_cap_withhold(
            &state.pool,
            &subject,
            qualified,
            &format!("structuredContent over {MAX_NESTED_LEAVES} strings, keys and numbers"),
        )
        .await;
        return (withheld_value(Shape::McpResult), Filtered::Withheld);
    }
    let deadline = std::time::Instant::now() + rules.budget();
    let remaining = || deadline.saturating_duration_since(std::time::Instant::now());
    let mut acc = Acc::default();

    let head = json!({"content": result["content"].take(), "isError": result["isError"].take()});
    let applied = rules
        .apply_scoped_within(
            head,
            Shape::McpResult,
            Some(qualified),
            Scope::Nested,
            remaining(),
        )
        .await;
    acc.add(applied.hits, applied.overrun, applied.filtered);
    let mut out = applied.value;
    if acc.filtered != Filtered::Withheld {
        for leaf in leaves {
            let text = Value::String(std::mem::take(leaf));
            let a = rules
                .apply_scoped_within(
                    text,
                    Shape::Plain,
                    Some(qualified),
                    Scope::Nested,
                    remaining(),
                )
                .await;
            acc.add(a.hits, a.overrun, a.filtered);
            if let Value::String(s) = a.value {
                *leaf = s;
            }
            if acc.filtered == Filtered::Withheld {
                break;
            }
        }
    }
    if acc.filtered != Filtered::Withheld {
        scan_scalars(&rules, qualified, scalars, deadline, &mut acc).await;
    }
    if acc.filtered == Filtered::Withheld {
        out = withheld_value(Shape::McpResult);
        structured = None;
    }
    if let Some(s) = structured {
        out["structuredContent"] = s;
    }
    let hit_list: Vec<Hit> = acc
        .hits
        .into_iter()
        .map(|(rule, withhold)| Hit { rule, withhold })
        .collect();
    record_pass(
        &state.pool,
        Some(qualified),
        &hit_list,
        acc.overrun,
        &subject,
    )
    .await;
    (out, acc.filtered)
}

/// The withhold-only pass (D10): each object key and number (already in its decimal text form) is scanned as plain text; any hit,
/// whatever the rule's action, or an overrun withholds the whole result, since a key or a number cannot be redacted in place.
/// Shares the call's `deadline` with the other scans.
async fn scan_scalars(
    rules: &crate::output_rules::OutputRules,
    qualified: &str,
    scalars: Vec<String>,
    deadline: std::time::Instant,
    acc: &mut Acc,
) {
    for text in scalars {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        let a = rules
            .apply_scoped_within(
                Value::String(text),
                Shape::Plain,
                Some(qualified),
                Scope::Nested,
                left,
            )
            .await;
        let hit = !a.hits.is_empty() || a.filtered != Filtered::None;
        let hits = a
            .hits
            .into_iter()
            .map(|h| Hit {
                rule: h.rule,
                withhold: true,
            })
            .collect();
        acc.add(
            hits,
            a.overrun,
            if hit { Filtered::Withheld } else { a.filtered },
        );
        if acc.filtered == Filtered::Withheld {
            break;
        }
    }
}

/// What the parts of one nested pass add up to: hit rules (name order, withhold wins), an overrun, the strongest outcome.
struct Acc {
    hits: BTreeMap<String, bool>,
    overrun: bool,
    filtered: Filtered,
}

impl Default for Acc {
    fn default() -> Self {
        Acc {
            hits: BTreeMap::new(),
            overrun: false,
            filtered: Filtered::None,
        }
    }
}

impl Acc {
    fn add(&mut self, hits: Vec<Hit>, overrun: bool, filtered: Filtered) {
        for h in hits {
            *self.hits.entry(h.rule).or_insert(false) |= h.withhold;
        }
        self.overrun |= overrun;
        self.filtered = self.filtered.max(filtered);
    }
}

/// Every string leaf of `v` (object values and array items), by mutable reference. Keys are never leaves. Recursion depth is bounded
/// by serde_json's 128-level parse limit on the callee's response body.
fn collect_leaves<'a>(v: &'a mut Value, out: &mut Vec<&'a mut String>) {
    match v {
        Value::String(s) => out.push(s),
        Value::Array(a) => a.iter_mut().for_each(|x| collect_leaves(x, out)),
        Value::Object(o) => o.values_mut().for_each(|x| collect_leaves(x, out)),
        _ => {}
    }
}

/// Every object key and every number of `v` at any depth, as the text the second pass scans: the key itself, the number in its
/// `serde_json` decimal form. Strings (the leaves), booleans and null are not collected.
fn collect_scalars(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Number(n) => out.push(n.to_string()),
        Value::Array(a) => a.iter().for_each(|x| collect_scalars(x, out)),
        Value::Object(o) => o.iter().for_each(|(k, x)| {
            out.push(k.clone());
            collect_scalars(x, out);
        }),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output_rules::OutputRules;

    #[tokio::test]
    async fn the_fail_closed_handle_withholds_in_nested_scope() {
        let rules = OutputRules::withhold_all();
        let a = rules
            .apply_scoped(
                json!("secret"),
                Shape::Plain,
                Some("cap__tool"),
                Scope::Nested,
            )
            .await;
        assert_eq!(a.filtered, Filtered::Withheld);
        assert_eq!(a.value, json!(crate::output_rules::WITHHELD));
    }

    #[tokio::test]
    async fn any_nested_for_follows_the_flag() {
        assert!(OutputRules::withhold_all().any_nested_for("cap__tool"));
        assert!(!OutputRules::empty().any_nested_for("cap__tool"));
    }

    #[test]
    fn string_leaves_are_strings_at_any_depth() {
        let mut v = json!({"a": "x", "b": [1, "y", {"c": "z"}], "k": null});
        let mut leaves = Vec::new();
        collect_leaves(&mut v, &mut leaves);
        assert_eq!(leaves.len(), 3);
    }

    #[test]
    fn keys_and_numbers_are_scanned_at_any_depth_in_decimal_form() {
        let v = json!({"a": "x", "b": [1, -2, 1.5, true, null, {"deep": 7, "s": "str"}]});
        let mut out = Vec::new();
        collect_scalars(&v, &mut out);
        out.sort();
        let mut want: Vec<String> = ["a", "b", "1", "-2", "1.5", "deep", "7", "s"]
            .map(String::from)
            .to_vec();
        want.sort();
        assert_eq!(
            out, want,
            "keys and numbers only: no strings, booleans or null"
        );
    }

    #[test]
    fn a_number_is_scanned_in_its_serde_json_form() {
        let v: Value = serde_json::from_str(r#"{"n": 1.0e2, "m": 12345678901234567890}"#).unwrap();
        let mut out = Vec::new();
        collect_scalars(&v, &mut out);
        assert!(out.contains(&serde_json::to_string(&v["n"]).unwrap()));
        assert!(out.contains(&serde_json::to_string(&v["m"]).unwrap()));
    }
}
