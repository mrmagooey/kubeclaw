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
use crate::output_rules::{withheld_value, Filtered, Hit, Scope, Shape, WITHHELD};
use crate::task::store_result::{record_pass, AuditSubject};
use crate::turn::hooks::ToolResultVerdict;

/// The most string leaves, object keys and numbers of a `structuredContent` one pass scans; more withholds the whole result (fail closed).
pub(crate) const MAX_NESTED_LEAVES: usize = 4096;

/// The `_meta` key of a nested result whose text the rules changed.
pub(crate) const FILTERED_META_KEY: &str = "kubeclaw/filtered";

/// Marks an object result as changed by the rules: `_meta["kubeclaw/filtered"] = true`, creating `_meta`. A value that is not an
/// object is left alone.
pub(crate) fn mark_filtered(value: &mut Value) {
    if let Value::Object(map) = value {
        let meta = map.entry("_meta").or_insert_with(|| json!({}));
        if let Value::Object(m) = meta {
            m.insert(FILTERED_META_KEY.to_string(), Value::Bool(true));
        }
    }
}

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
    let subject = audit_subject(claims, principal, qualified);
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

/// The audit subject of a nested pass: `gateway:<via>`, the qualified tool and the call's agent run.
fn audit_subject(
    claims: &DelegationClaims,
    principal: PrincipalId,
    qualified: &str,
) -> AuditSubject {
    AuditSubject {
        principal: Some(principal.0),
        subject: format!("gateway:{}", claims.via),
        tool: Some(qualified.to_string()),
        agent_run: super::run_of(claims),
    }
}

