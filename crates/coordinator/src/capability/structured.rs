//! MCP `structuredContent` handling (C5): validation against the tool's listed `outputSchema` and the model-facing rendering.
//!
//! `structuredContent` is untrusted data from the capability. It is checked, never trusted: an invalid one replaces the whole
//! result with a fixed error. The model, the output rules and the transcript see `content` only, so a server that returns only
//! `structuredContent` gets one text block carrying its compact JSON.

use super::CallResult;
use crate::schema_guard::{SchemaKind, SchemaSite};
use crate::turn::tools::ToolArgsCheck;
use serde_json::{json, Value};

/// The model-visible text of a result whose `structuredContent` does not match the tool's `outputSchema`. Fixed: the
/// capability's values and the validator's messages are never echoed.
pub const MISMATCH_TEXT: &str =
    "tool returned structured content that does not match its output schema";

/// Validates `result.structured_content` against `output_schema`. The bool is true when the result was replaced by the
/// schema-mismatch error (`isError: true`, no `structured_content`). `tool` is `<capability>/<tool>`: it is logged and keys the
/// warn-once set. `check` caches the compiled schema for the turn (the cheap checks below run before any compile).
///
/// * An `isError: true` result is never validated.
/// * No schema listed: the result passes unchanged.
/// * A schema listed but no `structuredContent` on a non-error result: a WARN once per tool, and the result passes.
/// * A schema outside the validated subset (a recursive or remote `$ref`, `unevaluated*`, a pattern the engine refuses, a size limit)
///   or one that does not compile fails open: the result passes unvalidated, the unvalidated counter moves and one WARN is logged.
pub fn finish(
    capability: &str,
    tool: &str,
    result: CallResult,
    output_schema: Option<&Value>,
    check: &ToolArgsCheck,
) -> (CallResult, bool) {
    let Some(schema) = output_schema else {
        return (result, false);
    };
    if result.is_error {
        return (result, false);
    }
    let Some(structured) = result.structured_content.as_ref() else {
        warn_once(&format!("no-structured/{capability}/{tool}"), || {
            tracing::warn!(
                tool,
                "tool listed an output schema but its result carried no structured content"
            )
        });
        return (result, false);
    };
    let site = SchemaSite {
        kind: SchemaKind::Output,
        capability,
        tool,
    };
    let Some(compiled) = check.compiled_for(&site, schema, structured) else {
        return (result, false);
    };
    if compiled.is_valid(structured) {
        return (result, false);
    }
    // No violation text: it quotes the capability's values.
    tracing::warn!(
        tool,
        "tool structured content does not match its output schema"
    );
    let replaced = CallResult {
        content: json!([{"type": "text", "text": MISMATCH_TEXT}]),
        is_error: true,
        structured_content: None,
    };
    (replaced, true)
}

/// The model-facing `{content, isError}` for `result`. When `structured_content` is present and `content` has no `text` block,
/// one text block with its compact JSON is appended; otherwise `content` is untouched (no duplicate of the same data).
pub fn render_for_model(result: &CallResult) -> Value {
    let mut content = result.content.clone();
    if let Some(structured) = &result.structured_content {
        let has_text = content.as_array().is_some_and(|blocks| {
            blocks
                .iter()
                .any(|b| b.get("type").and_then(Value::as_str) == Some("text"))
        });
        if !has_text {
            let block = json!({"type": "text", "text": serde_json::to_string(structured).unwrap_or_default()});
            match content.as_array_mut() {
                Some(blocks) => blocks.push(block),
                None => content = json!([block]),
            }
        }
    }
    json!({"content": content, "isError": result.is_error})
}

/// `finish`, then `render_for_model`: the model-facing value and whether the result was replaced by the mismatch error.
pub fn finish_and_render(
    capability: &str,
    tool: &str,
    result: CallResult,
    output_schema: Option<&Value>,
    check: &ToolArgsCheck,
) -> (Value, bool) {
    let (result, mismatch) = finish(capability, tool, result, output_schema, check);
    (render_for_model(&result), mismatch)
}

/// Runs `log` the first time a given key (`<kind>/<capability>/<tool>`) is seen in this process, so a broken schema or a schema-less result does not flood the log (bounded at 1024 keys).
fn warn_once(key: &str, log: impl FnOnce()) {
    if seen_insert(key) {
        log();
    }
}

