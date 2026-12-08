//! The tool output rules on a nested `/mcp tools/call` result (docs/specs/2026-12-07-v2-tool-execution-hardening.md N1 step 13;
//! docs/specs/2026-11-29-v2-tool-output-rules.md D4/D10, amended for C6). Only rules flagged `apply_to_nested` take part
//! (`Scope::Nested`). `content` is scanned as an MCP result, each string leaf of `structuredContent` as plain text; a withhold of
//! any part replaces the whole result with the fixed withhold form and drops `structuredContent` (no partial data), an overrun does
//! the same (fail closed). Rule names reach only the audit rows.

use std::collections::BTreeMap;

use kubeclaw_broker::DelegationClaims;
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};

use super::GatewayState;
use crate::output_rules::{withheld_value, Filtered, Hit, Scope, Shape};
use crate::task::store_result::{record_pass, AuditSubject};

/// Filters `result` (`{content, isError, structuredContent?}`) for the caller. `qualified` is `<Y>__<raw>`, the tool name rules match.
/// Writes the audit rows (subject `gateway:<via>`); returns the filtered result and the strongest outcome over all parts.
pub(crate) async fn filter_nested(
    state: &GatewayState,
    claims: &DelegationClaims,
    principal: PrincipalId,
    qualified: &str,
    mut result: Value,
) -> (Value, Filtered) {
    let rules = state.output_rules();
    let structured = result
        .as_object_mut()
        .and_then(|o| o.remove("structuredContent"));
    let mut acc = Acc::default();

    let head = json!({"content": result["content"], "isError": result["isError"]});
    let applied = rules
        .apply_scoped(head, Shape::McpResult, Some(qualified), Scope::Nested)
        .await;
    acc.add(applied.hits, applied.overrun, applied.filtered);
    let mut out = applied.value;
    let mut structured = structured;
    if acc.filtered != Filtered::Withheld {
        if let Some(tree) = structured.as_mut() {
            let mut leaves = Vec::new();
            collect_leaves(tree, &mut leaves);
            for leaf in leaves {
                let a = rules
                    .apply_scoped(
                        Value::String(std::mem::take(leaf)),
                        Shape::Plain,
                        Some(qualified),
                        Scope::Nested,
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
    let subject = AuditSubject {
        principal: Some(principal.0),
        subject: format!("gateway:{}", claims.via),
        tool: Some(qualified.to_string()),
        agent_run: super::run_of(claims),
    };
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

/// Every string leaf of `v` (object values and array items, any depth), by mutable reference. Keys are never leaves.
fn collect_leaves<'a>(v: &'a mut Value, out: &mut Vec<&'a mut String>) {
    match v {
        Value::String(s) => out.push(s),
        Value::Array(a) => a.iter_mut().for_each(|x| collect_leaves(x, out)),
        Value::Object(o) => o.values_mut().for_each(|x| collect_leaves(x, out)),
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

    #[test]
    fn leaves_are_strings_at_any_depth_and_not_keys() {
        let mut v = json!({"a": "x", "b": [1, "y", {"c": "z"}], "k": null});
        let mut leaves = Vec::new();
        collect_leaves(&mut v, &mut leaves);
        assert_eq!(leaves.len(), 3);
    }
}
