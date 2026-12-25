//! The one door every capability or registry tool schema is compiled through before it is evaluated.
//!
//! A capability's `inputSchema` and `outputSchema` are untrusted text. `compile_capability_schema` reduces them to the
//! bounded subset (`kubeclaw_proto::schema_subset`); a schema outside it is accepted by the platform but never evaluated
//! (fail open): the call goes through, the counter `kubeclaw_capability_schema_unvalidated_total{kind,reason}` moves and one
//! WARN per (capability, tool, schema) is logged.
//!
//! A capability-supplied schema (not a registry one, which an operator wrote) that holds a `pattern` or `patternProperties` also costs regular-expression work per validation, which grows with
//! the instance. `within_pattern_bound` therefore lets such a schema evaluate only instances of at most 4 KiB serialized; a
//! larger one is not validated (reason `instance_too_large_for_patterns`). The worst accepted patterns then cost about 0.35 s of
//! CPU per validation; typical schemas about a millisecond.

use kubeclaw_metrics::CounterVec;
use kubeclaw_proto::{
    schema_subset::{ALL_REASONS, REASON_PATTERN_DROPPED},
    ArgsSchema, CompileError,
};
use serde_json::Value;
use std::collections::HashSet;
use std::hash::Hash;
use std::sync::Mutex;

/// The largest serialized instance a schema with patterns is evaluated against, in bytes.
pub const MAX_PATTERN_INSTANCE_BYTES: usize = 4 * 1024;
/// Metric reason for an instance over `MAX_PATTERN_INSTANCE_BYTES` against a patterned schema.
pub const REASON_INSTANCE_TOO_LARGE: &str = "instance_too_large_for_patterns";
/// Distinct warn-once keys kept before the set is cleared (at worst a warning repeats).
const SEEN_CAP: usize = 4_096;

static UNVALIDATED: CounterVec = CounterVec::new(
    "kubeclaw_capability_schema_unvalidated_total",
    "Capability or registry tool schemas not evaluated, by schema kind (input, output, registry) and reason (outside the validated subset, or an instance too large for a schema with patterns).",
    &["kind", "reason"],
);

/// Which schema of a tool is being compiled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaKind {
    /// A capability tool's `inputSchema`.
    Input,
    /// A capability tool's `outputSchema`.
    Output,
    /// A registry tool's `args_json_schema`.
    Registry,
}

impl SchemaKind {
    const ALL: [SchemaKind; 3] = [SchemaKind::Input, SchemaKind::Output, SchemaKind::Registry];

    pub fn label(self) -> &'static str {
        match self {
            SchemaKind::Input => "input",
            SchemaKind::Output => "output",
            SchemaKind::Registry => "registry",
        }
    }
}

/// Where a schema comes from: what the metric and the warning name.
#[derive(Debug, Clone, Copy)]
pub struct SchemaSite<'a> {
    pub kind: SchemaKind,
    pub capability: &'a str,
    pub tool: &'a str,
}

/// Counts one schema or instance that was not validated.
pub fn record_unvalidated(kind: SchemaKind, reason: &str) {
    UNVALIDATED.add(&[kind.label(), reason], 1);
}

/// One digest of (capability, tool, schema bytes, kind, reason): the warn-once key.
fn warn_key(site: &SchemaSite<'_>, schema: &Value, reason: &str) -> u64 {
    use std::hash::Hasher as _;
    /// Hashes what is written to it, so the schema is never serialized into a string.
    struct HashWriter<'a>(&'a mut std::collections::hash_map::DefaultHasher);
    impl std::io::Write for HashWriter<'_> {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.write(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (site.capability, site.tool, site.kind.label(), reason).hash(&mut h);
    let _ = serde_json::to_writer(HashWriter(&mut h), schema);
    h.finish()
}

/// Warnings logged by this process per capability (the warn-once set lets only the first of each key through).
static WARNED: Mutex<Option<std::collections::HashMap<String, u64>>> = Mutex::new(None);

/// How many schema warnings this process has logged for `capability`; tests read it to prove warn-once across calls.
pub fn warnings_logged(capability: &str) -> u64 {
    let w = WARNED.lock().unwrap_or_else(|p| p.into_inner());
    w.as_ref()
        .and_then(|m| m.get(capability))
        .copied()
        .unwrap_or(0)
}

