//! The tool-call rationale (docs/specs/2026-11-21-v2-tool-call-rationale.md D2-D8): an optional `kubeclaw_rationale` property
//! injected into every tool definition sent to the model, and taken back out of the call's arguments as soon as the calls are
//! collected. The text is UNTRUSTED model output: display and audit material only, never an input to a policy decision.

use serde_json::Value;

/// The injected property's name.
pub const NAME: &str = "kubeclaw_rationale";

/// The injected property's description, as the model reads it.
pub const DESCRIPTION: &str =
    "Why you are making this call, in one short sentence for the user who may need to approve it. Always provide it.";

/// The longest stored rationale, in characters, counting the trailing `…` of a truncated one.
pub const MAX_CHARS: usize = 500;

/// `true` when `schema` is an object schema this module may add a property to: `type: "object"`, or no `type` and no top-level
/// `oneOf` / `anyOf` / `allOf` / `$ref`.
fn is_object_schema(schema: &Value) -> bool {
    let Some(obj) = schema.as_object() else { return false };
    match obj.get("type") {
        Some(t) => t == "object",
        None => !["oneOf", "anyOf", "allOf", "$ref"].iter().any(|k| obj.contains_key(*k)),
    }
}

/// `true` when the schema itself declares a property named `kubeclaw_rationale`. Only the TOP-LEVEL `properties` are checked:
/// a property of that name nested deeper (inside a sub-object, an `items` schema or a combinator branch) is a different
/// argument and does not count.
pub fn declares(schema: &Value) -> bool {
    schema.get("properties").and_then(|p| p.get(NAME)).is_some()
}

/// A copy of `schema` with the optional `kubeclaw_rationale` string property added, or `None` (skip) when the schema is not an object
/// schema or already declares the name. `required` and `additionalProperties` are left as they are.
pub fn inject(schema: &Value) -> Option<Value> {
    if !is_object_schema(schema) || declares(schema) {
        return None;
    }
    let mut out = schema.clone();
    let obj = out.as_object_mut()?;
    let props = obj.entry("properties").or_insert_with(|| Value::Object(Default::default()));
    // a non-object `properties` is malformed: leave the schema alone rather than guess
    props.as_object_mut()?.insert(NAME.to_string(), serde_json::json!({"type": "string", "description": DESCRIPTION}));
    Some(out)
}

/// Sanitizes the model's text (control and format characters dropped, whitespace collapsed, NFC) and caps it at `MAX_CHARS`
/// characters INCLUDING a trailing `…` added only when it was cut. `None` when nothing is left.
pub fn sanitize(raw: &str) -> Option<String> {
    // No cap inside the sanitizer: truncation is detected here, on the sanitized text, independent of its own trim.
    let s = super::hooks::sanitize_user_message(raw, usize::MAX)?;
    if s.chars().count() <= MAX_CHARS {
        return Some(s);
    }
    let mut cut: String = s.chars().take(MAX_CHARS - 1).collect();
    cut.truncate(cut.trim_end().len());
    cut.push('…');
    Some(cut)
}

