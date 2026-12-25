//! The bounded subset of JSON Schema that capability and registry tool schemas are validated in.
//!
//! A schema supplied by a capability or an operator is untrusted text. The `jsonschema` library follows `$ref`
//! recursively (a cyclic schema overflows the stack), has no work limit (a chain of definitions that each use the next
//! twice expands exponentially), and accepts regular expressions with unbounded backtracking. `inline_bounded` reduces
//! a schema to a copy with every local `$ref` replaced by its target and every limit checked while the copy is built,
//! so the work done is proportional to the limits, never to the shape an author chose. Anything it cannot reduce is
//! refused with a reason; the caller then accepts the schema but does not validate against it.

use serde_json::{Map, Value};

/// Serialised size of the source schema.
pub const MAX_SOURCE_BYTES: usize = 65_536;
/// Subschema nodes in the inlined schema (references count once per use).
pub const MAX_NODES: usize = 1_024;
/// Serialised size of the inlined schema.
pub const MAX_EXPANDED_BYTES: usize = 65_536;
/// Nesting depth of the inlined schema, the root being depth 1.
pub const MAX_DEPTH: usize = 32;
/// `pattern` values plus `patternProperties` keys in the inlined schema.
pub const MAX_PATTERNS: usize = 16;
/// Compiled-program size limit for one pattern, in bytes.
pub const PATTERN_SIZE_LIMIT: usize = 64 * 1024;
/// Largest counted repetition (`{n}`, `{n,m}`) a pattern may use.
pub const MAX_REPEAT: u32 = 100;
/// Group nesting limit for one pattern.
pub const PATTERN_NEST_LIMIT: u32 = 32;
/// Bytes in one pattern.
pub const MAX_PATTERN_BYTES: usize = 1_024;

/// Every label `SubsetRefusal::reason` and `CompileError::reason` can produce (the metric label set).
pub const ALL_REASONS: [&str; 14] = [
    "too_large",
    "too_many_nodes",
    "too_deep",
    "remote_ref",
    "unresolved_ref",
    "recursive_ref",
    "ref_with_siblings",
    "forbidden_keyword",
    "unevaluated",
    "too_many_patterns",
    "pattern_too_long",
    "pattern_unsupported",
    REASON_PATTERN_DROPPED,
    "invalid",
];

/// Metric reason for a schema that is validated except for `pattern` keywords the subset could not take (each is dropped
/// from the inlined copy). Not a refusal: the schema still compiles.
pub const REASON_PATTERN_DROPPED: &str = "pattern_dropped";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubsetRefusal {
    TooLarge,
    TooManyNodes,
    TooDeep,
    RemoteRef,
    UnresolvedRef,
    RecursiveRef,
    RefWithSiblings,
    ForbiddenKeyword,
    Unevaluated,
    TooManyPatterns,
    PatternTooLong,
    PatternUnsupported,
}

impl SubsetRefusal {
    pub fn reason(&self) -> &'static str {
        match self {
            SubsetRefusal::TooLarge => "too_large",
            SubsetRefusal::TooManyNodes => "too_many_nodes",
            SubsetRefusal::TooDeep => "too_deep",
            SubsetRefusal::RemoteRef => "remote_ref",
            SubsetRefusal::UnresolvedRef => "unresolved_ref",
            SubsetRefusal::RecursiveRef => "recursive_ref",
            SubsetRefusal::RefWithSiblings => "ref_with_siblings",
            SubsetRefusal::ForbiddenKeyword => "forbidden_keyword",
            SubsetRefusal::Unevaluated => "unevaluated",
            SubsetRefusal::TooManyPatterns => "too_many_patterns",
            SubsetRefusal::PatternTooLong => "pattern_too_long",
            SubsetRefusal::PatternUnsupported => "pattern_unsupported",
        }
    }
}

type Walk<T> = Result<T, SubsetRefusal>;

/// Keywords whose value is one schema.
const SINGLE: [&str; 8] = [
    "additionalItems",
    "additionalProperties",
    "contains",
    "propertyNames",
    "not",
    "if",
    "then",
    "else",
];
/// Keywords whose value is an array of schemas.
const LISTS: [&str; 4] = ["prefixItems", "allOf", "anyOf", "oneOf"];
/// Keywords whose value is a map from a name to a schema.
const MAPS: [&str; 3] = ["properties", "patternProperties", "dependentSchemas"];
/// Annotations a `$ref` object may carry; they are dropped with the reference.
const REF_ANNOTATIONS: [&str; 7] = [
    "$comment",
    "title",
    "description",
    "default",
    "examples",
    "deprecated",
    "readOnly",
];
const KNOWN_DRAFTS: [&str; 5] = [
    "http://json-schema.org/draft-04/schema",
    "http://json-schema.org/draft-06/schema",
    "http://json-schema.org/draft-07/schema",
    "https://json-schema.org/draft/2019-09/schema",
    "https://json-schema.org/draft/2020-12/schema",
];

/// Reduces `schema` to its bounded form: every local `$ref` replaced by a copy of its target, `$defs` and
/// `definitions` removed, all limits checked while building. See the module comment for why.
pub fn inline_bounded(schema: &Value) -> Walk<Value> {
    inline_bounded_counted(schema).map(|i| i.value)
}

/// A schema reduced to the bounded subset.
#[derive(Debug, Clone, PartialEq)]
pub struct Inlined {
    pub value: Value,
    /// `pattern` values plus `patternProperties` keys the inlined copy holds.
    pub patterns: usize,
    /// `pattern` keywords left out of the copy, with the first one's cause (`None`: nothing was dropped).
    pub dropped: Option<(usize, SubsetRefusal)>,
}

