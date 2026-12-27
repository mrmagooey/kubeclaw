/// A resource is a `kind:name` string, e.g. `tool:web_search`, `tool:*`,
/// `capability:rag`, `admin:users`. `*` is only meaningful as the whole
/// name segment — it means "any name under this kind" and never crosses
/// the `kind:` prefix.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ResourceRef(pub String);

impl ResourceRef {
    /// Does this ResourceRef, used as a grant pattern, cover the given
    /// concrete resource string?
    pub fn matches(&self, resource: &str) -> bool {
        matches_pattern(&self.0, resource)
    }
}

fn split(s: &str) -> (&str, &str) {
    s.split_once(':').unwrap_or((s, ""))
}

/// For the `capability` kind only: `("rag", Some("query"))` for "rag/query", `("rag", None)` for "rag".
/// An empty tool part ("rag/") is `Some("")`; callers treat it as "no tool".
fn cap_parts(name: &str) -> (&str, Option<&str>) {
    match name.split_once('/') {
        Some((cap, tool)) => (cap, Some(tool)),
        None => (name, None),
    }
}

/// Free function version of `ResourceRef::matches`. Shares the `split`
/// helper with `intersect` below (each calls it independently on its own
/// inputs), and is exposed on its own for direct unit testing of edge
/// cases.
///
/// For the `capability` kind a pattern without `/` also covers
/// `<pattern>/<tool>`; no other kind has a hierarchy.
pub fn matches_pattern(pattern: &str, resource: &str) -> bool {
    let (pk, pn) = split(pattern);
    let (rk, rn) = split(resource);
    if pk != rk {
        return false;
    }
    if pn == "*" || pn == rn {
        return true;
    }
    // Rule 3 (capability kind only): `capability:<c>` covers `capability:<c>/<tool>`, by segment, never by string prefix.
    pk == "capability"
        && !pn.contains('/')
        && matches!(cap_parts(rn), (cap, Some(tool)) if cap == pn && !tool.is_empty())
}

