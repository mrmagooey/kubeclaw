//! The single validation of a rule, shared by the admin PUT and the tests (docs/specs/2026-11-29-v2-tool-output-rules.md 6.3). A
//! `FieldError`'s message never repeats the matcher value, beyond the `regex` crate's own error text for a pattern it rejects.

use kubeclaw_store::tool_output_rule::{Matcher, NewRule, ToolOutputRule};
use serde_json::Value;

use super::engine;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldError {
    /// The JSON path of the offending field: `name`, `matcher.value`, `tools[1]`, ...
    pub field: String,
    pub message: String,
}

impl FieldError {
    fn new(field: impl Into<String>, message: impl Into<String>) -> Self {
        FieldError { field: field.into(), message: message.into() }
    }
}

/// A validated rule: `tools` sorted and de-duplicated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidRule(pub NewRule);

const MAX_VALUE_BYTES: usize = 1024;
const MAX_TOOLS: usize = 64;
const MAX_TOOL_NAME: usize = 128;
const MAX_LABEL: usize = 40;
const MAX_NAME: usize = 64;

fn valid_name(s: &str) -> bool {
    (1..=MAX_NAME).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// A tool name as the model sees it: `[A-Za-z0-9_./:-]{1,128}`.
pub(crate) fn valid_tool_name(s: &str) -> bool {
    (1..=MAX_TOOL_NAME).contains(&s.len())
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b':' | b'-'))
}

fn valid_label(s: &str) -> bool {
    (1..=MAX_LABEL).contains(&s.chars().count()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'_' | b'-'))
}

fn only_keys(obj: &serde_json::Map<String, Value>, allowed: &[&str], prefix: &str) -> Result<(), FieldError> {
    for key in obj.keys() {
        if !allowed.contains(&key.as_str()) {
            // The key is the caller's own field name; it is not a secret and it is what the caller needs to fix.
            return Err(FieldError::new(format!("{prefix}{key}"), "unknown field"));
        }
    }
    Ok(())
}

fn string_field<'a>(obj: &'a serde_json::Map<String, Value>, key: &str, field: &str) -> Result<&'a str, FieldError> {
    match obj.get(key) {
        Some(Value::String(s)) => Ok(s),
        Some(_) => Err(FieldError::new(field, "must be a string")),
        None => Err(FieldError::new(field, "is required")),
    }
}

/// Validates a PUT body for the rule `path_name`.
pub fn validate(path_name: &str, body: &Value) -> Result<ValidRule, FieldError> {
    let Value::Object(obj) = body else {
        return Err(FieldError::new("body", "must be a JSON object"));
    };
    only_keys(obj, &["name", "matcher", "action", "tools", "label", "rich", "enabled", "apply_to_nested"], "")?;

    let name = string_field(obj, "name", "name")?;
    if !valid_name(name) {
        return Err(FieldError::new("name", "must be 1 to 64 characters from a-z, 0-9, _ and -"));
    }
    if name != path_name {
        return Err(FieldError::new("name", "must equal the name in the path"));
    }

    let Some(matcher) = obj.get("matcher") else {
        return Err(FieldError::new("matcher", "is required"));
    };
    let Value::Object(matcher) = matcher else {
        return Err(FieldError::new("matcher", "must be an object"));
    };
    only_keys(matcher, &["kind", "value"], "matcher.")?;
    let kind = string_field(matcher, "kind", "matcher.kind")?;
    if kind != "literal" && kind != "regex" {
        return Err(FieldError::new("matcher.kind", "must be literal or regex"));
    }
    let value = string_field(matcher, "value", "matcher.value")?;
    if value.is_empty() || value.len() > MAX_VALUE_BYTES {
        return Err(FieldError::new("matcher.value", "must be 1 to 1024 bytes"));
    }
    if kind == "regex" {
        engine::compile_regex(value).map_err(|e| FieldError::new("matcher.value", format!("invalid regex: {e}")))?;
    }

    let action = string_field(obj, "action", "action")?;
    if action != "redact" && action != "withhold" {
        return Err(FieldError::new("action", "must be redact or withhold"));
    }

    let tools = validate_tools(obj.get("tools"))?;

    let label = match obj.get("label") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if valid_label(s) => Some(s.clone()),
        Some(Value::String(_)) => {
            return Err(FieldError::new("label", "must be 1 to 40 characters from A-Z, a-z, 0-9, space, _ and -"));
        }
        Some(_) => return Err(FieldError::new("label", "must be a string")),
    };

    let rich = match obj.get("rich") {
        None => "keep",
        Some(Value::String(s)) if s == "keep" => "keep",
        Some(Value::String(s)) if s == "drop" => "drop",
        Some(_) => return Err(FieldError::new("rich", "must be keep or drop")),
    };

    let enabled = match obj.get("enabled") {
        None => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(FieldError::new("enabled", "must be a boolean")),
    };

    let apply_to_nested = match obj.get("apply_to_nested") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(FieldError::new("apply_to_nested", "must be a boolean")),
    };

    Ok(ValidRule(NewRule {
        name: name.to_string(),
        matcher: Matcher { kind: kind.to_string(), value: value.to_string() },
        action: action.to_string(),
        tools,
        label,
        rich: rich.to_string(),
        enabled,
        apply_to_nested,
    }))
}

