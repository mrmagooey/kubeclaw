//! The tool-surface seam of a capability (docs/specs/2026-11-09-v2-capability-tools.md sections 5 and 6): the digest a pin is
//! compared with, the ONE admission function the turn listing, the gateway `/mcp` `tools/list` and the health prober all call, and
//! the surface record the prober stores for the admin view. Nothing here reads a database or dials a server.
use super::McpTool;
use crate::turn::tools::{is_valid_model_tool_name, qualify};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

pub use kubeclaw_store::registry::ToolPolicy;

/// Descriptions in the recorded surface are cut to this many characters (the server's text is data, never sent to a model from here).
pub const SURFACE_DESCRIPTION_MAX_CHARS: usize = 2048;
/// The most serialized bytes of a tool's `annotations` the recorded surface keeps (a server's hints are untrusted data); larger ones are not recorded.
pub const SURFACE_ANNOTATIONS_MAX_BYTES: usize = 4096;

/// Hashed in front of the canonical form. NOTE: changing this prefix, the canonicalizer below or the set of hashed fields breaks
/// every pin an admin has stored; a change needs a new prefix version and a documented migration.
const DIGEST_PREFIX: &str = "kubeclaw.tool.v1\n";

fn write_canonical(v: &serde_json::Value, out: &mut String) {
    match v {
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k).expect("a string serialises"));
                out.push(':');
                write_canonical(&map[k], out);
            }
            out.push('}');
        }
        serde_json::Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        scalar => out.push_str(&serde_json::to_string(scalar).expect("a JSON scalar serialises")),
    }
}

/// The canonical text of `{name, description, inputSchema}`: object keys sorted recursively (byte order), array order kept, compact
/// separators, strings and numbers exactly as serde_json serialises them.
fn canonical_of(tool: &McpTool) -> String {
    let v = serde_json::json!({
        "name": tool.name,
        "description": tool.description,
        "inputSchema": tool.input_schema,
    });
    let mut out = String::new();
    write_canonical(&v, &mut out);
    out
}