/// The second rule pass over a result guard's replacement (docs/specs/2026-12-29-v2-nested-result-guards.md, the native order's
/// second pass): a `Replaced(text)` is scanned by the `Scope::Nested` rules as plain text; a withhold outcome (or an overrun) becomes
/// `Withheld(WITHHELD)`, never a replacement that keeps the text, and a redaction a `Replaced` of the filtered text. `Pass` and
/// `Withheld` carry no guard text and come back as they are. With no `apply_to_nested` rule for `qualified` nothing is scanned. Audit
/// rows go through `record_pass` under the gateway subject. Returns the verdict and what this pass found.
pub(crate) async fn filter_nested_replacement(
    state: &GatewayState,
    claims: &DelegationClaims,
    principal: PrincipalId,
    qualified: &str,
    verdict: ToolResultVerdict,
) -> (ToolResultVerdict, Filtered) {
    let ToolResultVerdict::Replaced(text) = verdict else {
        return (verdict, Filtered::None);
    };
    let applied = state
        .output_rules()
        .apply_scoped(
            Value::String(text),
            Shape::Plain,
            Some(qualified),
            Scope::Nested,
        )
        .await;
    let subject = audit_subject(claims, principal, qualified);
    record_pass(
        &state.pool,
        Some(qualified),
        &applied.hits,
        applied.overrun,
        &subject,
    )
    .await;
    let verdict = match (applied.filtered, applied.value) {
        (Filtered::Withheld, _) => ToolResultVerdict::Withheld(WITHHELD.to_string()),
        (_, Value::String(t)) => ToolResultVerdict::Replaced(t),
        (_, _) => ToolResultVerdict::Withheld(WITHHELD.to_string()),
    };
    (verdict, applied.filtered)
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

    #[test]
    fn mark_filtered_adds_only_the_flag() {
        assert_eq!(FILTERED_META_KEY, "kubeclaw/filtered");
        let mut v = json!({"content": [], "isError": false});
        mark_filtered(&mut v);
        assert_eq!(
            v,
            json!({"content": [], "isError": false, "_meta": {"kubeclaw/filtered": true}})
        );
        let mut s = json!("x");
        mark_filtered(&mut s);
        assert_eq!(s, json!("x"));
    }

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

    fn gateway(pool: sqlx::PgPool) -> GatewayState {
        GatewayState::try_new(
            pool.clone(),
            std::sync::Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool)),
            Some(kubeclaw_broker::KeyRing::generate("k1")),
            std::sync::Arc::new(crate::turn::live::LiveTurns::default()),
            super::super::GatewayConfig::from_lookup(|_| None).unwrap(),
            "http://b",
        )
        .unwrap()
    }

    fn claims() -> DelegationClaims {
        DelegationClaims {
            tree: None,
            cid: None,
            agent_run: None,
            guard_hops: None,
            sub: uuid::Uuid::nil().to_string(),
            via: "capability:caller".into(),
            mode: kubeclaw_broker::DelegationMode::Service,
            turn_id: None,
            channel_instance: None,
            conversation_ref: None,
            depth: 1,
            epoch: Some(0),
            task_id: None,
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
        }
    }

    fn rule(
        name: &str,
        value: &str,
        action: &str,
        tools: &[&str],
        nested: bool,
    ) -> kubeclaw_store::tool_output_rule::ToolOutputRule {
        kubeclaw_store::tool_output_rule::ToolOutputRule {
            name: name.into(),
            matcher: kubeclaw_store::tool_output_rule::Matcher {
                kind: "literal".into(),
                value: value.into(),
            },
            action: action.into(),
            tools: tools.iter().map(|t| t.to_string()).collect(),
            label: None,
            rich: "keep".into(),
            enabled: true,
            apply_to_nested: nested,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    /// (resource, verdict, reason) of every rule audit row.
    async fn rule_rows(pool: &sqlx::PgPool) -> Vec<(String, String, String)> {
        sqlx::query_as("SELECT resource, verdict, reason FROM authz_audit WHERE resource LIKE 'tool_output_rule:%' ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_replacement_is_redacted_withheld_or_left_by_the_nested_rules() {
        let (pool, _db) = kubeclaw_test_support::fresh_db().await;
        let state = gateway(pool.clone());
        let rules = OutputRules::empty();
        rules.install_rows(vec![
            rule("red", "SECRET", "redact", &["cap__tool"], true),
            rule("wh", "BLOCK", "withhold", &["cap__tool"], true),
            rule("model-only", "MODEL", "withhold", &["cap__tool"], false),
        ]);
        state.set_output_rules(rules);
        let replaced = |t: &str| ToolResultVerdict::Replaced(t.to_string());
        let caller = claims();
        let pass = |t: &str| {
            filter_nested_replacement(
                &state,
                &caller,
                PrincipalId(uuid::Uuid::nil()),
                "cap__tool",
                replaced(t),
            )
        };
        let (v, f) = pass("a SECRET b").await;
        assert_eq!(f, Filtered::Redacted);
        let ToolResultVerdict::Replaced(t) = v else {
            panic!("{v:?}")
        };
        assert!(
            !t.contains("SECRET") && t.starts_with("a ") && t.ends_with(" b"),
            "{t}"
        );
        assert_eq!(
            pass("a BLOCK b").await,
            (
                ToolResultVerdict::Withheld(WITHHELD.into()),
                Filtered::Withheld
            )
        );
        // a rule without apply_to_nested is not a nested rule
        assert_eq!(
            pass("a MODEL b").await,
            (replaced("a MODEL b"), Filtered::None)
        );
        // leaf scope: a nested rule for another tool does not apply to this one
        let other = filter_nested_replacement(
            &state,
            &claims(),
            PrincipalId(uuid::Uuid::nil()),
            "other__tool",
            replaced("a BLOCK b"),
        )
        .await;
        assert_eq!(other, (replaced("a BLOCK b"), Filtered::None));
        assert_eq!(
            rule_rows(&pool).await,
            vec![
                (
                    "tool_output_rule:red".to_string(),
                    "allow".to_string(),
                    "redact: cap__tool (gateway:capability:caller)".to_string()
                ),
                (
                    "tool_output_rule:wh".to_string(),
                    "deny".to_string(),
                    "withhold: cap__tool (gateway:capability:caller)".to_string()
                ),
            ],
            "the audit rows under the gateway subject"
        );
    }

    #[tokio::test]
    async fn pass_and_withheld_verdicts_are_returned_as_they_came() {
        let (pool, _db) = kubeclaw_test_support::fresh_db().await;
        let state = gateway(pool.clone());
        state.set_output_rules(OutputRules::withhold_all());
        let p = PrincipalId(uuid::Uuid::nil());
        for v in [
            ToolResultVerdict::Pass,
            ToolResultVerdict::Withheld("tool result withheld by g".into()),
        ] {
            assert_eq!(
                filter_nested_replacement(&state, &claims(), p, "cap__tool", v.clone()).await,
                (v, Filtered::None)
            );
        }
        assert!(
            rule_rows(&pool).await.is_empty(),
            "nothing scanned, nothing written"
        );
        // control: the same handle withholds a replacement
        let (v, f) = filter_nested_replacement(
            &state,
            &claims(),
            p,
            "cap__tool",
            ToolResultVerdict::Replaced("x".into()),
        )
        .await;
        assert_eq!(
            (v, f),
            (
                ToolResultVerdict::Withheld(WITHHELD.into()),
                Filtered::Withheld
            )
        );
    }
}