fn validate_tools(v: Option<&Value>) -> Result<Vec<String>, FieldError> {
    let Some(v) = v else {
        return Err(FieldError::new("tools", "is required"));
    };
    let Value::Array(items) = v else {
        return Err(FieldError::new("tools", "must be a list of tool names, or [\"*\"]"));
    };
    if items.is_empty() || items.len() > MAX_TOOLS {
        return Err(FieldError::new("tools", "must hold 1 to 64 entries"));
    }
    let mut out: Vec<String> = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        let field = format!("tools[{i}]");
        let Value::String(s) = item else {
            return Err(FieldError::new(field, "must be a string"));
        };
        if s != "*" && !valid_tool_name(s) {
            return Err(FieldError::new(field, "must be a tool name of 1 to 128 characters from A-Z, a-z, 0-9, _ . / : and -"));
        }
        out.push(s.clone());
    }
    out.sort();
    out.dedup();
    if out.len() > 1 {
        if let Some(i) = items.iter().position(|t| t == "*") {
            return Err(FieldError::new(format!("tools[{i}]"), "* is only allowed alone"));
        }
    }
    Ok(out)
}

/// Whether the candidate rule set (the stored rules with the one being saved applied) can be built into one `RegexSet` and one
/// automaton. Individual rules were validated one by one; this is the combined-size check. The message is the one a PUT answers with.
pub fn compile_check(rules: &[ToolOutputRule]) -> Result<(), FieldError> {
    let (patterns, literals) = enabled_matchers(rules);
    if !patterns.is_empty() && engine::build_set(&patterns).is_err() {
        return Err(FieldError::new(
            "matcher.value",
            format!(
                "the {} enabled regex rules are too large to compile together; Unicode classes with counted repeats such as \\w{{n}} or \\d{{n}} are \
                 expensive, so prefer [A-Za-z0-9_] or (?-u:\\w); disabling or deleting a rule frees room",
                patterns.len()
            ),
        ));
    }
    if !literals.is_empty() && engine::build_literals(&literals).is_err() {
        return Err(FieldError::new(
            "matcher.value",
            format!("the {} enabled literal rules are too large to compile together; disabling or deleting a rule frees room", literals.len()),
        ));
    }
    Ok(())
}