/// True when `key` was newly recorded (and the 1024-key bound allowed it).
fn seen_insert(key: &str) -> bool {
    use std::sync::{Mutex, OnceLock};
    static SEEN: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();
    let seen = SEEN.get_or_init(Default::default);
    seen.lock()
        .map(|mut s| s.len() < 1024 && s.insert(key.to_string()))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> Value {
        json!({"type": "object", "properties": {"n": {"type": "integer"}}, "required": ["n"]})
    }
    fn result(content: Value, structured: Option<Value>, is_error: bool) -> CallResult {
        CallResult {
            content,
            is_error,
            structured_content: structured,
        }
    }

    #[test]
    fn valid_structured_content_passes() {
        let r = result(json!([]), Some(json!({"n": 1})), false);
        let (out, replaced) = finish(
            "c",
            "t",
            r.clone(),
            Some(&schema()),
            &ToolArgsCheck::default(),
        );
        assert!(!replaced);
        assert_eq!(out, r);
    }

    #[test]
    fn invalid_structured_content_becomes_the_fixed_error() {
        let r = result(
            json!([{"type": "text", "text": "hi"}]),
            Some(json!({"n": "secret-value"})),
            false,
        );
        let (out, replaced) = finish("c", "t", r, Some(&schema()), &ToolArgsCheck::default());
        assert!(replaced);
        assert!(out.is_error);
        assert_eq!(out.structured_content, None);
        assert_eq!(
            out.content,
            json!([{"type": "text", "text": "tool returned structured content that does not match its output schema"}])
        );
    }

    #[test]
    fn missing_structured_content_with_a_schema_passes_through() {
        let r = result(json!([{"type": "text", "text": "hi"}]), None, false);
        let (out, replaced) = finish(
            "c",
            "t",
            r.clone(),
            Some(&schema()),
            &ToolArgsCheck::default(),
        );
        assert!(!replaced);
        assert_eq!(out, r);
    }

    #[test]
    fn error_results_are_never_validated() {
        let r = result(
            json!([{"type": "text", "text": "boom"}]),
            Some(json!({"n": "bad"})),
            true,
        );
        let (out, replaced) = finish(
            "c",
            "t",
            r.clone(),
            Some(&schema()),
            &ToolArgsCheck::default(),
        );
        assert!(!replaced);
        assert_eq!(out, r);
    }

    #[test]
    fn uncompilable_schema_fails_open() {
        let r = result(json!([]), Some(json!({"n": "bad"})), false);
        for bad in [
            json!({"type": 12}),
            json!({"$ref": "http://example.invalid/s.json"}),
        ] {
            let (out, replaced) =
                finish("c", "t", r.clone(), Some(&bad), &ToolArgsCheck::default());
            assert!(!replaced);
            assert_eq!(out, r);
        }
    }

    #[test]
    fn structured_only_result_gets_one_text_block() {
        let r = result(json!([]), Some(json!({"n": 1, "s": "x"})), false);
        let v = render_for_model(&r);
        assert_eq!(
            v,
            json!({"content": [{"type": "text", "text": "{\"n\":1,\"s\":\"x\"}"}], "isError": false})
        );
    }

    #[test]
    fn existing_text_block_means_no_extra_block() {
        let r = result(
            json!([{"type": "text", "text": "hi"}]),
            Some(json!({"n": 1})),
            false,
        );
        assert_eq!(
            render_for_model(&r),
            json!({"content": [{"type": "text", "text": "hi"}], "isError": false})
        );
        // An image block is not a text block: the JSON is still appended.
        let img = result(
            json!([{"type": "image", "data": "x"}]),
            Some(json!({"n": 1})),
            false,
        );
        assert_eq!(
            render_for_model(&img)["content"].as_array().map(Vec::len),
            Some(2)
        );
    }

    #[test]
    fn error_result_with_structured_content_renders_and_is_not_validated() {
        let r = result(
            json!([{"type": "text", "text": "boom"}]),
            Some(json!({"n": "bad"})),
            true,
        );
        let (value, mismatch) =
            finish_and_render("c", "e", r, Some(&schema()), &ToolArgsCheck::default());
        assert!(!mismatch);
        assert_eq!(
            value,
            json!({"content": [{"type": "text", "text": "boom"}], "isError": true})
        );
    }

    #[test]
    fn non_array_content_is_wrapped_and_json_appended() {
        let r = result(json!("plain"), Some(json!({"n": 1})), false);
        assert_eq!(
            render_for_model(&r),
            json!({"content": [{"type": "text", "text": "{\"n\":1}"}], "isError": false})
        );
    }

    #[test]
    fn output_schema_compiles_once_per_check_and_only_when_needed() {
        let check = ToolArgsCheck::default();
        // No structured content / an error result: nothing is compiled.
        finish(
            "c",
            "cache",
            result(json!([]), None, false),
            Some(&schema()),
            &check,
        );
        finish(
            "c",
            "cache",
            result(json!([]), Some(json!({"n": "x"})), true),
            Some(&schema()),
            &check,
        );
        assert!(!check.compiled_is_set());
        let r = result(json!([]), Some(json!({"n": 1})), false);
        finish("c", "cache", r.clone(), Some(&schema()), &check);
        assert!(check.compiled_is_set());
        // A second call reuses the cell: a different schema passed now is ignored, so the first one still decides.
        let other = json!({"type": "string"});
        let (_, replaced) = finish("c", "cache", r, Some(&other), &check);
        assert!(!replaced);
    }

    #[test]
    fn missing_structured_content_warns_once_per_tool() {
        let r = result(json!([]), None, false);
        let key = "no-structured/c/once-probe";
        finish(
            "c",
            "once-probe",
            r.clone(),
            Some(&schema()),
            &ToolArgsCheck::default(),
        );
        assert!(!seen_insert(key), "the first call already recorded the key");
    }

    #[test]
    fn a_large_output_is_validated_only_when_the_schema_has_no_patterns() {
        let big = |v: &str| Some(json!({"s": v.repeat(5000)}));
        let patterned = json!({"type": "object", "properties": {"s": {"type": "string", "pattern": "^[a-z]+$"}}});
        let plain = json!({"type": "object", "properties": {"s": {"type": "integer"}}});
        let r = |v| result(json!([]), big(v), false);
        let (_, replaced) = finish(
            "c",
            "big-p",
            r("A"),
            Some(&patterned),
            &ToolArgsCheck::default(),
        );
        assert!(!replaced, "over the bound with patterns: not validated");
        let (_, replaced) = finish(
            "c",
            "big-q",
            r("A"),
            Some(&plain),
            &ToolArgsCheck::default(),
        );
        assert!(replaced, "no patterns: still validated");
        let small = result(json!([]), Some(json!({"s": "BAD"})), false);
        let (_, replaced) = finish(
            "c",
            "small-p",
            small,
            Some(&patterned),
            &ToolArgsCheck::default(),
        );
        assert!(replaced, "within the bound: refused as before");
    }
}