/// True the first time `(capability, tool, schema, kind, reason)` is seen in this process.
fn first_time(site: &SchemaSite<'_>, schema: &Value, reason: &str) -> bool {
    static SEEN: Mutex<Option<HashSet<u64>>> = Mutex::new(None);
    let key = warn_key(site, schema, reason);
    let mut seen = SEEN.lock().unwrap_or_else(|p| p.into_inner());
    let set = seen.get_or_insert_with(Default::default);
    if set.len() >= SEEN_CAP {
        set.clear();
    }
    let first = set.insert(key);
    if first {
        let mut w = WARNED.lock().unwrap_or_else(|p| p.into_inner());
        let m = w.get_or_insert_with(Default::default);
        if m.len() < SEEN_CAP {
            *m.entry(site.capability.to_string()).or_default() += 1;
        }
    }
    first
}

/// `text` cut to `max` characters, for a library message that can quote the capability's schema.
fn log_text(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// The tool name as logged: a capability controls it, so it is cut to 64 characters.
fn log_name(tool: &str) -> String {
    tool.chars().take(64).collect()
}

/// Compiles `schema` inside the bounded subset. `None` means "not validated": the metric has moved and the warning has been logged
/// (once per capability, tool and schema).
pub fn compile_capability_schema(
    kind: SchemaKind,
    capability: &str,
    tool: &str,
    schema: &Value,
) -> Option<ArgsSchema> {
    let err = match ArgsSchema::compile_checked(schema) {
        Ok(compiled) => {
            if compiled.dropped_patterns() > 0 {
                note_dropped_patterns(kind, capability, tool, schema, compiled.dropped_patterns());
            }
            return Some(compiled);
        }
        Err(e) => e,
    };
    let reason = err.reason();
    record_unvalidated(kind, reason);
    let site = SchemaSite {
        kind,
        capability,
        tool,
    };
    if first_time(&site, schema, reason) {
        let what = match kind {
            SchemaKind::Input | SchemaKind::Registry => "input",
            SchemaKind::Output => "output",
        };
        match err {
            CompileError::Outside(_) => tracing::warn!(
                capability,
                tool = %log_name(tool),
                reason,
                "tool {what} schema is outside the validated subset; it is not validated"
            ),
            CompileError::Invalid(e) => tracing::warn!(
                capability, tool = %log_name(tool), error = %log_text(&e.to_string(), 256),
                "tool {what} schema does not compile; it is not validated"
            ),
        }
    }
    None
}

/// A schema whose `pattern` keywords could not all be taken is still validated, without them: counts it and warns once.
fn note_dropped_patterns(
    kind: SchemaKind,
    capability: &str,
    tool: &str,
    schema: &Value,
    dropped: usize,
) {
    record_unvalidated(kind, REASON_PATTERN_DROPPED);
    let site = SchemaSite {
        kind,
        capability,
        tool,
    };
    if first_time(&site, schema, REASON_PATTERN_DROPPED) {
        tracing::warn!(
            capability,
            tool = %log_name(tool),
            dropped,
            "tool schema has pattern keywords outside the validated subset; those patterns are not checked, the rest of the schema is"
        );
    }
}

/// Whether `instance` may be evaluated against `compiled`: always for a registry schema; for a capability schema, unless it holds patterns and the instance serializes
/// to more than `MAX_PATTERN_INSTANCE_BYTES`; then it is counted, warned about once, and not evaluated.
pub fn within_pattern_bound(
    site: &SchemaSite<'_>,
    schema: &Value,
    compiled: &ArgsSchema,
    instance: &Value,
) -> bool {
    // Registry schemas are written by the operator, so they stay fully validated at any size.
    if site.kind == SchemaKind::Registry
        || !compiled.has_patterns()
        || serialized_len_at_most(instance, MAX_PATTERN_INSTANCE_BYTES)
    {
        return true;
    }
    record_unvalidated(site.kind, REASON_INSTANCE_TOO_LARGE);
    if first_time(site, schema, REASON_INSTANCE_TOO_LARGE) {
        tracing::warn!(
            capability = site.capability,
            tool = %log_name(site.tool),
            limit = MAX_PATTERN_INSTANCE_BYTES,
            "a value is too large to check against a tool schema with patterns; it is not validated"
        );
    }
    false
}

/// Whether the compact JSON of `v` is at most `limit` bytes, without building it.
fn serialized_len_at_most(v: &Value, limit: usize) -> bool {
    struct Count(usize, usize);
    impl std::io::Write for Count {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0 += b.len();
            if self.0 > self.1 {
                return Err(std::io::Error::other("over"));
            }
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Count(0, limit), v).is_ok()
}

/// Renders the family with every kind and reason present.
pub fn render(out: &mut String) {
    for kind in SchemaKind::ALL {
        for reason in ALL_REASONS
            .iter()
            .copied()
            .chain([REASON_INSTANCE_TOO_LARGE])
        {
            UNVALIDATED.with(&[kind.label(), reason]);
        }
    }
    UNVALIDATED.render(out);
}

/// Tests that read a counter back hold this for their whole body: the counters are process-wide.
#[cfg(test)]
pub(crate) static COUNTERS: Mutex<()> = Mutex::new(());

/// The current count of one (kind, reason), read back from the rendered family.
#[cfg(test)]
pub(crate) fn unvalidated_count(kind: SchemaKind, reason: &str) -> u64 {
    let mut out = String::new();
    render(&mut out);
    let prefix = format!(
        "kubeclaw_capability_schema_unvalidated_total{{kind=\"{}\",reason=\"{reason}\"}} ",
        kind.label()
    );
    out.lines()
        .find_map(|l| l.strip_prefix(&prefix))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cycle() -> Value {
        json!({"$defs": {"a": {"$ref": "#/$defs/a"}}, "$ref": "#/$defs/a"})
    }

    #[test]
    fn a_schema_outside_the_subset_is_not_validated_and_counted() {
        let _g = COUNTERS.lock().unwrap_or_else(|p| p.into_inner());
        let before = unvalidated_count(SchemaKind::Input, "recursive_ref");
        assert!(compile_capability_schema(SchemaKind::Input, "c-count", "t", &cycle()).is_none());
        assert_eq!(
            unvalidated_count(SchemaKind::Input, "recursive_ref"),
            before + 1
        );
    }

    #[test]
    fn a_schema_inside_the_subset_compiles_and_still_refuses() {
        let s = json!({"type": "object", "properties": {"n": {"type": "integer"}}});
        let c = compile_capability_schema(SchemaKind::Input, "c", "t", &s).expect("in the subset");
        assert!(c.is_valid(&json!({"n": 1})));
        assert!(!c.is_valid(&json!({"n": "x"})));
    }

    #[test]
    fn first_time_is_once_per_capability_tool_and_schema() {
        let s = json!({"title": "once-per-hash"});
        let site = SchemaSite {
            kind: SchemaKind::Input,
            capability: "c-once",
            tool: "t",
        };
        assert!(first_time(&site, &s, "recursive_ref"));
        assert!(!first_time(&site, &s, "recursive_ref"));
        // another tool, another schema and another reason each warn again
        let other_tool = SchemaSite { tool: "u", ..site };
        assert!(first_time(&other_tool, &s, "recursive_ref"));
        assert!(first_time(
            &site,
            &json!({"title": "different"}),
            "recursive_ref"
        ));
        assert!(first_time(&site, &s, "too_large"));
    }

    #[test]
    fn the_counter_moves_with_kind_and_reason() {
        let _g = COUNTERS.lock().unwrap_or_else(|p| p.into_inner());
        let kinds = [SchemaKind::Input, SchemaKind::Output, SchemaKind::Registry];
        for k in kinds {
            let before = unvalidated_count(k, "recursive_ref");
            compile_capability_schema(k, "c-kind", "t", &cycle());
            assert_eq!(unvalidated_count(k, "recursive_ref"), before + 1, "{k:?}");
        }
        let before = unvalidated_count(SchemaKind::Output, "remote_ref");
        let remote = json!({"$ref": "https://example.invalid/s.json"});
        compile_capability_schema(SchemaKind::Output, "c-kind", "t", &remote);
        assert_eq!(
            unvalidated_count(SchemaKind::Output, "remote_ref"),
            before + 1
        );
    }

    #[test]
    fn a_refused_pattern_is_dropped_and_the_rest_is_validated() {
        let _g = COUNTERS.lock().unwrap_or_else(|p| p.into_inner());
        let s = json!({"type":"object","required":["id"],"properties":{"id":{"type":"string","pattern":"^[0-9a-f]{128}$"}}});
        let before = unvalidated_count(SchemaKind::Input, REASON_PATTERN_DROPPED);
        let c = compile_capability_schema(SchemaKind::Input, "c-drop", "t", &s)
            .expect("the schema is still validated");
        assert_eq!(
            unvalidated_count(SchemaKind::Input, REASON_PATTERN_DROPPED),
            before + 1
        );
        // The pattern is gone: a 200-character id is accepted; the other keywords still refuse.
        assert!(c.is_valid(&json!({"id": "x".repeat(200)})));
        assert!(!c.is_valid(&json!({})), "required still enforced");
        assert!(!c.is_valid(&json!({"id": 5})), "type still enforced");
        // Only a pattern that is dropped moves the counter; a kept one does not.
        let kept = json!({"type":"object","properties":{"id":{"pattern":"^a"}}});
        let before = unvalidated_count(SchemaKind::Input, REASON_PATTERN_DROPPED);
        assert!(compile_capability_schema(SchemaKind::Input, "c-drop", "t2", &kept).is_some());
        assert_eq!(
            unvalidated_count(SchemaKind::Input, REASON_PATTERN_DROPPED),
            before
        );
        // With every pattern dropped no regular-expression work remains, so the instance bound does not apply.
        assert!(!c.has_patterns());
    }

    #[test]
    fn a_refused_pattern_properties_key_still_leaves_the_schema_unvalidated() {
        let _g = COUNTERS.lock().unwrap_or_else(|p| p.into_inner());
        let s = json!({"type":"object","patternProperties":{"^[a-z]{200}$":{"type":"string"}},"additionalProperties":false});
        let before = unvalidated_count(SchemaKind::Input, "pattern_unsupported");
        assert!(compile_capability_schema(SchemaKind::Input, "c-drop", "t3", &s).is_none());
        assert_eq!(
            unvalidated_count(SchemaKind::Input, "pattern_unsupported"),
            before + 1
        );
    }

    #[test]
    fn render_lists_every_kind_and_reason() {
        let mut out = String::new();
        render(&mut out);
        for k in SchemaKind::ALL {
            for r in ALL_REASONS
                .iter()
                .copied()
                .chain([REASON_INSTANCE_TOO_LARGE])
            {
                let line = format!(
                    "kubeclaw_capability_schema_unvalidated_total{{kind=\"{}\",reason=\"{r}\"}} ",
                    k.label()
                );
                assert!(out.contains(&line), "{line}");
            }
        }
    }

    #[test]
    fn instance_bound_applies_only_with_patterns() {
        let _g = COUNTERS.lock().unwrap_or_else(|p| p.into_inner());
        let site = SchemaSite {
            kind: SchemaKind::Input,
            capability: "c-bound",
            tool: "t",
        };
        let patterned =
            json!({"type": "object", "properties": {"a": {"type": "string", "pattern": "^a"}}});
        let plain = json!({"type": "object", "properties": {"a": {"type": "string"}}});
        let big = json!({"a": "a".repeat(MAX_PATTERN_INSTANCE_BYTES)});
        let small = json!({"a": "a"});
        let p = ArgsSchema::compile_checked(&patterned).unwrap();
        let q = ArgsSchema::compile_checked(&plain).unwrap();
        assert!(p.has_patterns() && !q.has_patterns());
        let before = unvalidated_count(SchemaKind::Input, REASON_INSTANCE_TOO_LARGE);
        assert!(within_pattern_bound(&site, &patterned, &p, &small));
        assert!(!within_pattern_bound(&site, &patterned, &p, &big));
        assert!(within_pattern_bound(&site, &plain, &q, &big));
        assert_eq!(
            unvalidated_count(SchemaKind::Input, REASON_INSTANCE_TOO_LARGE),
            before + 1
        );
    }

    #[derive(Clone, Default)]
    struct Sink(std::sync::Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Sink {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Sink {
        type Writer = Sink;
        fn make_writer(&'a self) -> Sink {
            self.clone()
        }
    }

    #[test]
    fn a_recursive_schema_warns_once_per_capability_tool_and_schema() {
        let _g = COUNTERS.lock().unwrap_or_else(|p| p.into_inner());
        let sink = Sink::default();
        let sub = tracing_subscriber::fmt()
            .with_writer(sink.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(sub, || {
            for _ in 0..3 {
                assert!(
                    compile_capability_schema(SchemaKind::Output, "c-warn", "t1", &cycle())
                        .is_none()
                );
            }
            compile_capability_schema(SchemaKind::Output, "c-warn", "t2", &cycle());
        });
        let text = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
        let warns = text
            .lines()
            .filter(|l| l.contains("WARN") && l.contains("c-warn"))
            .count();
        assert_eq!(warns, 2, "one per tool, not one per call: {text}");
    }

    /// Every place a schema validator can be built or the guarded type named is on a short allowlist, so a new unguarded build
    /// (or a new use of the type) fails here.
    #[test]
    fn the_sources_build_validators_only_through_the_guard() {
        let lib = format!("json{}", "schema");
        let library_tokens = [
            lib.clone(),
            format!("validator{}for", "_"),
            format!("{lib}::options"),
            format!("Validator{}new", "::"),
        ];
        let type_token = format!("Args{}", "Schema");
        // The registry PUT check builds a validator too: only its route and proto may name it.
        let put_token = format!("validate_args_{}", "json_schema");
        // The library and its validators: the proto schema modules and the OpenAPI response checker.
        let library_ok = |rel: &str| {
            (rel.starts_with("proto/src/schema") && rel.ends_with(".rs"))
                || rel == "coordinator/src/admin/openapi/check.rs"
        };
        // The guarded type: all of proto, the guard itself, and the per-tool cache that holds the compiled schema.
        let type_ok = |rel: &str| {
            rel.starts_with("proto/src/")
                || rel == "coordinator/src/schema_guard.rs"
                || rel == "coordinator/src/turn/tools.rs"
        };
        let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut hits = Vec::new();
        let mut files = Vec::new();
        for krate in std::fs::read_dir(&crates).unwrap().flatten() {
            let mut stack = vec![krate.path().join("src")];
            while let Some(dir) = stack.pop() {
                let Ok(rd) = std::fs::read_dir(&dir) else {
                    continue;
                };
                for e in rd.flatten() {
                    let p = e.path();
                    if p.is_dir() {
                        stack.push(p);
                    } else if p.extension().is_some_and(|x| x == "rs") {
                        files.push(p);
                    }
                }
            }
        }
        assert!(
            files.len() > 100,
            "the scan found too few sources: {}",
            files.len()
        );
        for p in files {
            let rel = p
                .strip_prefix(&crates)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let text = std::fs::read_to_string(&p).unwrap_or_default();
            // Comment lines (`//`, `///`, `//!`) never build anything.
            let code: String = text
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n");
            if !library_ok(&rel) {
                for t in &library_tokens {
                    if code.contains(t.as_str()) {
                        hits.push(format!("{rel}: {t}"));
                    }
                }
            }
            if !(rel == "coordinator/src/admin/registry_routes.rs" || rel.starts_with("proto/src/"))
                && code.contains(put_token.as_str())
            {
                hits.push(format!("{rel}: {put_token}"));
            }
            if !type_ok(&rel) && code.contains(type_token.as_str()) {
                hits.push(format!("{rel}: {type_token}"));
            }
        }
        assert!(
            hits.is_empty(),
            "compile capability schemas through schema_guard: {hits:?}"
        );
    }

    #[test]
    fn a_registry_schema_is_validated_at_any_size() {
        let _g = COUNTERS.lock().unwrap_or_else(|p| p.into_inner());
        let site = SchemaSite {
            kind: SchemaKind::Registry,
            capability: "registry",
            tool: "t",
        };
        let patterned =
            json!({"type": "object", "properties": {"a": {"type": "string", "pattern": "^a"}}});
        let c = ArgsSchema::compile_checked(&patterned).unwrap();
        let big = json!({"a": "b".repeat(MAX_PATTERN_INSTANCE_BYTES * 2)});
        assert!(within_pattern_bound(&site, &patterned, &c, &big));
        assert!(!c.is_valid(&big), "and the bad value is refused");
        let capability = SchemaSite {
            kind: SchemaKind::Input,
            ..site
        };
        assert!(
            !within_pattern_bound(&capability, &patterned, &c, &big),
            "a capability schema is bounded"
        );
    }

    #[test]
    fn a_long_tool_name_is_truncated_in_the_warning() {
        let _g = COUNTERS.lock().unwrap_or_else(|p| p.into_inner());
        let sink = Sink::default();
        let sub = tracing_subscriber::fmt()
            .with_writer(sink.clone())
            .with_ansi(false)
            .finish();
        let tool = "x".repeat(10_000);
        tracing::subscriber::with_default(sub, || {
            compile_capability_schema(SchemaKind::Input, "c-long", &tool, &cycle());
        });
        let text = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
        assert!(
            text.contains("c-long") && text.contains(&"x".repeat(64)),
            "{text}"
        );
        assert!(
            !text.contains(&"x".repeat(65)),
            "the tool name is cut to 64 characters"
        );
    }
}