/// `inline_bounded`, also returning how many patterns the inlined copy holds and which `pattern` keywords were dropped.
///
/// A `pattern` keyword that the probe refuses (unsupported syntax, a repeat over `MAX_REPEAT`, a word boundary, the size or
/// nest limit, too long) or that is beyond `MAX_PATTERNS` is dropped from the copy and the rest of the schema is kept: a
/// dropped keyword accepts more, never less, so no valid instance is refused. `patternProperties` keys are not dropped
/// (dropping one would change which properties `additionalProperties` sees), so a refused key still refuses the schema.
pub fn inline_bounded_counted(schema: &Value) -> Walk<Inlined> {
    let source = serde_json::to_string(schema).map_or(usize::MAX, |s| s.len());
    if source > MAX_SOURCE_BYTES {
        return Err(SubsetRefusal::TooLarge);
    }
    let mut w = Walker {
        root: schema,
        nodes: 0,
        bytes: 0,
        patterns: 0,
        dropped: None,
        inverted: 0,
        // The root is being inlined from the start, so a reference back to it is a cycle.
        stack: vec![String::new()],
    };
    let mut out = w.schema(schema, 1)?;
    // A root that is itself a `$ref` is replaced by its target; keep the draft it declared.
    if let (Some(draft), Some(o)) = (schema.get("$schema"), out.as_object_mut()) {
        o.entry("$schema").or_insert_with(|| draft.clone());
    }
    let expanded = serde_json::to_string(&out).map_or(usize::MAX, |s| s.len());
    if expanded > MAX_EXPANDED_BYTES {
        return Err(SubsetRefusal::TooLarge);
    }
    Ok(Inlined {
        value: out,
        patterns: w.patterns,
        dropped: w.dropped,
    })
}

struct Walker<'a> {
    root: &'a Value,
    nodes: usize,
    bytes: usize,
    patterns: usize,
    dropped: Option<(usize, SubsetRefusal)>,
    /// How many of `not`, `oneOf`, `if`, `contains` enclose the schema being walked.
    inverted: usize,
    /// Canonical pointers of the targets being inlined right now.
    stack: Vec<String>,
}

impl<'a> Walker<'a> {
    fn node(&mut self, depth: usize) -> Walk<()> {
        if depth > MAX_DEPTH {
            return Err(SubsetRefusal::TooDeep);
        }
        self.nodes += 1;
        if self.nodes > MAX_NODES {
            return Err(SubsetRefusal::TooManyNodes);
        }
        Ok(())
    }

    fn add_bytes(&mut self, n: usize) -> Walk<()> {
        self.bytes = self.bytes.saturating_add(n);
        if self.bytes > MAX_EXPANDED_BYTES {
            return Err(SubsetRefusal::TooLarge);
        }
        Ok(())
    }

    /// One schema position.
    fn schema(&mut self, v: &'a Value, depth: usize) -> Walk<Value> {
        match v {
            Value::Object(m) => self.object(m, depth),
            // A boolean schema; anything else is not a schema, and the library will say so when it builds.
            other => {
                self.node(depth)?;
                self.add_bytes(other.to_string().len())?;
                Ok(other.clone())
            }
        }
    }

    fn object(&mut self, m: &'a Map<String, Value>, depth: usize) -> Walk<Value> {
        check_keywords(m)?;
        if let Some(r) = m.get("$ref") {
            return self.reference(m, r, depth);
        }
        self.node(depth)?;
        let mut out = Map::new();
        for (k, v) in m {
            self.add_bytes(k.len())?;
            let key = k.as_str();
            if key == "$defs"
                || key == "definitions"
                || (key == "pattern" && self.dropped_pattern(v)?)
            {
                continue;
            }
            // Under these keywords a dropped pattern would make the schema stricter, not looser.
            let inverting = matches!(key, "not" | "oneOf" | "if" | "contains");
            self.inverted += usize::from(inverting);
            let copied = if SINGLE.contains(&key) {
                self.schema(v, depth + 1)?
            } else if key == "items" {
                self.list_or_schema(v, depth)?
            } else if LISTS.contains(&key) {
                self.list(v, depth)?
            } else if MAPS.contains(&key) || key == "dependencies" {
                self.map(key, v, depth)?
            } else {
                self.add_bytes(v.to_string().len())?;
                v.clone()
            };
            self.inverted -= usize::from(inverting);
            out.insert(k.clone(), copied);
        }
        Ok(Value::Object(out))
    }

    fn list_or_schema(&mut self, v: &'a Value, depth: usize) -> Walk<Value> {
        match v {
            Value::Array(_) => self.list(v, depth),
            _ => self.schema(v, depth + 1),
        }
    }

    fn list(&mut self, v: &'a Value, depth: usize) -> Walk<Value> {
        let Value::Array(items) = v else {
            return self.data(v);
        };
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            out.push(self.schema(item, depth + 1)?);
        }
        Ok(Value::Array(out))
    }

    fn map(&mut self, key: &str, v: &'a Value, depth: usize) -> Walk<Value> {
        let Value::Object(entries) = v else {
            return self.data(v);
        };
        let mut out = Map::new();
        for (name, sub) in entries {
            self.add_bytes(name.len())?;
            if key == "patternProperties" {
                self.probe(name)?;
            }
            // `dependencies` maps a name to a schema or to a list of names; only the schema form is walked.
            let copied = if key == "dependencies" && sub.is_array() {
                self.data(sub)?
            } else {
                self.schema(sub, depth + 1)?
            };
            out.insert(name.clone(), copied);
        }
        Ok(Value::Object(out))
    }

    fn data(&mut self, v: &Value) -> Walk<Value> {
        self.add_bytes(v.to_string().len())?;
        Ok(v.clone())
    }

    /// Probes a `pattern` keyword value; `true` when the keyword must be left out of the copy (the cause is recorded). Dropping widens
    /// what the schema accepts only where the keyword is not under `not`, `oneOf`, `if` or `contains` (there it would narrow it, or
    /// flip a branch), so under those the refusal stands and the whole schema is not validated.
    fn dropped_pattern(&mut self, v: &Value) -> Walk<bool> {
        let Value::String(p) = v else {
            return Ok(false);
        };
        let before = self.patterns;
        let Err(cause) = self.probe(p) else {
            return Ok(false);
        };
        if self.inverted > 0 {
            return Err(cause);
        }
        self.patterns = before;
        let (n, first) = self.dropped.unwrap_or((0, cause));
        self.dropped = Some((n + 1, first));
        Ok(true)
    }

    fn probe(&mut self, pattern: &str) -> Walk<()> {
        if pattern.len() > MAX_PATTERN_BYTES {
            return Err(SubsetRefusal::PatternTooLong);
        }
        self.patterns += 1;
        if self.patterns > MAX_PATTERNS {
            return Err(SubsetRefusal::TooManyPatterns);
        }
        // The raw text, exactly as the validator will read it: any rewrite here would let the probe and the
        // validator see different patterns. The limits keep a pattern the engine accepts from being costly to run.
        let hir = regex_syntax::ParserBuilder::new()
            .nest_limit(PATTERN_NEST_LIMIT)
            .build()
            .parse(pattern)
            .map_err(|_| SubsetRefusal::PatternUnsupported)?;
        if !cheap(&hir) {
            return Err(SubsetRefusal::PatternUnsupported);
        }
        regex::RegexBuilder::new(pattern)
            .size_limit(PATTERN_SIZE_LIMIT)
            .nest_limit(PATTERN_NEST_LIMIT)
            .build()
            .map(|_| ())
            .map_err(|_| SubsetRefusal::PatternUnsupported)
    }

    fn reference(&mut self, m: &Map<String, Value>, r: &Value, depth: usize) -> Walk<Value> {
        let sibling = m.keys().any(|k| {
            !(k == "$ref"
                || k == "$defs"
                || k == "definitions"
                || k == "$schema"
                || REF_ANNOTATIONS.contains(&k.as_str()))
        });
        if sibling {
            return Err(SubsetRefusal::RefWithSiblings);
        }
        let Value::String(r) = r else {
            return Err(SubsetRefusal::UnresolvedRef);
        };
        let (canonical, target) = resolve(self.root, r)?;
        if self.stack.contains(&canonical) {
            return Err(SubsetRefusal::RecursiveRef);
        }
        // Each hop costs one level and one node, so a chain of bare references is bounded like any other nesting.
        if depth + 1 > MAX_DEPTH {
            return Err(SubsetRefusal::TooDeep);
        }
        self.nodes += 1;
        if self.nodes > MAX_NODES {
            return Err(SubsetRefusal::TooManyNodes);
        }
        self.stack.push(canonical);
        let inlined = self.schema(target, depth + 1);
        self.stack.pop();
        inlined
    }
}