/// Takes `kubeclaw_rationale` out of a call's top-level arguments and returns it sanitized. When the tool's own schema declares the
/// name (`tool_declares_it`), the argument is the tool's own: nothing is touched and `None` returns. Otherwise the key is removed
/// whenever `arguments` is an object, and a non-string, empty, or empty-after-sanitizing value gives `None`.
pub fn strip(tool_declares_it: bool, arguments: &mut Value) -> Option<String> {
    if tool_declares_it {
        return None;
    }
    let removed = arguments.as_object_mut()?.remove(NAME)?;
    sanitize(removed.as_str()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn prop() -> Value {
        json!({"type": "string", "description": DESCRIPTION})
    }

    #[test]
    fn injects_into_an_object_schema_and_leaves_the_rest() {
        let s = json!({"type":"object","properties":{"a":{"type":"integer"}},"required":["a"],"additionalProperties":false});
        let out = inject(&s).unwrap();
        assert_eq!(out["properties"][NAME], prop());
        assert_eq!(out["properties"]["a"], json!({"type":"integer"}));
        assert_eq!(out["required"], json!(["a"]), "required unchanged");
        assert_eq!(out["additionalProperties"], json!(false), "additionalProperties:false kept");
        assert!(s["properties"].get(NAME).is_none(), "the input is not modified");
    }

    #[test]
    fn creates_properties_when_absent() {
        let out = inject(&json!({"type":"object"})).unwrap();
        assert_eq!(out, json!({"type":"object","properties":{NAME: prop()}}));
    }

    #[test]
    fn a_schema_with_no_type_is_an_object_schema() {
        let out = inject(&json!({"properties":{"a":{}}})).unwrap();
        assert_eq!(out["properties"][NAME], prop());
        assert!(inject(&json!({})).is_some());
    }

    #[test]
    fn composite_ref_and_non_object_schemas_are_skipped() {
        for s in [
            json!({"oneOf":[{"type":"object"}]}),
            json!({"anyOf":[{"type":"object"}]}),
            json!({"allOf":[{"type":"object"}]}),
            json!({"$ref":"#/defs/x"}),
            json!({"type":"string"}),
            json!({"type":["object","null"]}),
            json!(true),
            json!(null),
        ] {
            assert!(inject(&s).is_none(), "{s}");
        }
    }

    #[test]
    fn a_predeclared_name_is_skipped() {
        let s = json!({"type":"object","properties":{NAME:{"type":"integer"}}});
        assert!(declares(&s));
        assert!(inject(&s).is_none());
        assert!(!declares(&json!({"type":"object"})));
    }

    #[test]
    fn strip_removes_and_returns_the_sanitized_text() {
        let mut a = json!({"x":1, NAME: "  to\nlist\u{202e} files "});
        assert_eq!(strip(false, &mut a).as_deref(), Some("to list files"));
        assert_eq!(a, json!({"x":1}));
    }

    #[test]
    fn strip_absent_changes_nothing() {
        let mut a = json!({"x":1});
        assert_eq!(strip(false, &mut a), None);
        assert_eq!(a, json!({"x":1}));
        let mut not_object = json!([1, 2]);
        assert_eq!(strip(false, &mut not_object), None);
        assert_eq!(not_object, json!([1, 2]));
    }

    #[test]
    fn strip_non_string_empty_and_empty_after_sanitize_are_none_but_removed() {
        for v in [json!(5), json!(null), json!({"a":1}), json!(""), json!("   \n\t"), json!("\u{200b}\u{202e}")] {
            let mut a = json!({"x":1, NAME: v});
            assert_eq!(strip(false, &mut a), None, "{v}");
            assert_eq!(a, json!({"x":1}), "{v}: key still removed");
        }
    }

    #[test]
    fn strip_leaves_a_tools_own_property_alone() {
        let mut a = json!({NAME: "mine"});
        assert_eq!(strip(true, &mut a), None);
        assert_eq!(a, json!({NAME: "mine"}));
    }

    #[test]
    fn the_cap_counts_chars_with_the_ellipsis_inside_500() {
        // multi-byte: 3-byte chars, so a byte cut would split one
        let long = "é".repeat(700);
        let out = sanitize(&long).unwrap();
        assert_eq!(out.chars().count(), 500);
        assert!(out.ends_with('…'));
        assert_eq!(out.chars().filter(|c| *c == 'é').count(), 499);
        let cjk = "漢".repeat(501);
        let out = sanitize(&cjk).unwrap();
        assert_eq!(out.chars().count(), 500);
        assert!(out.ends_with('…'));
        // exactly 500 is kept whole, no ellipsis
        let exact = "漢".repeat(500);
        assert_eq!(sanitize(&exact).unwrap(), exact);
        // a space at the cut point is not left before the ellipsis
        let spaced = format!("{} {}", "a".repeat(498), "b".repeat(50));
        let out = sanitize(&spaced).unwrap();
        assert!(out.chars().count() <= 500);
        assert!(out.ends_with("a…"), "{out}");
        // the spec-review case: 500 chars, a space as char 501, then more text
        let s = format!("{} {}", "a".repeat(500), "b".repeat(50));
        let out = sanitize(&s).unwrap();
        assert!(out.ends_with('…'), "{out}");
        assert!(out.chars().count() <= 500);
        // 500 chars then ONE trailing space: nothing is cut, no ellipsis
        let s = format!("{} ", "a".repeat(500));
        assert_eq!(sanitize(&s).unwrap(), "a".repeat(500));
        // char 501 is whitespace and more follows
        let s = format!("{}  \n {}", "a".repeat(500), "b");
        assert!(sanitize(&s).unwrap().ends_with('…'));
    }
}