/// The overlap of two resource patterns of the *same verb*, used by the
/// ceiling rule to compute `effective`. Returns the most specific resource
/// string that satisfies both patterns, or `None` if they don't overlap at
/// all (different kind, or two different concrete names).
///
/// This is intersection, not union: `tool:*` ∩ `tool:web_search` is
/// `tool:web_search` in *either* argument order. A future maintainer who
/// "simplifies" this into picking whichever pattern is more permissive
/// would turn the ceiling into a grantor and reopen the privilege
/// escalation §4.2 exists to close.
///
/// For the `capability` kind the more specific of two overlapping patterns
/// is returned, so `capability:rag` ∩ `capability:rag/query` is
/// `capability:rag/query`.
pub fn intersect(a: &str, b: &str) -> Option<String> {
    let (ak, an) = split(a);
    let (bk, bn) = split(b);
    if ak != bk {
        return None;
    }
    if ak == "capability" {
        return if matches_pattern(a, b) {
            Some(b.to_string())
        } else if matches_pattern(b, a) {
            Some(a.to_string())
        } else {
            None
        };
    }
    match (an == "*", bn == "*") {
        (true, true) => Some(format!("{ak}:*")),
        (true, false) => Some(b.to_string()),
        (false, true) => Some(a.to_string()),
        (false, false) if an == bn => Some(a.to_string()),
        (false, false) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_user_matching() {
        assert!(matches_pattern("secret:user", "secret:user"));
        assert!(matches_pattern("secret:*", "secret:user"));
        assert!(!matches_pattern("secret:other", "secret:user"));
        assert!(!matches_pattern("tool:*", "secret:user"));
        assert!(!matches_pattern("*", "secret:user"));
    }

    #[test]
    fn wildcard_matches_any_name_under_kind() {
        assert!(matches_pattern("tool:*", "tool:web_search"));
        assert!(matches_pattern("tool:*", "tool:file_write"));
    }

    #[test]
    fn wildcard_does_not_cross_kind_prefix() {
        assert!(!matches_pattern("tool:*", "capability:rag"));
        assert!(!matches_pattern("capability:*", "tool:web_search"));
    }

    #[test]
    fn concrete_pattern_matches_only_itself() {
        assert!(matches_pattern("tool:web_search", "tool:web_search"));
        assert!(!matches_pattern("tool:web_search", "tool:file_write"));
    }

    #[test]
    fn intersect_is_symmetric_for_wildcard_and_concrete() {
        assert_eq!(
            intersect("tool:*", "tool:web_search"),
            Some("tool:web_search".to_string())
        );
        assert_eq!(
            intersect("tool:web_search", "tool:*"),
            Some("tool:web_search".to_string())
        );
    }

    #[test]
    fn intersect_of_two_wildcards_is_wildcard() {
        assert_eq!(intersect("tool:*", "tool:*"), Some("tool:*".to_string()));
    }

    #[test]
    fn intersect_of_different_concrete_names_is_none() {
        assert_eq!(intersect("tool:web_search", "tool:file_write"), None);
    }

    #[test]
    fn intersect_never_crosses_kind_prefix() {
        assert_eq!(intersect("tool:*", "capability:rag"), None);
        assert_eq!(intersect("tool:*", "capability:*"), None);
    }

    #[test]
    fn resource_ref_matches_delegates_to_free_function() {
        let r = ResourceRef("tool:*".to_string());
        assert!(r.matches("tool:web_search"));
        assert!(!r.matches("capability:rag"));
    }

    // The tests above only exercise kind-boundary rejection with clearly
    // disjoint kinds (`tool` vs `capability`). That leaves a gap: an
    // implementation that matched kinds with `starts_with` instead of exact
    // equality (or that lowered the glob to a `.*`-style regex) would still
    // pass every one of them, while quietly letting `tool:*` reach into a
    // same-prefixed but distinct kind like `tool_admin`. This test pins the
    // exact-equality requirement using a kind that shares a string prefix
    // with `tool`, so that kind of "optimisation" fails loudly.
    #[test]
    fn wildcard_does_not_match_a_kind_that_merely_shares_a_string_prefix() {
        assert!(!matches_pattern("tool:*", "tool_admin:x"));
    }

    // Same gap, same fix, for `intersect`: a prefix-based or regex-based
    // kind comparison could accidentally let `tool:*` overlap with
    // `tool_admin:x` even though they are different kinds and must never
    // intersect.
    #[test]
    fn intersect_does_not_cross_a_shared_string_prefix_between_kinds() {
        assert_eq!(intersect("tool:*", "tool_admin:x"), None);
    }

    // ---- capability hierarchy (docs/specs/2026-10-24-v2-tool-grants-and-task-progress.md 4.1) ----

    #[test]
    fn truth_table_of_matches_pattern() {
        let table: &[(&str, &str, bool)] = &[
            ("capability:rag", "capability:rag", true),
            ("capability:rag", "capability:rag/query", true),
            ("capability:rag/query", "capability:rag/query", true),
            ("capability:rag/query", "capability:rag", false),
            ("capability:rag/query", "capability:rag/ingest", false),
            ("capability:rag", "capability:rag2/query", false),
            ("capability:*", "capability:rag", true),
            ("capability:*", "capability:rag/query", true),
            ("capability:rag/query", "capability:*", false),
            ("capability:rag", "capability:*", false),
            ("capability:rag", "tool:rag/query", false),
            ("tool:kubeclaw", "tool:kubeclaw/read_message", false),
            ("tool:*", "tool:kubeclaw/read_message", true),
        ];
        for (pattern, resource, want) in table {
            assert_eq!(
                matches_pattern(pattern, resource),
                *want,
                "{pattern} vs {resource}"
            );
        }
    }

    #[test]
    fn capability_pattern_covers_its_tools() {
        assert!(matches_pattern("capability:rag", "capability:rag/query"));
        assert!(matches_pattern(
            "capability:rag",
            "capability:rag/some-tool_2"
        ));
    }

    #[test]
    fn the_sandbox_kind_is_its_own_and_never_mixes_with_tool_or_admin() {
        // docs/specs/2026-11-26-v2-sandbox-exec.md S3. Mutation that must make this fail: let `*` cross a kind prefix.
        assert!(matches_pattern("sandbox:*", "sandbox:box"));
        assert!(matches_pattern("sandbox:box", "sandbox:box"));
        assert!(!matches_pattern("sandbox:box", "sandbox:other"));
        for other in ["tool:*", "capability:*", "admin:*", "admin:sandboxes", "tool:box"] {
            assert!(!matches_pattern(other, "sandbox:box"), "{other} must not grant sandbox:box");
        }
        for other in ["tool:box", "admin:sandboxes", "admin:tools", "capability:box"] {
            assert!(!matches_pattern("sandbox:*", other), "sandbox:* must not grant {other}");
        }
        assert_eq!(intersect("sandbox:*", "tool:*"), None);
        assert_eq!(intersect("sandbox:*", "admin:sandboxes"), None);
        assert_eq!(intersect("sandbox:*", "sandbox:box").as_deref(), Some("sandbox:box"));
    }

    #[test]
    fn a_tool_grant_covers_only_itself_and_never_the_capability() {
        // Mutation that must make this fail: let a `/`-pattern cover its prefix.
        assert!(!matches_pattern("capability:rag/query", "capability:rag"));
        assert!(!matches_pattern("capability:rag/query", "capability:*"));
        assert!(!matches_pattern(
            "capability:rag/query",
            "capability:rag/ingest"
        ));
    }

    #[test]
    fn capability_prefix_is_by_segment_not_by_string() {
        assert!(!matches_pattern("capability:rag", "capability:rag2/query"));
        assert!(!matches_pattern("capability:rag", "capability:ragx"));
        // A degenerate resource with an empty tool part is not a tool of the capability.
        assert!(!matches_pattern("capability:rag", "capability:rag/"));
        // G5/G9: a two-slash grant can never match a real request (no authorization asks for a two-slash resource).
        assert!(!matches_pattern("capability:echo/a/b", "capability:echo/a"));
    }

    #[test]
    fn star_covers_capability_and_tool_resources() {
        assert!(matches_pattern("capability:*", "capability:rag"));
        assert!(matches_pattern("capability:*", "capability:rag/query"));
        assert!(!matches_pattern("capability:*", "tool:rag"));
    }

    #[test]
    fn hierarchy_is_capability_only() {
        // Mutation that must make this fail: apply the segment rule to every kind.
        assert!(!matches_pattern(
            "tool:kubeclaw",
            "tool:kubeclaw/read_message"
        ));
        assert!(!matches_pattern("credential:a", "credential:a/b"));
        assert!(matches_pattern("tool:*", "tool:kubeclaw/read_message"));
        assert!(matches_pattern("tool:kubeclaw/x", "tool:kubeclaw/x"));
    }

    #[test]
    fn intersect_returns_the_more_specific_across_the_hierarchy() {
        let table: &[(&str, &str, Option<&str>)] = &[
            (
                "capability:rag",
                "capability:rag/query",
                Some("capability:rag/query"),
            ),
            (
                "capability:rag/query",
                "capability:rag",
                Some("capability:rag/query"),
            ),
            (
                "capability:*",
                "capability:rag/query",
                Some("capability:rag/query"),
            ),
            ("capability:*", "capability:rag", Some("capability:rag")),
            ("capability:*", "capability:*", Some("capability:*")),
            ("capability:rag/query", "capability:rag/ingest", None),
            ("capability:rag", "capability:other/query", None),
            ("capability:rag/query", "tool:rag/query", None),
        ];
        for (a, b, want) in table {
            assert_eq!(intersect(a, b).as_deref(), *want, "{a} ∩ {b}");
        }
    }

    #[test]
    fn intersect_of_sibling_tools_is_none() {
        assert_eq!(
            intersect("capability:rag/query", "capability:rag/ingest"),
            None
        );
    }

    #[test]
    fn intersect_never_crosses_kinds_with_slash_forms() {
        assert_eq!(intersect("tool:kubeclaw/x", "capability:kubeclaw/x"), None);
        assert_eq!(intersect("tool:*", "capability:rag/query"), None);
    }

    /// The named alphabet of the exhaustive invariant tests (G20: no property-test dependency).
    fn alphabet() -> Vec<String> {
        let mut v: Vec<String> = ["capability:*", "tool:*", "tool:k", "tool:k/x"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        for c in ["a", "b"] {
            v.push(format!("capability:{c}"));
            for t in ["x", "y"] {
                v.push(format!("capability:{c}/{t}"));
            }
        }
        v
    }

    #[test]
    fn intersect_is_symmetric() {
        let all = alphabet();
        for a in &all {
            for b in &all {
                assert_eq!(intersect(a, b), intersect(b, a), "{a} ∩ {b}");
            }
        }
    }

    #[test]
    fn intersect_never_widens() {
        // Mutation that must make this fail: return the LESS specific side in the capability arm.
        let all = alphabet();
        for a in &all {
            for b in &all {
                if let Some(r) = intersect(a, b) {
                    assert!(
                        matches_pattern(a, &r) && matches_pattern(b, &r),
                        "{a} ∩ {b} = {r}"
                    );
                }
            }
        }
    }

    #[test]
    fn intersect_loses_nothing() {
        let all = alphabet();
        for a in &all {
            for b in &all {
                let Some(r) = intersect(a, b) else {
                    for x in &all {
                        assert!(
                            !(matches_pattern(a, x) && matches_pattern(b, x)),
                            "{a} ∩ {b} is None but both cover {x}"
                        );
                    }
                    continue;
                };
                for x in &all {
                    if matches_pattern(a, x) && matches_pattern(b, x) {
                        assert!(matches_pattern(&r, x), "{a} ∩ {b} = {r} loses {x}");
                    }
                }
            }
        }
    }

    #[test]
    fn matches_pattern_is_reflexive_and_transitive_on_the_alphabet() {
        let all = alphabet();
        for a in &all {
            assert!(matches_pattern(a, a), "{a}");
            for b in &all {
                for c in &all {
                    if matches_pattern(a, b) && matches_pattern(b, c) {
                        assert!(matches_pattern(a, c), "{a} covers {b} covers {c}");
                    }
                }
            }
        }
    }
}