/// [`compile_check`] for a PUT of the rule `putting`: when the stored set was already uncompilable without it (a direct database edit),
/// the message says so, so the operator knows this PUT is not to blame.
pub fn compile_check_put(candidate: &[ToolOutputRule], putting: &str) -> Result<(), FieldError> {
    let Err(e) = compile_check(candidate) else { return Ok(()) };
    let others: Vec<ToolOutputRule> = candidate.iter().filter(|r| r.name != putting).cloned().collect();
    if compile_check(&others).is_err() {
        return Err(FieldError::new(
            "matcher.value",
            format!(
                "the stored rule set is already too large to compile without this rule (edited in the database?): DELETE rules until it fits (a PUT that only disables one can also be rejected); {}",
                e.message
            ),
        ));
    }
    Err(e)
}

fn enabled_matchers(rules: &[ToolOutputRule]) -> (Vec<String>, Vec<String>) {
    let mut patterns = Vec::new();
    let mut literals = Vec::new();
    for r in rules.iter().filter(|r| r.enabled) {
        match r.matcher.kind.as_str() {
            "regex" if engine::compile_regex(&r.matcher.value).is_ok() => patterns.push(r.matcher.value.clone()),
            "literal" if !r.matcher.value.is_empty() => literals.push(r.matcher.value.clone()),
            _ => {}
        }
    }
    (patterns, literals)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn body(extra: Value) -> Value {
        let mut b = json!({"name": "r1", "matcher": {"kind": "literal", "value": "hunter2"}, "action": "redact", "tools": ["a__b"]});
        for (k, v) in extra.as_object().unwrap() {
            b[k] = v.clone();
        }
        b
    }

    fn err(path: &str, b: Value) -> FieldError {
        validate(path, &b).unwrap_err()
    }

    #[test]
    fn validate_defaults() {
        let ValidRule(r) = validate("r1", &body(json!({}))).unwrap();
        assert_eq!((r.rich.as_str(), r.enabled, r.label.as_deref()), ("keep", true, None));
        assert_eq!(r.tools, ["a__b"]);
    }

    #[test]
    fn validate_name_must_match_path_and_pattern() {
        assert_eq!(err("other", body(json!({}))).field, "name");
        for bad in ["", "Upper", "has space", "dot.dot", &"n".repeat(65)] {
            assert_eq!(err(bad, body(json!({"name": bad}))).field, "name", "{bad:?}");
        }
        assert!(validate(&"n".repeat(64), &body(json!({"name": "n".repeat(64)}))).is_ok());
        assert!(validate("a-b_9", &body(json!({"name": "a-b_9"}))).is_ok());
        let mut missing = body(json!({}));
        missing.as_object_mut().unwrap().remove("name");
        assert_eq!(err("r1", missing).field, "name");
        assert_eq!(err("r1", body(json!({"name": 5}))).field, "name");
    }

    #[test]
    fn validate_value_bounds() {
        let with = |v: String| body(json!({"matcher": {"kind": "literal", "value": v}}));
        assert!(validate("r1", &with("x".repeat(1024))).is_ok());
        assert_eq!(err("r1", with("x".repeat(1025))).field, "matcher.value");
        assert_eq!(err("r1", with(String::new())).field, "matcher.value");
        // Bytes, not characters: 513 two-byte characters are 1026 bytes.
        assert_eq!(err("r1", with("é".repeat(513))).field, "matcher.value");
        assert_eq!(err("r1", body(json!({"matcher": {"kind": "glob", "value": "x"}}))).field, "matcher.kind");
        assert_eq!(err("r1", body(json!({"matcher": {"kind": "literal"}}))).field, "matcher.value");
        assert_eq!(err("r1", body(json!({"matcher": "x"}))).field, "matcher");
    }

    #[test]
    fn validate_kind_action_rich_enabled_label() {
        assert_eq!(err("r1", body(json!({"action": "delete"}))).field, "action");
        assert_eq!(err("r1", body(json!({"rich": "maybe"}))).field, "rich");
        assert_eq!(err("r1", body(json!({"enabled": "yes"}))).field, "enabled");
        let ok = validate("r1", &body(json!({"action": "withhold", "rich": "drop", "enabled": false, "label": "Api key_1-x"}))).unwrap().0;
        assert_eq!((ok.action.as_str(), ok.rich.as_str(), ok.enabled, ok.label.as_deref()), ("withhold", "drop", false, Some("Api key_1-x")));
        assert!(validate("r1", &body(json!({"label": "x".repeat(40)}))).is_ok());
        assert_eq!(err("r1", body(json!({"label": "x".repeat(41)}))).field, "label");
        for bad in ["", "a:b", "a/b", "é", "a\nb", "[x]"] {
            assert_eq!(err("r1", body(json!({"label": bad}))).field, "label", "{bad:?}");
        }
        assert_eq!(err("r1", body(json!({"label": 3}))).field, "label");
        assert!(validate("r1", &body(json!({"label": null}))).unwrap().0.label.is_none());
    }

    #[test]
    fn validate_tools() {
        assert_eq!(validate("r1", &body(json!({"tools": ["*"]}))).unwrap().0.tools, ["*"]);
        assert_eq!(validate("r1", &body(json!({"tools": ["*", "*"]}))).unwrap().0.tools, ["*"]);
        assert_eq!(validate("r1", &body(json!({"tools": ["b", "a", "b", "kubeclaw/run_agent", "c:d.e-f_g"]}))).unwrap().0.tools, ["a", "b", "c:d.e-f_g", "kubeclaw/run_agent"]);
        assert_eq!(err("r1", body(json!({"tools": ["*", "a"]}))).field, "tools[0]");
        assert_eq!(err("r1", body(json!({"tools": ["a", "*"]}))).field, "tools[1]");
        assert_eq!(err("r1", body(json!({"tools": []}))).field, "tools");
        let many: Vec<String> = (0..65).map(|i| format!("t{i}")).collect();
        assert_eq!(err("r1", body(json!({"tools": many}))).field, "tools");
        let sixty_four: Vec<String> = (0..64).map(|i| format!("t{i}")).collect();
        assert!(validate("r1", &body(json!({"tools": sixty_four}))).is_ok());
        assert_eq!(err("r1", body(json!({"tools": ["ok", "a b"]}))).field, "tools[1]");
        assert_eq!(err("r1", body(json!({"tools": ["x".repeat(129)]}))).field, "tools[0]");
        assert!(validate("r1", &body(json!({"tools": ["x".repeat(128)]}))).is_ok());
        assert_eq!(err("r1", body(json!({"tools": ["web*"]}))).field, "tools[0]");
        assert_eq!(err("r1", body(json!({"tools": [""]}))).field, "tools[0]");
        assert_eq!(err("r1", body(json!({"tools": [1]}))).field, "tools[0]");
        assert_eq!(err("r1", body(json!({"tools": "a"}))).field, "tools");
        let mut missing = body(json!({}));
        missing.as_object_mut().unwrap().remove("tools");
        assert_eq!(err("r1", missing).field, "tools");
    }

    #[test]
    fn validate_unknown_field_names_the_field() {
        assert_eq!(err("r1", body(json!({"surprise": 1}))).field, "surprise");
        assert_eq!(err("r1", body(json!({"matcher": {"kind": "literal", "value": "x", "flags": "i"}}))).field, "matcher.flags");
        assert_eq!(err("r1", json!([1])).field, "body");
    }

    #[test]
    fn validate_regex_limits() {
        let regex = |p: &str| body(json!({"matcher": {"kind": "regex", "value": p}}));
        assert!(validate("r1", &regex("sk-[A-Za-z0-9]{32}")).is_ok());
        assert!(validate("r1", &regex("(?i)tok(en)?[0-9]+")).is_ok());
        // Over the compiled-size limit: a counted repetition of a counted repetition.
        assert_eq!(err("r1", regex(r"[a-z]{1000}{1000}")).field, "matcher.value");
        assert_eq!(err("r1", regex(r"\w{1000}\w{1000}\w{1000}\w{1000}\w{1000}")).field, "matcher.value");
        assert_eq!(err("r1", regex("(unclosed")).field, "matcher.value");
        for empty in ["a*", "(?:)", "^", "$", "x?"] {
            let e = err("r1", regex(empty));
            assert_eq!(e.field, "matcher.value", "{empty}");
            assert!(e.message.contains("empty string"), "{empty}: {}", e.message);
        }
        assert_eq!(err("r1", regex(r"(?-u)\xff")).field, "matcher.value");
        assert_eq!(err("r1", regex(r"(?-u)[\x80-\xff]")).field, "matcher.value");
    }

    #[test]
    fn validate_never_echoes_the_value_beyond_the_regex_message() {
        // A literal is never in an error, whatever the failing field.
        let secret = "TOPSECRET-literal-value";
        for b in [
            body(json!({"matcher": {"kind": "literal", "value": secret}, "action": "nope"})),
            body(json!({"matcher": {"kind": "literal", "value": secret}, "tools": []})),
            body(json!({"matcher": {"kind": "literal", "value": secret}, "label": "bad!"})),
            body(json!({"matcher": {"kind": "literal", "value": secret}, "name": "other"})),
            body(json!({"matcher": {"kind": "weird", "value": secret}})),
            body(json!({"matcher": {"kind": "literal", "value": secret, "extra": 1}})),
        ] {
            let e = validate("r1", &b).unwrap_err();
            assert!(!e.message.contains(secret) && !e.field.contains(secret), "{e:?}");
        }
        // A regex rejected for a reason other than its own syntax (empty match) is not quoted either.
        let e = err("r1", body(json!({"matcher": {"kind": "regex", "value": "(?:TOPSECRET)*"}})));
        assert!(!e.message.contains("TOPSECRET"), "{e:?}");
    }

    fn stored(name: &str, kind: &str, value: &str) -> ToolOutputRule {
        ToolOutputRule {
            name: name.into(),
            matcher: Matcher { kind: kind.into(), value: value.into() },
            action: "redact".into(),
            tools: vec!["*".into()],
            label: None,
            rich: "keep".into(),
            enabled: true,
            apply_to_nested: false,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn compile_check_rejects_a_set_too_large() {
        let small: Vec<_> = (0..5).map(|i| stored(&format!("r{i}"), "regex", &format!("key{i}[a-z]{{10}}"))).collect();
        assert!(compile_check(&small).is_ok());
        assert!(compile_check(&[]).is_ok());
        // Each of these compiles alone; 100 together exceed what one set may hold.
        let pattern = |i: usize| format!(r"\w{{20}}k{i}");
        assert!(engine::compile_regex(&pattern(0)).is_ok(), "the premise: one rule compiles alone");
        assert!(compile_check(&[stored("r0", "regex", &pattern(0))]).is_ok());
        let big: Vec<_> = (0..100).map(|i| stored(&format!("r{i}"), "regex", &pattern(i))).collect();
        let e = compile_check(&big).unwrap_err();
        assert_eq!(e.field, "matcher.value");
        assert!(e.message.starts_with("the 100 enabled regex rules are too large to compile together"), "{}", e.message);
        assert!(e.message.contains("(?-u:\\w)") && e.message.contains("disabling or deleting"), "{}", e.message);
        // A PUT into an already-too-large stored set says the PUT is not to blame.
        let again = compile_check_put(&big, "r0").unwrap_err();
        assert!(again.message.contains("already too large") && again.message.contains("DELETE rules"), "{}", again.message);
        let mut fits = big.clone();
        fits.truncate(1);
        assert!(compile_check_put(&fits, "r0").is_ok());
        // Disabled rules are not part of the set.
        let mut off = big;
        off.iter_mut().for_each(|r| r.enabled = false);
        assert!(compile_check(&off).is_ok());
    }
}