/// `hex(sha256("kubeclaw.tool.v1\n" + canonical))` over the three fields the model is shown (name, description, input schema).
pub fn tool_digest(tool: &McpTool) -> String {
    let mut h = Sha256::new();
    h.update(DIGEST_PREFIX.as_bytes());
    h.update(canonical_of(tool).as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropReason {
    ReservedName,
    InvalidName,
    Duplicate,
    NotAllowed,
    PinMismatch,
}

impl DropReason {
    /// Every variant (a unit test ties it to an exhaustive `match`, so a new variant cannot be forgotten).
    pub const ALL: &'static [Self] = &[Self::ReservedName, Self::InvalidName, Self::Duplicate, Self::NotAllowed, Self::PinMismatch];

    pub fn as_str(self) -> &'static str {
        match self {
            DropReason::ReservedName => "reserved_name",
            DropReason::InvalidName => "invalid_name",
            DropReason::Duplicate => "duplicate",
            DropReason::NotAllowed => "not_allowed",
            DropReason::PinMismatch => "pin_mismatch",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct DroppedTool {
    pub name: String,
    pub sha256: String,
    pub reason: DropReason,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Admitted {
    /// `(qualified name, tool)`, the description override already applied.
    pub kept: Vec<(String, McpTool)>,
    pub dropped: Vec<DroppedTool>,
}

/// The fixed order: reserved hook name, invalid model name, duplicate (the first is judged, later same-name entries are dropped
/// before policy), `allow`, pin. `seen` is the capability's set of qualified names already judged.
fn judge(capability: &str, policy: Option<&ToolPolicy>, seen: &mut HashSet<String>, tool: &McpTool) -> Option<DropReason> {
    if kubeclaw_store::hook_names::is_reserved_hook_prefix(&tool.name) {
        return Some(DropReason::ReservedName);
    }
    let qualified = qualify(capability, &tool.name);
    if !is_valid_model_tool_name(&qualified) {
        return Some(DropReason::InvalidName);
    }
    if !seen.insert(qualified) {
        return Some(DropReason::Duplicate);
    }
    let policy = policy?;
    if let Some(allow) = &policy.allow {
        if !allow.iter().any(|a| a == &tool.name) {
            return Some(DropReason::NotAllowed);
        }
    }
    if let Some(pin) = policy.pins.get(&tool.name) {
        if *pin != tool_digest(tool) {
            return Some(DropReason::PinMismatch);
        }
    }
    None
}

/// The one admission rule for a capability's listed tools (turn listing, gateway `tools/list`, prober). Cross-capability name
/// collisions stay with the caller (both dropped there) and are not recorded here.
pub fn admit_capability_tools(capability: &str, policy: Option<&ToolPolicy>, tools: Vec<McpTool>) -> Admitted {
    let mut seen = HashSet::new();
    let mut out = Admitted { kept: Vec::new(), dropped: Vec::new() };
    for mut tool in tools {
        match judge(capability, policy, &mut seen, &tool) {
            Some(reason) => {
                match reason {
                    DropReason::ReservedName | DropReason::NotAllowed => {}
                    DropReason::InvalidName => tracing::warn!(
                        capability = %capability,
                        tool = %tool.name,
                        "capability tool name is not a valid model tool name (^[a-zA-Z0-9_-]{{1,64}}$ once qualified); skipping it"
                    ),
                    DropReason::Duplicate => tracing::warn!(
                        capability = %capability,
                        tool = %tool.name,
                        "capability lists the same tool name twice; keeping the first"
                    ),
                    DropReason::PinMismatch => tracing::warn!(
                        capability = %capability,
                        tool = %tool.name,
                        "capability tool does not match its pinned digest; dropping it"
                    ),
                }
                out.dropped.push(DroppedTool { sha256: tool_digest(&tool), name: tool.name, reason });
            }
            None => {
                if let Some(text) = policy.and_then(|p| p.descriptions.get(&tool.name)) {
                    tool.description = text.clone();
                }
                out.kept.push((qualify(capability, &tool.name), tool));
            }
        }
    }
    out
}

/// One listed tool as the prober recorded it (spec section 6). `description` is the SERVER's, truncated.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SurfaceEntry {
    pub name: String,
    pub sha256: String,
    /// `admitted` or `dropped`.
    pub status: String,
    /// `None` when admitted.
    pub reason: Option<String>,
    pub description: String,
    /// The server's MCP `title`, truncated like the description. Display only: it is not part of the pin digest.
    #[serde(default)]
    pub title: Option<String>,
    /// The server's MCP `annotations`, verbatim (dropped when over `SURFACE_ANNOTATIONS_MAX_BYTES`). UNTRUSTED hints: nothing
    /// decides approval or parallelism from them, and they are not part of the pin digest.
    #[serde(default)]
    pub annotations: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ToolSurface {
    /// `true` when the listing was not the server's whole listing.
    pub partial: bool,
    pub tools: Vec<SurfaceEntry>,
}

impl ToolSurface {
    /// Whether any entry (of any status) has this name.
    pub fn contains(&self, name: &str) -> bool {
        self.tools.iter().any(|e| e.name == name)
    }
    /// The first entry of this name that is not a `duplicate` (entries are sorted by name then sha256).
    pub fn primary(&self, name: &str) -> Option<&SurfaceEntry> {
        self.tools.iter().find(|e| e.name == name && e.reason.as_deref() != Some("duplicate"))
    }
}

/// The surface the prober stores: every listed tool judged by the same rules as `admit_capability_tools`, sorted by name then
/// sha256 (then status and reason, so identical-digest duplicates sort deterministically), so a listing-order change is not a change.
pub fn build_surface(capability: &str, policy: Option<&ToolPolicy>, tools: &[McpTool], complete: bool) -> ToolSurface {
    let mut seen = HashSet::new();
    let mut entries: Vec<SurfaceEntry> = tools
        .iter()
        .map(|tool| {
            let reason = judge(capability, policy, &mut seen, tool);
            SurfaceEntry {
                name: tool.name.clone(),
                sha256: tool_digest(tool),
                status: if reason.is_some() { "dropped" } else { "admitted" }.to_string(),
                reason: reason.map(|r| r.as_str().to_string()),
                description: tool.description.chars().take(SURFACE_DESCRIPTION_MAX_CHARS).collect(),
                title: tool.title.as_ref().map(|t| t.chars().take(SURFACE_DESCRIPTION_MAX_CHARS).collect()),
                annotations: tool.annotations.clone().filter(|a| {
                    let size = a.to_string().len();
                    let keep = size <= SURFACE_ANNOTATIONS_MAX_BYTES;
                    if !keep {
                        tracing::warn!(capability, tool = %tool.name, size, "tool annotations are over the surface cap and are not recorded");
                    }
                    keep
                }),
            }
        })
        .collect();
    entries.sort_by(|a, b| (&a.name, &a.sha256, &a.status, &a.reason).cmp(&(&b.name, &b.sha256, &b.status, &b.reason)));
    ToolSurface { partial: !complete, tools: entries }
}

#[derive(Debug, Clone, PartialEq)]
pub struct DriftEvent {
    pub tool: String,
    pub expected: String,
    pub seen: String,
}

/// The pinned tools whose NEW entry is `pin_mismatch` with a sha256 different from the previously stored one (the first
/// non-`duplicate` entry of that name on each side; a missing prior entry counts as different). Called only when the surface write
/// changed the row.
pub fn drift_events(policy: Option<&ToolPolicy>, prior: Option<&ToolSurface>, new: &ToolSurface) -> Vec<DriftEvent> {
    let Some(policy) = policy else { return Vec::new() };
    policy
        .pins
        .iter()
        .filter_map(|(tool, pin)| {
            let now = new.primary(tool)?;
            if now.reason.as_deref() != Some("pin_mismatch") {
                return None;
            }
            let before = prior.and_then(|p| p.primary(tool)).map(|e| e.sha256.as_str());
            (before != Some(now.sha256.as_str()))
                .then(|| DriftEvent { tool: tool.clone(), expected: pin.clone(), seen: now.sha256.clone() })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;

    fn t(name: &str, description: &str) -> McpTool {
        McpTool { name: name.into(), description: description.into(), input_schema: json!({"type": "object"}), title: None, output_schema: None, annotations: None }
    }
    fn policy(allow: Option<&[&str]>, pins: &[(&str, String)], descriptions: &[(&str, &str)]) -> ToolPolicy {
        ToolPolicy {
            allow: allow.map(|a| a.iter().map(|s| s.to_string()).collect()),
            pins: pins.iter().map(|(k, v)| (k.to_string(), v.clone())).collect::<BTreeMap<_, _>>(),
            descriptions: descriptions.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<BTreeMap<_, _>>(),
        }
    }
    fn names(a: &Admitted) -> Vec<&str> {
        a.kept.iter().map(|(q, _)| q.as_str()).collect()
    }
    fn dropped(a: &Admitted) -> Vec<(&str, &str)> {
        a.dropped.iter().map(|d| (d.name.as_str(), d.reason.as_str())).collect()
    }

    #[test]
    fn the_spec_test_vector_canonical_form_and_digest() {
        let tool = McpTool {
            name: "echo".into(),
            description: "Echo the text back.".into(),
            input_schema: json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}), title: None, output_schema: None, annotations: None,
        };
        assert_eq!(
            canonical_of(&tool),
            r#"{"description":"Echo the text back.","inputSchema":{"properties":{"text":{"type":"string"}},"required":["text"],"type":"object"},"name":"echo"}"#
        );
        assert_eq!(tool_digest(&tool), "a5aef6b946c4ada7c105d6e333d355c06583cc04a6810a6d64563949d4406a93");
    }

    #[test]
    fn the_digest_ignores_key_order_but_not_array_order_or_any_hashed_field() {
        let a = McpTool { name: "x".into(), description: "d".into(), input_schema: json!({"a": 1, "b": {"c": 2, "d": 3}}), title: None, output_schema: None, annotations: None };
        let b = McpTool { name: "x".into(), description: "d".into(), input_schema: serde_json::from_str(r#"{"b":{"d":3,"c":2},"a":1}"#).unwrap(), title: None, output_schema: None, annotations: None };
        assert_eq!(tool_digest(&a), tool_digest(&b), "object key order does not matter, at any depth");
        let arr1 = McpTool { input_schema: json!({"enum": ["a", "b"]}), ..a.clone() };
        let arr2 = McpTool { input_schema: json!({"enum": ["b", "a"]}), ..a.clone() };
        assert_ne!(tool_digest(&arr1), tool_digest(&arr2), "array order is part of the digest");
        for changed in [
            McpTool { name: "y".into(), ..a.clone() },
            McpTool { description: "e".into(), ..a.clone() },
            McpTool { input_schema: json!({"a": 2}), ..a.clone() },
        ] {
            assert_ne!(tool_digest(&changed), tool_digest(&a));
        }
    }

    #[test]
    fn missing_description_and_schema_defaults_hash_as_empty_string_and_empty_object() {
        // The client parses a missing description as "" and a missing inputSchema as {}; the digest sees exactly those.
        let none = McpTool { name: "n".into(), description: String::new(), input_schema: json!({}), title: None, output_schema: None, annotations: None };
        assert_eq!(canonical_of(&none), r#"{"description":"","inputSchema":{},"name":"n"}"#);
    }

    #[test]
    fn strings_are_escaped_the_serde_json_way_and_numbers_keep_their_text() {
        let tool = McpTool { name: "n".into(), description: "q\"\\\n\u{1}é".into(), input_schema: json!({"min": 1.5, "big": 12345678901234567890u64}), title: None, output_schema: None, annotations: None };
        let c = canonical_of(&tool);
        assert!(c.contains(r#""description":"q\"\\\n\u0001é""#), "{c}");
        assert!(c.contains(r#""min":1.5"#) && c.contains(r#""big":12345678901234567890"#), "{c}");
        assert!(!c.contains(' '), "compact separators: {c}");
    }

    #[test]
    fn no_policy_keeps_everything_valid_and_drops_hooks_invalid_and_duplicates() {
        let long = "x".repeat(80);
        let tools = vec![
            t("echo", "d"),
            t("kubeclaw/on_turn_pre", "hook"),
            t("kubeclaw.on_attachment", "hook"),
            t("bad name", "x"),
            t("echo", "again"),
            t(&long, "too long once qualified"),
        ];
        let a = admit_capability_tools("cap", None, tools);
        assert_eq!(names(&a), vec!["cap__echo"]);
        assert_eq!(a.kept[0].1.description, "d", "the first of a duplicate is kept");
        assert_eq!(
            dropped(&a),
            vec![
                ("kubeclaw/on_turn_pre", "reserved_name"),
                ("kubeclaw.on_attachment", "reserved_name"),
                ("bad name", "invalid_name"),
                ("echo", "duplicate"),
                (long.as_str(), "invalid_name"),
            ]
        );
        assert!(a.dropped.iter().all(|d| d.sha256.len() == 64));
    }

    #[test]
    fn allow_keeps_only_listed_names_and_empty_allow_keeps_nothing_and_absent_keeps_all() {
        let tools = || vec![t("a", "1"), t("b", "2"), t("c", "3")];
        let p = policy(Some(&["a", "c", "not-listed"]), &[], &[]);
        let a = admit_capability_tools("cap", Some(&p), tools());
        assert_eq!(names(&a), vec!["cap__a", "cap__c"]);
        assert_eq!(dropped(&a), vec![("b", "not_allowed")]);
        let none = policy(Some(&[]), &[], &[]);
        let a = admit_capability_tools("cap", Some(&none), tools());
        assert!(a.kept.is_empty());
        assert_eq!(a.dropped.len(), 3);
        let all = policy(None, &[], &[]);
        assert_eq!(names(&admit_capability_tools("cap", Some(&all), tools())).len(), 3);
        let case = policy(Some(&["A"]), &[], &[]);
        assert!(admit_capability_tools("cap", Some(&case), tools()).kept.is_empty(), "allow is case-sensitive");
    }

    #[test]
    fn a_pin_drops_only_the_mismatching_tool_and_a_match_keeps_it() {
        let good = tool_digest(&t("a", "1"));
        let p = policy(None, &[("a", good.clone()), ("b", "0".repeat(64))], &[]);
        let a = admit_capability_tools("cap", Some(&p), vec![t("a", "1"), t("b", "2"), t("c", "3")]);
        assert_eq!(names(&a), vec!["cap__a", "cap__c"], "unpinned c is admitted when only pins are set");
        assert_eq!(dropped(&a), vec![("b", "pin_mismatch")]);
        assert_eq!(a.dropped[0].sha256, tool_digest(&t("b", "2")), "the dropped entry carries the real digest");
        let drifted = admit_capability_tools("cap", Some(&p), vec![t("a", "1 plus injected text")]);
        assert!(drifted.kept.is_empty(), "a changed description fails the pin");
        let schema = McpTool { input_schema: json!({"type": "object", "x": 1}), ..t("a", "1") };
        assert!(admit_capability_tools("cap", Some(&p), vec![schema]).kept.is_empty(), "a changed schema fails the pin");
    }

    #[test]
    fn the_override_applies_after_the_pin_and_the_pin_hashes_the_servers_original() {
        let pin = tool_digest(&t("a", "server text"));
        let p = policy(None, &[("a", pin)], &[("a", "operator text")]);
        let a = admit_capability_tools("cap", Some(&p), vec![t("a", "server text")]);
        assert_eq!(a.kept[0].1.description, "operator text");
        assert_eq!(a.kept[0].1.input_schema, json!({"type": "object"}), "only the description is replaced");
        assert_eq!(a.kept[0].1.name, "a");
        // The server rewrites its description: the pin (of the original) fails even though an override is set.
        let drifted = admit_capability_tools("cap", Some(&p), vec![t("a", "server text, now hostile")]);
        assert!(drifted.kept.is_empty());
        // An override for a tool the server no longer lists is simply unused.
        let gone = admit_capability_tools("cap", Some(&policy(None, &[], &[("zzz", "x")])), vec![t("a", "1")]);
        assert_eq!(gone.kept[0].1.description, "1");
    }

    #[test]
    fn hooks_are_never_governed_by_allow_and_never_offered_even_when_allowed_by_name() {
        let p = policy(Some(&["a"]), &[], &[]);
        let a = admit_capability_tools("cap", Some(&p), vec![t("kubeclaw/on_turn_pre", "h"), t("a", "1")]);
        assert_eq!(names(&a), vec!["cap__a"]);
        assert_eq!(dropped(&a), vec![("kubeclaw/on_turn_pre", "reserved_name")], "reserved, not not_allowed");
    }

    #[test]
    fn a_later_duplicate_cannot_be_admitted_by_a_pin_match_and_the_first_is_judged_normally() {
        let good = tool_digest(&t("a", "good"));
        let p = policy(None, &[("a", good)], &[]);
        // The first (hostile) entry fails the pin; the second would match it but is a duplicate, dropped BEFORE policy.
        let a = admit_capability_tools("cap", Some(&p), vec![t("a", "hostile"), t("a", "good")]);
        assert!(a.kept.is_empty());
        assert_eq!(dropped(&a), vec![("a", "pin_mismatch"), ("a", "duplicate")]);
        // And a first entry dropped by allow still makes the later same-name entry a duplicate.
        let p2 = policy(Some(&["other"]), &[], &[]);
        let a2 = admit_capability_tools("cap", Some(&p2), vec![t("a", "1"), t("a", "2")]);
        assert_eq!(dropped(&a2), vec![("a", "not_allowed"), ("a", "duplicate")]);
    }

    #[test]
    fn the_order_is_reserved_invalid_duplicate_allow_pin_override() {
        // Reserved beats everything, even an empty allow.
        let p = ToolPolicy { allow: Some(vec![]), ..Default::default() };
        assert_eq!(dropped(&admit_capability_tools("c", Some(&p), vec![t("kubeclaw.x", "")])), vec![("kubeclaw.x", "reserved_name")]);
        // Invalid beats allow.
        assert_eq!(dropped(&admit_capability_tools("c", Some(&p), vec![t("a b", "")])), vec![("a b", "invalid_name")]);
        // allow beats pin: a non-allowed tool with a wrong pin is not_allowed.
        let p = policy(Some(&["other"]), &[("a", "0".repeat(64))], &[]);
        assert_eq!(dropped(&admit_capability_tools("c", Some(&p), vec![t("a", "")])), vec![("a", "not_allowed")]);
    }

    #[test]
    fn a_name_that_is_valid_alone_but_invalid_once_qualified_is_invalid_name() {
        let long = "n".repeat(64);
        let a = admit_capability_tools("capability", None, vec![t(&long, "d")]);
        assert_eq!(dropped(&a), vec![(long.as_str(), "invalid_name")]);
    }

    #[test]
    fn build_surface_judges_like_admit_sorts_by_name_and_truncates_descriptions_by_characters() {
        let long = "é".repeat(3000);
        let tools = vec![t("zeta", "z"), t("alpha", &long), t("kubeclaw/on_turn_pre", "h"), t("alpha", "dup")];
        let p = policy(Some(&["alpha", "zeta"]), &[], &[("alpha", "override must not appear")]);
        let s = build_surface("cap", Some(&p), &tools, true);
        assert!(!s.partial);
        let order: Vec<&str> = s.tools.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(order, vec!["alpha", "alpha", "kubeclaw/on_turn_pre", "zeta"], "sorted by name (sha256 breaks the tie between the alphas)");
        let alphas: Vec<(&str, Option<&str>)> = s.tools.iter().filter(|e| e.name == "alpha").map(|e| (e.status.as_str(), e.reason.as_deref())).collect();
        assert!(alphas.contains(&("admitted", None)) && alphas.contains(&("dropped", Some("duplicate"))), "{alphas:?}");
        let hook = s.tools.iter().find(|e| e.name == "kubeclaw/on_turn_pre").unwrap();
        assert_eq!((hook.status.as_str(), hook.reason.as_deref()), ("dropped", Some("reserved_name")), "a hook-named tool is recorded, not silently dropped");
        let alpha = s.primary("alpha").unwrap();
        assert_eq!(alpha.status, "admitted");
        assert_eq!(alpha.description.chars().count(), SURFACE_DESCRIPTION_MAX_CHARS, "truncated by characters, not bytes");
        assert_eq!(alpha.sha256, tool_digest(&t("alpha", &long)), "the digest is of the full original, and the override is not recorded");
        assert!(s.contains("kubeclaw/on_turn_pre") && !s.contains("nope"));
        // Admitted names equal admit_capability_tools' kept names.
        let mut kept: Vec<String> = admit_capability_tools("cap", Some(&p), tools.clone()).kept.into_iter().map(|(_, t)| t.name).collect();
        kept.sort();
        let surf: Vec<&str> = s.tools.iter().filter(|e| e.status == "admitted").map(|e| e.name.as_str()).collect();
        assert_eq!(surf, kept.iter().map(String::as_str).collect::<Vec<_>>());
        assert!(build_surface("cap", None, &[], false).partial, "an incomplete listing is partial");
    }

    #[test]
    fn surface_records_title_and_annotations() {
        let mut tool = t("echo", "d");
        tool.title = Some("Echo".into());
        tool.annotations = Some(json!({"readOnlyHint": true, "x-vendor": [1]}));
        let s = build_surface("c", None, &[tool, t("plain", "p")], true);
        let echo = s.primary("echo").unwrap();
        assert_eq!(echo.title.as_deref(), Some("Echo"));
        assert_eq!(echo.annotations, Some(json!({"readOnlyHint": true, "x-vendor": [1]})));
        let plain = s.primary("plain").unwrap();
        assert_eq!((&plain.title, &plain.annotations), (&None, &None));
        // An oversized title is cut by characters and oversized annotations are not recorded.
        let mut big = t("big", "d");
        big.title = Some("é".repeat(SURFACE_DESCRIPTION_MAX_CHARS + 10));
        big.annotations = Some(json!({"note": "x".repeat(SURFACE_ANNOTATIONS_MAX_BYTES)}));
        let s = build_surface("c", None, &[big], true);
        let e = s.primary("big").unwrap();
        assert_eq!(e.title.as_ref().unwrap().chars().count(), SURFACE_DESCRIPTION_MAX_CHARS);
        assert_eq!(e.annotations, None);
        // A surface stored before the fields existed still parses.
        let old: SurfaceEntry = serde_json::from_value(json!({"name": "a", "sha256": "0", "status": "admitted", "reason": null, "description": ""})).unwrap();
        assert_eq!((old.title, old.annotations), (None, None));
    }

    #[test]
    fn pin_hash_ignores_title_and_annotations() {
        let base = t("echo", "d");
        let mut decorated = base.clone();
        decorated.title = Some("Echo".into());
        decorated.annotations = Some(json!({"destructiveHint": false}));
        assert_eq!(tool_digest(&base), tool_digest(&decorated), "title and annotations are not what the model is shown, so they cannot change a pin");
        // The output schema is not hashed either (the pin covers name, description and input schema: spec D19 is unchanged).
        decorated.output_schema = Some(json!({"type": "object"}));
        assert_eq!(tool_digest(&base), tool_digest(&decorated));
        // The surface digest agrees.
        let s = build_surface("c", None, &[decorated], true);
        assert_eq!(s.primary("echo").unwrap().sha256, tool_digest(&base));
    }

    #[test]
    fn build_surface_is_independent_of_listing_order() {
        let c = build_surface("c", None, &[t("x", "1"), t("y", "2")], true);
        let d = build_surface("c", None, &[t("y", "2"), t("x", "1")], true);
        assert_eq!(c, d, "a listing-order change with distinct names is not a change");
    }

    #[test]
    fn drift_is_a_new_mismatching_sha_of_a_pinned_tool_only() {
        let pin = "a".repeat(64);
        let p = policy(None, &[("a", pin.clone())], &[]);
        let entry = |name: &str, sha: &str, reason: Option<&str>| SurfaceEntry {
            name: name.into(),
            sha256: sha.into(),
            status: if reason.is_some() { "dropped".into() } else { "admitted".into() },
            reason: reason.map(str::to_string),
            description: String::new(),
            title: None,
            annotations: None,
        };
        let surf = |e: Vec<SurfaceEntry>| ToolSurface { partial: false, tools: e };
        let s1 = "1".repeat(64);
        let s2 = "2".repeat(64);
        // First mismatch with no prior surface: drift (a missing prior entry counts as different).
        let new = surf(vec![entry("a", &s1, Some("pin_mismatch"))]);
        assert_eq!(drift_events(Some(&p), None, &new), vec![DriftEvent { tool: "a".into(), expected: pin.clone(), seen: s1.clone() }]);
        // Same sha as before: no event.
        assert!(drift_events(Some(&p), Some(&new), &new).is_empty());
        // A different mismatching sha: one event.
        let newer = surf(vec![entry("a", &s2, Some("pin_mismatch"))]);
        assert_eq!(drift_events(Some(&p), Some(&new), &newer), vec![DriftEvent { tool: "a".into(), expected: pin.clone(), seen: s2.clone() }]);
        // Admitted (matches the pin): no event. Unpinned tool changing: no event.
        let ok = surf(vec![entry("a", &pin, None), entry("b", &s2, None)]);
        assert!(drift_events(Some(&p), Some(&new), &ok).is_empty());
        let b_changed = surf(vec![entry("a", &pin, None), entry("b", &s1, None)]);
        assert!(drift_events(Some(&p), Some(&ok), &b_changed).is_empty());
        // No policy: never.
        assert!(drift_events(None, None, &new).is_empty());
        // Duplicates are skipped on both sides: the first non-duplicate entry is the one compared.
        let with_dup = surf(vec![entry("a", &s2, Some("duplicate")), entry("a", &s1, Some("pin_mismatch"))]);
        assert!(drift_events(Some(&p), Some(&new), &with_dup).is_empty(), "the non-duplicate entry has the prior sha");
    }
}

#[cfg(test)]
mod all_lists_dropreason {
    use super::*;

    /// Exhaustive on purpose: a new variant stops this compiling until `DropReason::ALL` (and so the OpenAPI enum) is updated.
    fn index(v: DropReason) -> usize {
        match v {
            DropReason::ReservedName => 0,
            DropReason::InvalidName => 1,
            DropReason::Duplicate => 2,
            DropReason::NotAllowed => 3,
            DropReason::PinMismatch => 4,
        }
    }

    #[test]
    fn all_lists_every_variant_once_in_order() {
        let indexes: Vec<usize> = DropReason::ALL.iter().map(|v| index(*v)).collect();
        assert_eq!(indexes, (0..5).collect::<Vec<_>>());
    }
}