/// Whether a parsed pattern avoids the constructs that make evaluation costly: word-boundary assertions (they send
/// the validator's fallback engine into backtracking) and counted repetition above `MAX_REPEAT`.
fn cheap(hir: &regex_syntax::hir::Hir) -> bool {
    use regex_syntax::hir::{HirKind, Look};
    match hir.kind() {
        HirKind::Look(l) => !matches!(
            l,
            Look::WordAscii
                | Look::WordAsciiNegate
                | Look::WordUnicode
                | Look::WordUnicodeNegate
                | Look::WordStartAscii
                | Look::WordEndAscii
                | Look::WordStartUnicode
                | Look::WordEndUnicode
                | Look::WordStartHalfAscii
                | Look::WordEndHalfAscii
                | Look::WordStartHalfUnicode
                | Look::WordEndHalfUnicode
        ),
        HirKind::Repetition(r) => r.max.unwrap_or(r.min) <= MAX_REPEAT && cheap(&r.sub),
        HirKind::Capture(c) => cheap(&c.sub),
        HirKind::Concat(v) | HirKind::Alternation(v) => v.iter().all(cheap),
        _ => true,
    }
}

/// Forbidden keywords and `$schema` identifiers on one object.
fn check_keywords(m: &Map<String, Value>) -> Walk<()> {
    const FORBIDDEN: [&str; 8] = [
        "$id",
        "id",
        "$anchor",
        "$dynamicRef",
        "$dynamicAnchor",
        "$recursiveRef",
        "$recursiveAnchor",
        "contentSchema",
    ];
    if m.keys().any(|k| FORBIDDEN.contains(&k.as_str())) {
        return Err(SubsetRefusal::ForbiddenKeyword);
    }
    if let Some(d) = m.get("$schema") {
        let known = d.as_str().is_some_and(|s| {
            let s = s.strip_suffix('#').unwrap_or(s);
            KNOWN_DRAFTS.contains(&s)
        });
        if !known {
            return Err(SubsetRefusal::ForbiddenKeyword);
        }
    }
    if m.contains_key("unevaluatedProperties") || m.contains_key("unevaluatedItems") {
        return Err(SubsetRefusal::Unevaluated);
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Pos {
    /// At a schema object (or boolean).
    Schema,
    /// At a map whose values are schemas.
    Named,
    /// At an array whose elements are schemas.
    Indexed,
}

/// Resolves a same-document reference to the schema it names and its canonical pointer (decoded, re-escaped).
fn resolve<'a>(root: &'a Value, r: &str) -> Walk<(String, &'a Value)> {
    if r == "#" {
        return Ok((String::new(), root));
    }
    let Some(fragment) = r.strip_prefix("#/") else {
        return Err(SubsetRefusal::RemoteRef);
    };
    let decoded = percent_decode(fragment).ok_or(SubsetRefusal::UnresolvedRef)?;
    let mut cur = root;
    let mut pos = Pos::Schema;
    let mut canonical = String::new();
    for raw in decoded.split('/') {
        let token = raw.replace("~1", "/").replace("~0", "~");
        canonical.push('/');
        canonical.push_str(&token.replace('~', "~0").replace('/', "~1"));
        let next = match (pos, cur) {
            (Pos::Schema, Value::Object(o)) => {
                let k = token.as_str();
                let next_pos = if k == "properties"
                    || k == "patternProperties"
                    || k == "dependentSchemas"
                    || k == "dependencies"
                    || k == "$defs"
                    || k == "definitions"
                {
                    Pos::Named
                } else if LISTS.contains(&k) {
                    Pos::Indexed
                } else if SINGLE.contains(&k) {
                    Pos::Schema
                } else if k == "items" {
                    if matches!(o.get(k), Some(Value::Array(_))) {
                        Pos::Indexed
                    } else {
                        Pos::Schema
                    }
                } else {
                    return Err(SubsetRefusal::UnresolvedRef);
                };
                pos = next_pos;
                o.get(k)
            }
            (Pos::Named, Value::Object(o)) => {
                pos = Pos::Schema;
                o.get(&token)
            }
            (Pos::Indexed, Value::Array(a)) => {
                pos = Pos::Schema;
                token.parse::<usize>().ok().and_then(|i| a.get(i))
            }
            _ => None,
        };
        cur = next.ok_or(SubsetRefusal::UnresolvedRef)?;
    }
    match (pos, cur) {
        (Pos::Schema, Value::Object(_) | Value::Bool(_)) => Ok((canonical, cur)),
        _ => Err(SubsetRefusal::UnresolvedRef),
    }
}

fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ArgsSchema;
    use serde_json::json;

    /// What the walk made of a schema holding one `pattern`: whether the keyword was dropped, and why.
    fn pattern_outcome(p: &str) -> Option<SubsetRefusal> {
        let r = inline_bounded_counted(&json!({"type":"string","pattern": p}))
            .expect("a pattern never refuses the schema");
        assert_eq!(r.value.get("pattern").is_none(), r.dropped.is_some(), "{p}");
        assert_eq!(r.patterns, usize::from(r.dropped.is_none()), "{p}");
        r.dropped.map(|(n, why)| {
            assert_eq!(n, 1);
            why
        })
    }

    fn refusal(v: Value) -> SubsetRefusal {
        inline_bounded(&v).expect_err("schema must be refused")
    }

    #[test]
    fn two_node_ref_cycle_is_recursive_ref() {
        let s =
            json!({"$ref":"#/$defs/a","$defs":{"a":{"$ref":"#/$defs/b"},"b":{"$ref":"#/$defs/a"}}});
        assert_eq!(inline_bounded(&s), Err(SubsetRefusal::RecursiveRef));
        // A longer cycle that never touches the root.
        let s = json!({"properties":{"x":{"$ref":"#/$defs/a"}},"$defs":{
            "a":{"properties":{"n":{"$ref":"#/$defs/b"}}},
            "b":{"properties":{"n":{"$ref":"#/$defs/c"}}},
            "c":{"properties":{"n":{"$ref":"#/$defs/a"}}}}});
        assert_eq!(inline_bounded(&s), Err(SubsetRefusal::RecursiveRef));
    }

    #[test]
    fn self_reference_through_properties_is_recursive_ref() {
        let s = json!({"type":"object","properties":{"child":{"$ref":"#"}}});
        assert_eq!(refusal(s), SubsetRefusal::RecursiveRef);
        let s = json!({"$defs":{"node":{"type":"object","properties":{
            "kids":{"type":"array","items":{"$ref":"#/$defs/node"}}}}},
            "$ref":"#/$defs/node"});
        assert_eq!(refusal(s), SubsetRefusal::RecursiveRef);
        // The same target reached by a differently spelled pointer is still the same target.
        let s =
            json!({"$defs":{"n":{"properties":{"k":{"$ref":"#/%24defs/n"}}}},"$ref":"#/$defs/n"});
        assert_eq!(refusal(s), SubsetRefusal::RecursiveRef);
    }

    #[test]
    fn dependent_schemas_and_dependencies_recursion_is_recursive_ref() {
        let s = json!({"type":"object","dependentSchemas":{"a":{"$ref":"#"}}});
        assert_eq!(refusal(s), SubsetRefusal::RecursiveRef);
        let s = json!({"type":"object","dependencies":{"a":{"$ref":"#"}}});
        assert_eq!(refusal(s), SubsetRefusal::RecursiveRef);
        // The array form of `dependencies` is data, not a schema.
        let s = json!({"type":"object","dependencies":{"a":["b"]}});
        assert!(inline_bounded(&s).is_ok());
    }

    #[test]
    fn deep_definition_chain_with_double_use_is_refused_by_node_count() {
        fn chain(n: usize) -> Value {
            let mut defs = Map::new();
            for i in 0..n {
                let body = if i + 1 < n {
                    let next = format!("#/$defs/d{}", i + 1);
                    json!({"allOf":[{"$ref":next},{"$ref":next}]})
                } else {
                    json!({"type":"string"})
                };
                defs.insert(format!("d{i}"), body);
            }
            json!({"$ref":"#/$defs/d0","$defs":defs})
        }
        let t = std::time::Instant::now();
        // 64 definitions nest far past the depth limit once expanded, so depth trips first; both refuse at once.
        assert_eq!(refusal(chain(64)), SubsetRefusal::TooDeep);
        // Shallow enough for depth (two levels per definition), exponential in nodes: the node count stops it.
        assert_eq!(refusal(chain(14)), SubsetRefusal::TooManyNodes);
        assert!(t.elapsed() < std::time::Duration::from_secs(1));
        // Wide rather than deep: one allOf fanning out past the cap.
        let wide = json!({"allOf": (0..=MAX_NODES).map(|_| json!({})).collect::<Vec<_>>()});
        assert_eq!(refusal(wide), SubsetRefusal::TooManyNodes);
    }

    #[test]
    fn deep_ref_chain_is_too_deep() {
        let mut defs = Map::new();
        for i in 0..60 {
            let body = if i + 1 < 60 {
                json!({"properties":{"x":{"$ref": format!("#/$defs/d{}", i + 1)}}})
            } else {
                json!({"type":"string"})
            };
            defs.insert(format!("d{i}"), body);
        }
        assert_eq!(
            refusal(json!({"$ref":"#/$defs/d0","$defs":defs})),
            SubsetRefusal::TooDeep
        );
    }

    fn nested(levels: usize) -> Value {
        let mut v = json!({"type":"string"});
        for _ in 1..levels {
            v = json!({"properties":{"a":v}});
        }
        v
    }

    fn padded(total: usize) -> Value {
        let base = json!({"description":""}).to_string().len();
        json!({"description":"x".repeat(total - base)})
    }

    #[test]
    fn limits_hold_at_the_boundary_and_fail_one_past() {
        // Source and expanded bytes.
        assert!(inline_bounded(&padded(MAX_SOURCE_BYTES)).is_ok());
        assert_eq!(
            refusal(padded(MAX_SOURCE_BYTES + 1)),
            SubsetRefusal::TooLarge
        );
        // Nodes: the root plus 1023 children is 1024.
        let nodes = |n: usize| json!({"allOf": (0..n).map(|_| json!({})).collect::<Vec<_>>()});
        assert!(inline_bounded(&nodes(MAX_NODES - 1)).is_ok());
        assert_eq!(refusal(nodes(MAX_NODES)), SubsetRefusal::TooManyNodes);
        // Depth.
        assert!(inline_bounded(&nested(MAX_DEPTH)).is_ok());
        assert_eq!(refusal(nested(MAX_DEPTH + 1)), SubsetRefusal::TooDeep);
        // Patterns.
        let pats = |n: usize| json!({"patternProperties": (0..n).map(|i| (format!("^p{i}$"), json!({}))).collect::<Map<_, _>>()});
        assert!(inline_bounded(&pats(MAX_PATTERNS)).is_ok());
        assert_eq!(
            refusal(pats(MAX_PATTERNS + 1)),
            SubsetRefusal::TooManyPatterns
        );
        let long = |n: usize| json!({"pattern": "a".repeat(n)});
        assert_eq!(
            inline_bounded_counted(&long(MAX_PATTERN_BYTES))
                .unwrap()
                .dropped,
            None
        );
        assert_eq!(
            inline_bounded_counted(&long(MAX_PATTERN_BYTES + 1))
                .unwrap()
                .dropped,
            Some((1, SubsetRefusal::PatternTooLong))
        );
    }

    #[test]
    fn expansion_past_the_byte_limit_is_refused_while_building() {
        // Each use of the definition adds ~20 KiB of data: the source is small, the expansion is not.
        let big = "x".repeat(20_000);
        let s = json!({"$defs":{"d":{"description":big}},
            "allOf":[{"$ref":"#/$defs/d"},{"$ref":"#/$defs/d"},{"$ref":"#/$defs/d"},{"$ref":"#/$defs/d"}]});
        assert_eq!(refusal(s), SubsetRefusal::TooLarge);
    }

    #[test]
    fn forbidden_keyword_table() {
        for k in [
            "$id",
            "id",
            "$anchor",
            "$dynamicRef",
            "$dynamicAnchor",
            "$recursiveRef",
            "$recursiveAnchor",
            "contentSchema",
        ] {
            let bad = json!({"type":"object","properties":{"x":{ k: "v" }}});
            assert_eq!(refusal(bad), SubsetRefusal::ForbiddenKeyword, "{k}");
            // The clean sibling: the same word as a property NAME is only a name.
            let ok = json!({"type":"object","properties":{ k: {"type":"string"} }});
            assert!(inline_bounded(&ok).is_ok(), "{k}");
        }
        for d in [
            "http://json-schema.org/draft-04/schema#",
            "http://json-schema.org/draft-06/schema#",
            "http://json-schema.org/draft-07/schema",
            "https://json-schema.org/draft/2019-09/schema",
            "https://json-schema.org/draft/2020-12/schema",
        ] {
            assert!(
                inline_bounded(&json!({"$schema": d, "type":"object"})).is_ok(),
                "{d}"
            );
        }
        for d in [
            json!("http://example.com/meta"),
            json!("file:///etc/passwd"),
            json!(7),
        ] {
            assert_eq!(
                refusal(json!({"$schema": d})),
                SubsetRefusal::ForbiddenKeyword
            );
        }
    }

    #[test]
    fn id_and_anchor_in_a_referenced_definition_are_refused() {
        let s = json!({"$defs":{"a":{"$anchor":"x","type":"string"}},"properties":{"p":{"$ref":"#/$defs/a"}}});
        assert_eq!(refusal(s), SubsetRefusal::ForbiddenKeyword);
        let s = json!({"$id":"http://example.com/s","type":"object"});
        assert_eq!(refusal(s), SubsetRefusal::ForbiddenKeyword);
    }

    #[test]
    fn unevaluated_properties_and_items_are_refused() {
        let s = json!({"type":"object","unevaluatedProperties":false});
        assert_eq!(refusal(s), SubsetRefusal::Unevaluated);
        let s = json!({"type":"array","items":{"unevaluatedItems":false}});
        assert_eq!(refusal(s), SubsetRefusal::Unevaluated);
        // As a property name it is only a name.
        let s = json!({"type":"object","properties":{"unevaluatedProperties":{"type":"boolean"}}});
        assert!(inline_bounded(&s).is_ok());
    }

    #[test]
    fn ref_table() {
        let doc = |r: &str| {
            json!({"$defs":{"a":{"type":"string"},"b c":{"type":"integer"},"x/y":{"type":"boolean"},"t~":{"type":"null"}},
                   "properties":{"p":{"$ref": r}}})
        };
        let inlined = |r: &str| inline_bounded(&doc(r)).map(|v| v["properties"]["p"].clone());
        assert_eq!(inlined("#/$defs/a"), Ok(json!({"type":"string"})));
        assert_eq!(inlined("#/$defs/b%20c"), Ok(json!({"type":"integer"})));
        assert_eq!(inlined("#/$defs/x~1y"), Ok(json!({"type":"boolean"})));
        assert_eq!(inlined("#/$defs/t~0"), Ok(json!({"type":"null"})));
        assert_eq!(
            inlined("#/properties/p/type"),
            Err(SubsetRefusal::UnresolvedRef)
        );
        // `#` from inside the root is a cycle.
        assert_eq!(inlined("#"), Err(SubsetRefusal::RecursiveRef));
        // Remote, relative and anchor-name references.
        for r in [
            "http://example.com/s.json",
            "other.json#/a",
            "#anchor",
            "",
            "/abs",
        ] {
            assert_eq!(inlined(r), Err(SubsetRefusal::RemoteRef), "{r}");
        }
        // Dangling, and into the map itself.
        assert_eq!(
            inlined("#/$defs/missing"),
            Err(SubsetRefusal::UnresolvedRef)
        );
        assert_eq!(inlined("#/$defs"), Err(SubsetRefusal::UnresolvedRef));
        assert_eq!(inlined("#/properties"), Err(SubsetRefusal::UnresolvedRef));
        assert_eq!(inlined("#/$defs/a/%zz"), Err(SubsetRefusal::UnresolvedRef));
    }

    #[test]
    fn ref_into_an_enum_or_other_data_payload_is_unresolved() {
        for payload in [
            json!({"enum":[{"type":"string"}],"properties":{"p":{"$ref":"#/enum/0"}}}),
            json!({"const":{"type":"string"},"properties":{"p":{"$ref":"#/const"}}}),
            json!({"default":{"type":"string"},"properties":{"p":{"$ref":"#/default"}}}),
            json!({"examples":[{"type":"string"}],"properties":{"p":{"$ref":"#/examples/0"}}}),
            json!({"x-vendor":{"type":"string"},"properties":{"p":{"$ref":"#/x-vendor"}}}),
            json!({"properties":{"p":{"enum":[{"type":"string"}]},"q":{"$ref":"#/properties/p/enum/0"}}}),
        ] {
            assert_eq!(
                refusal(payload.clone()),
                SubsetRefusal::UnresolvedRef,
                "{payload}"
            );
        }
    }

    #[test]
    fn ref_siblings_annotations_dropped_others_refused() {
        let s = json!({"$defs":{"a":{"type":"string"}},
            "properties":{"p":{"$ref":"#/$defs/a","description":"d","title":"t","default":"x"}}});
        assert_eq!(
            inline_bounded(&s).unwrap()["properties"]["p"],
            json!({"type":"string"})
        );
        for sibling in [
            json!({"minLength":3}),
            json!({"type":"integer"}),
            json!({"x-extra":1}),
        ] {
            let mut p = json!({"$ref":"#/$defs/a"});
            p.as_object_mut()
                .unwrap()
                .extend(sibling.as_object().unwrap().clone());
            let s = json!({"$defs":{"a":{"type":"string"}},"properties":{"p":p}});
            assert_eq!(refusal(s), SubsetRefusal::RefWithSiblings);
        }
    }

    #[test]
    fn property_named_ref_and_defs_are_names() {
        let s = json!({"type":"object","properties":{
            "$ref":{"type":"string"},
            "$defs":{"type":"integer"},
            "definitions":{"type":"boolean"}},
            "required":["$ref"]});
        let out = inline_bounded(&s).unwrap();
        assert_eq!(out, s);
        let v = ArgsSchema::compile(&s).unwrap();
        assert!(v.is_valid(&json!({"$ref":"x","$defs":1})));
        assert!(!v.is_valid(&json!({"$ref":1})));
    }

    #[test]
    fn defs_are_dropped_after_inlining() {
        let s = json!({"type":"object","$defs":{"n":{"type":"string"}},"definitions":{"m":{"type":"integer"}},
            "properties":{"a":{"$ref":"#/$defs/n"},"b":{"$ref":"#/definitions/m"}}});
        let out = inline_bounded(&s).unwrap();
        assert!(out.get("$defs").is_none() && out.get("definitions").is_none());
        assert!(!out.to_string().contains("$ref"));
        assert_eq!(out["properties"]["a"], json!({"type":"string"}));
        // No references at all: equal to the input minus the definitions.
        let plain = json!({"type":"object","properties":{"a":{"type":"string","pattern":"^a+$"}}});
        assert_eq!(inline_bounded(&plain).unwrap(), plain);
    }

    #[test]
    fn pattern_table() {
        let pat = |p: &str| pattern_outcome(p).map_or(Ok(()), Err);
        // Lookaround and backreferences are outside the linear-time engine.
        for p in [
            "^(?=a)",
            "(?!x)a",
            "(?<=a)b",
            "(?<!a)b",
            "(a)\\1",
            "(?P<n>a)(?P=n)",
        ] {
            assert_eq!(pat(p), Err(SubsetRefusal::PatternUnsupported), "{p}");
        }
        // Patterns are probed exactly as written.
        assert!(pat("^[a-z]{1,8}$").is_ok());
        assert!(pat("^[a-z]+$").is_ok());
        // `patternProperties` keys are patterns too.
        let s = json!({"patternProperties":{"^(?=a)":{}}});
        assert_eq!(refusal(s), SubsetRefusal::PatternUnsupported);
        // Patterns are counted after inlining: 33 uses of a two-pattern definition is 66.
        let uses: Vec<Value> = (0..33).map(|_| json!({"$ref":"#/$defs/p"})).collect();
        let s =
            json!({"$defs":{"p":{"pattern":"^a$","patternProperties":{"^b$":{}}}},"allOf":uses});
        assert_eq!(refusal(s), SubsetRefusal::TooManyPatterns);
        // Pattern text inside an enum is data.
        assert!(inline_bounded(&json!({"enum":["(?=a)"],"const":"(?=a)"})).is_ok());
        // A non-string `pattern` is left for the library to refuse.
        assert!(inline_bounded(&json!({"pattern": 3})).is_ok());
    }

    #[test]
    fn non_recursive_defs_inline_and_validate() {
        let s = json!({
            "type":"object",
            "$defs":{"name":{"type":"string","minLength":2}},
            "properties":{"first":{"$ref":"#/$defs/name"},"last":{"$ref":"#/$defs/name"}},
            "required":["first"]});
        let v = ArgsSchema::compile_checked(&s).unwrap();
        assert!(v.is_valid(&json!({"first":"Al","last":"Bo"})));
        assert!(!v.is_valid(&json!({"first":"A"})));
        assert!(!v.is_valid(&json!({"first":"Al","last":3})));
        assert!(!v.is_valid(&json!({})));
    }

    #[test]
    fn inlined_schema_agrees_with_the_original() {
        let corpus: Vec<(Value, Vec<Value>, Vec<Value>)> = vec![
            (
                json!({"type":"object","properties":{"q":{"type":"string"}},"required":["q"]}),
                vec![json!({"q":"x"})],
                vec![json!({}), json!({"q":1}), json!([])],
            ),
            (
                json!({"type":"object","properties":{"mode":{"enum":["a","b"]}},"additionalProperties":false}),
                vec![json!({"mode":"a"}), json!({})],
                vec![json!({"mode":"c"}), json!({"other":1})],
            ),
            (
                json!({"type":"object","properties":{"a":{"type":"object","properties":{"b":{"type":"array","items":{"type":"integer","minimum":0}}}}}}),
                vec![json!({"a":{"b":[0,1]}})],
                vec![json!({"a":{"b":[-1]}}), json!({"a":{"b":["x"]}})],
            ),
            (
                json!({"type":"object","properties":{"rows":{"type":"array","items":{"type":"object","properties":{"id":{"type":"integer"}},"required":["id"]}}}}),
                vec![json!({"rows":[{"id":1}]})],
                vec![json!({"rows":[{}]})],
            ),
            (
                json!({"oneOf":[{"type":"object","properties":{"kind":{"const":"a"}},"required":["kind"]},
                                {"type":"object","properties":{"kind":{"const":"b"},"n":{"type":"integer"}},"required":["kind","n"]}]}),
                vec![json!({"kind":"a"}), json!({"kind":"b","n":1})],
                vec![json!({"kind":"b"}), json!({"kind":"c"})],
            ),
            (
                json!({"type":"object","$defs":{"id":{"type":"string","pattern":"^[a-z]{3}$"}},
                       "properties":{"from":{"$ref":"#/$defs/id"},"to":{"$ref":"#/$defs/id"}},"required":["from","to"]}),
                vec![json!({"from":"abc","to":"def"})],
                vec![json!({"from":"abc","to":"DEF"}), json!({"from":"abc"})],
            ),
            (
                json!({"$schema":"http://json-schema.org/draft-07/schema#","type":"object",
                       "definitions":{"pt":{"type":"object","properties":{"x":{"type":"number"},"y":{"type":"number"}},"required":["x","y"]}},
                       "properties":{"a":{"$ref":"#/definitions/pt"},"b":{"$ref":"#/definitions/pt"}}}),
                vec![json!({"a":{"x":1,"y":2},"b":{"x":0,"y":0}})],
                vec![json!({"a":{"x":1}}), json!({"b":3})],
            ),
            (
                json!({"type":"object","$defs":{"s":{"type":"string"}},
                       "properties":{"tags":{"type":"array","items":{"$ref":"#/$defs/s"},"maxItems":2},
                                     "alt":{"anyOf":[{"$ref":"#/$defs/s"},{"type":"null"}]}}}),
                vec![json!({"tags":["a"],"alt":null}), json!({"alt":"x"})],
                vec![
                    json!({"tags":["a","b","c"]}),
                    json!({"tags":[1]}),
                    json!({"alt":1}),
                ],
            ),
            (
                json!({"if":{"properties":{"t":{"const":1}},"required":["t"]},"then":{"required":["a"]},"else":{"required":["b"]}}),
                vec![json!({"t":1,"a":1}), json!({"t":2,"b":1})],
                vec![json!({"t":1}), json!({"t":2})],
            ),
            (
                json!({"type":"object","patternProperties":{"^x-":{"type":"string"}},"additionalProperties":false}),
                vec![json!({"x-a":"v"})],
                vec![json!({"x-a":1}), json!({"y":"v"})],
            ),
        ];
        for (schema, good, bad) in corpus {
            let original = jsonschema::validator_for(&schema).expect("original compiles");
            let inlined_schema = inline_bounded(&schema).expect("in subset");
            let inlined = jsonschema::validator_for(&inlined_schema).expect("inlined compiles");
            for inst in &good {
                assert!(
                    original.is_valid(inst) && inlined.is_valid(inst),
                    "{schema} accepts {inst}"
                );
            }
            for inst in &bad {
                assert!(
                    !original.is_valid(inst) && !inlined.is_valid(inst),
                    "{schema} refuses {inst}"
                );
            }
        }
    }

    #[test]
    fn args_schema_compile_runs_the_subset_first() {
        let cyclic = json!({"type":"object","properties":{"child":{"$ref":"#"}}});
        // 256 KiB would overflow inside the library's recursive reference resolution; the subset check must come first.
        let r = std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || ArgsSchema::compile_checked(&cyclic).err())
            .unwrap()
            .join()
            .expect("compile must not overflow the stack");
        assert_eq!(
            r,
            Some(crate::CompileError::Outside(SubsetRefusal::RecursiveRef))
        );
        let text = ArgsSchema::compile(&json!({"properties":{"c":{"$ref":"#"}}}))
            .err()
            .unwrap();
        assert_eq!(text, "outside the validated subset (recursive_ref)");
        // Inside the subset but not a schema the library accepts.
        let e = ArgsSchema::compile_checked(&json!({"type":"nope"}))
            .err()
            .unwrap();
        assert_eq!(e.reason(), "invalid");
    }

    #[test]
    fn reason_set_is_closed() {
        use SubsetRefusal::*;
        let all = [
            TooLarge,
            TooManyNodes,
            TooDeep,
            RemoteRef,
            UnresolvedRef,
            RecursiveRef,
            RefWithSiblings,
            ForbiddenKeyword,
            Unevaluated,
            TooManyPatterns,
            PatternTooLong,
            PatternUnsupported,
        ];
        let mut names: Vec<&str> = all.iter().map(|r| r.reason()).collect();
        names.push(REASON_PATTERN_DROPPED);
        names.push(crate::CompileError::Invalid(String::new()).reason());
        assert_eq!(names, ALL_REASONS);
        let unique: std::collections::BTreeSet<_> = names.iter().collect();
        assert_eq!(unique.len(), ALL_REASONS.len());
    }

    #[test]
    fn pattern_is_probed_raw_without_rewrites() {
        let unsupported = Some(SubsetRefusal::PatternUnsupported);
        // `[^]` is not valid for the regex engine; the validator reads it differently, so it is dropped as written.
        assert_eq!(pattern_outcome("[^]"), unsupported);
        // A rewrite of `[^]` inside a class would have hidden this real lookahead from the probe.
        assert_eq!(pattern_outcome("[\\[^](?=x)]"), unsupported);
        assert_eq!(pattern_outcome("^[a-z]+$"), None);
        // Record how the engine treats the common superfluous escape of a slash.
        assert_eq!(pattern_outcome("^a\\/b$"), None);
    }

    #[test]
    fn costly_patterns_are_refused_by_the_probe_limits() {
        let pat = |p: &str| pattern_outcome(p).map_or(Ok(()), Err);
        assert_eq!(
            pat("(.{100}){100}x"),
            Err(SubsetRefusal::PatternUnsupported)
        );
        let deep = format!("{}a{}", "(".repeat(40), ")".repeat(40));
        assert_eq!(pat(&deep), Err(SubsetRefusal::PatternUnsupported));
        assert!(pat("^(ab){1,10}$").is_ok());
    }

    #[test]
    fn pure_ref_chain_is_too_deep_without_overflowing() {
        let n = 2000;
        let mut defs = Map::new();
        for i in 0..n {
            let body = if i + 1 < n {
                json!({"$ref": format!("#/$defs/{}", i + 1)})
            } else {
                json!({"type":"string"})
            };
            defs.insert(i.to_string(), body);
        }
        let s = json!({"$ref":"#/$defs/0","$defs":defs});
        let r = std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || inline_bounded(&s))
            .unwrap()
            .join()
            .expect("a ref chain must not overflow the stack");
        assert_eq!(r, Err(SubsetRefusal::TooDeep));
    }

    #[test]
    fn ref_only_fan_out_counts_hops_as_nodes() {
        // Many references to one empty-ish definition: each hop is a node even though the target is tiny.
        let uses: Vec<Value> = (0..600).map(|_| json!({"$ref":"#/$defs/e"})).collect();
        let s = json!({"$defs":{"e":true},"allOf":uses});
        assert_eq!(refusal(s), SubsetRefusal::TooManyNodes);
    }

    #[test]
    fn expanded_bytes_guard_stops_the_walk_early() {
        let big = "x".repeat(20_000);
        let uses: Vec<Value> = (0..400).map(|_| json!({"$ref":"#/$defs/d"})).collect();
        let s = json!({"$defs":{"d":{"description":big}},"allOf":uses});
        let mut w = Walker {
            root: &s,
            nodes: 0,
            bytes: 0,
            patterns: 0,
            dropped: None,
            inverted: 0,
            stack: vec![String::new()],
        };
        assert_eq!(w.schema(&s, 1), Err(SubsetRefusal::TooLarge));
        // Without the guard the walk would copy all 400 (8 MB); with it, it stops one copy past the cap.
        assert!(
            w.bytes <= MAX_EXPANDED_BYTES + 20_100,
            "walked {} bytes",
            w.bytes
        );
        assert!(w.nodes < 10, "built {} nodes", w.nodes);
    }

    #[test]
    fn measured_worst_case_patterns_are_refused() {
        let pat = |p: &str| pattern_outcome(p).map_or(Ok(()), Err);
        // Each of these was measured at seconds per MiB of input against the validator.
        for p in [
            "a[ab]{500}c",
            "[ab]*a[ab]{3500}c",
            "(a?){500}a{500}b",
            "a(?:[ab]{1500}){2}c",
        ] {
            assert_eq!(pat(p), Err(SubsetRefusal::PatternUnsupported), "{p}");
        }
        // Within the repetition cap but over the compiled-size limit (a large Unicode class repeated).
        assert_eq!(pat(r"^\w{100}$"), Err(SubsetRefusal::PatternUnsupported));
        assert!(pat(r"^\w+$").is_ok());
        // The largest counted repetition allowed, and one past.
        assert!(pat("^[ab]{100}$").is_ok());
        assert_eq!(pat("^[ab]{101}$"), Err(SubsetRefusal::PatternUnsupported));
        assert_eq!(pat("^[ab]{1,101}$"), Err(SubsetRefusal::PatternUnsupported));
    }

    #[test]
    fn ordinary_patterns_stay_valid() {
        let pat = |p: &str| pattern_outcome(p).map_or(Ok(()), Err);
        for p in [
            r"^[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}$",
            r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$",
            r"^\d{4}-\d{2}-\d{2}$",
            r"^[a-z0-9-]{1,63}$",
            r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$",
            r"^https?://[^\s/$.?#].[^\s]*$",
        ] {
            assert!(pat(p).is_ok(), "{p}: {:?}", pat(p));
        }
    }

    #[test]
    fn word_boundary_assertions_are_refused_by_parse_not_by_text() {
        let pat = |p: &str| pattern_outcome(p).map_or(Ok(()), Err);
        for p in [r"\bfoo", r"foo\B", r"\<a", r"a\>", r"(?:x|\b)y", r"(a\b)+"] {
            assert_eq!(pat(p), Err(SubsetRefusal::PatternUnsupported), "{p}");
        }
        // An escaped backslash followed by `b` is not an assertion.
        assert!(pat(r"a\\b").is_ok());
    }

    #[test]
    fn seventeen_patterns_are_too_many() {
        let pats = |n: usize| json!({"allOf": (0..n).map(|i| json!({"pattern": format!("^p{i}$")})).collect::<Vec<_>>()});
        let sixteen = inline_bounded_counted(&pats(16)).unwrap();
        assert_eq!((sixteen.patterns, sixteen.dropped), (16, None));
        // The seventeenth `pattern` keyword is dropped, the other sixteen stay.
        let seventeen = inline_bounded_counted(&pats(17)).unwrap();
        assert_eq!(seventeen.patterns, 16);
        assert_eq!(seventeen.dropped, Some((1, SubsetRefusal::TooManyPatterns)));
        // A `patternProperties` key past the cap still refuses the schema (dropping it would change `additionalProperties`).
        let mut s = pats(16);
        s["patternProperties"] = json!({"^x": {}});
        assert_eq!(refusal(s), SubsetRefusal::TooManyPatterns);
    }

    #[test]
    fn a_refused_pattern_is_dropped_and_the_rest_of_the_schema_kept() {
        let s = json!({"type":"object","required":["id"],"properties":{"id":{"type":"string","pattern":"^[0-9a-f]{128}$"}}});
        let r = inline_bounded_counted(&s).unwrap();
        assert_eq!(r.dropped, Some((1, SubsetRefusal::PatternUnsupported)));
        assert_eq!(
            r.value,
            json!({"type":"object","required":["id"],"properties":{"id":{"type":"string"}}})
        );
        let long = json!({"pattern": "a".repeat(MAX_PATTERN_BYTES + 1)});
        assert_eq!(
            inline_bounded_counted(&long).unwrap().dropped,
            Some((1, SubsetRefusal::PatternTooLong))
        );
    }

    #[test]
    fn a_refused_pattern_is_kept_as_a_refusal_where_dropping_would_narrow_the_schema() {
        let bad = "^[0-9a-f]{128}$";
        for s in [
            json!({"not": {"pattern": bad}}),
            json!({"oneOf": [{"pattern": bad}, {"type": "string"}]}),
            json!({"if": {"pattern": bad}, "then": {"type": "string"}}),
            json!({"properties": {"a": {"not": {"anyOf": [{"pattern": bad}]}}}}),
            json!({"contains": {"pattern": bad}, "maxContains": 1}),
        ] {
            assert_eq!(refusal(s.clone()), SubsetRefusal::PatternUnsupported, "{s}");
        }
        // Positive positions still drop; `then` and `else` are not under the condition.
        for s in [
            json!({"anyOf": [{"pattern": bad}]}),
            json!({"allOf": [{"pattern": bad}]}),
            json!({"items": {"pattern": bad}}),
            json!({"if": {"type": "string"}, "then": {"pattern": bad}, "else": {"pattern": bad}}),
            json!({"properties": {"a": {"pattern": bad}}}),
        ] {
            assert!(inline_bounded_counted(&s).unwrap().dropped.is_some(), "{s}");
        }
    }

    #[test]
    fn a_refused_pattern_properties_key_still_refuses_the_schema() {
        let s = json!({"type":"object","patternProperties":{"^[a-z]{200}$":{"type":"string"}},"additionalProperties":false});
        assert_eq!(refusal(s), SubsetRefusal::PatternUnsupported);
    }
}
