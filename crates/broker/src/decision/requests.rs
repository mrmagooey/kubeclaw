//! Method and path rules (docs/specs/2026-12-24-v2-task-target-scope.md TS21 to TS23): the pure matcher, the request
//! hygiene refusals and the method-override header names. No state; the catalog layer and a scope target's rules both
//! call `evaluate`.

use std::fmt;

use crate::scope::{MethodSet, RequestRules, Rule};

/// Most path segments a request may carry when any rule applies (TS22, TS23).
const MAX_REQUEST_SEGMENTS: usize = 64;

/// Headers some APIs read as a method override. Removed from the forwarded request whenever a rule applies (both
/// planes, through `remove_headers`). Lower case, as `HeaderName` renders them.
pub(crate) const METHOD_OVERRIDE_HEADERS: [&str; 3] = [
    "x-http-method-override",
    "x-http-method",
    "x-method-override",
];

/// Which rule list a verdict names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum List {
    Deny,
}

/// The outcome of one rule set for one request. `index` is the zero-based position in the canonical (sorted) list, the
/// number in the audit line's `deny:<n>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RuleVerdict {
    Allow,
    Deny { list: List, index: usize },
    AllowMiss,
}

/// Allowed is `!deny_hit && (allow.is_none() || allow_hit)`; a deny rule is reported before the allow list is read.
/// `path` is the serialised path after entry removal (dot segments gone); a query, if one is passed, is ignored.
pub(crate) fn evaluate(rules: &RequestRules, method: &str, path: &str) -> RuleVerdict {
    let req = segments(path);
    // Methods are tokens in upper case in a rule; a request may arrive as `delete` or `Delete`, which an upstream
    // can treat as DELETE, so compare case-insensitively (a deny rule must not be dodged by spelling).
    let method = method.to_ascii_uppercase();
    let hit =
        |rule: &Rule| method_matches(&rule.methods, &method) && path_matches(&rule.path, &req);
    if let Some(deny) = &rules.deny {
        if let Some(index) = deny.iter().position(hit) {
            return RuleVerdict::Deny {
                list: List::Deny,
                index,
            };
        }
    }
    match &rules.allow {
        Some(allow) if !allow.iter().any(hit) => RuleVerdict::AllowMiss,
        _ => RuleVerdict::Allow,
    }
}

fn method_matches(set: &MethodSet, method: &str) -> bool {
    match set {
        MethodSet::Any => true,
        MethodSet::Exact(list) => list.iter().any(|m| m == method),
    }
}

/// The path without its query or leading slash, split on `/`. `/` is one empty segment (so is a trailing slash's tail).
fn segments(path: &str) -> Vec<&str> {
    let path = path.split('?').next().unwrap_or("");
    path.strip_prefix('/').unwrap_or(path).split('/').collect()
}

fn path_matches(rule_path: &str, req: &[&str]) -> bool {
    segments_match_counting(&segments(rule_path), req).0
}

/// Segment-wise glob over (rule segments, request segments): `*` one non-empty segment, `**` zero or more segments of
/// any kind (the empty segment of a trailing slash included), anything else an exact, case-sensitive segment. A
/// dynamic program over two rows: exactly `(rule + 1) * (request + 1)` steps whatever the input, so two `**` cannot
/// blow up. Returns the match and the step count.
fn segments_match_counting(rule: &[&str], req: &[&str]) -> (bool, usize) {
    let (n, m) = (rule.len(), req.len());
    let mut steps = 0usize;
    // next[j]: rule[i + 1..] matches req[j..]
    let mut next = vec![false; m + 1];
    let mut cur = vec![false; m + 1];
    next[m] = true;
    for i in (0..n).rev() {
        for j in (0..=m).rev() {
            steps += 1;
            cur[j] = match rule[i] {
                "**" => next[j] || (j < m && cur[j + 1]),
                "*" => j < m && !req[j].is_empty() && next[j + 1],
                lit => j < m && req[j] == lit && next[j + 1],
            };
        }
        std::mem::swap(&mut next, &mut cur);
    }
    // After the loop `next` holds row 0. With no rule segments row 0 is the base row.
    steps += m + 1;
    (next[0], steps)
}

/// Why a request was refused before any rule ran (TS23).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hygiene {
    EncodedSeparator,
    Backslash,
    EmptySegment,
    TooDeep,
    DotDot,
    EncodedUnreserved,
}

impl fmt::Display for Hygiene {
    /// The `<kind>` of the audit line's `rule=hygiene:<kind>`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Hygiene::EncodedSeparator => "encoded_separator",
            Hygiene::Backslash => "backslash",
            Hygiene::EmptySegment => "empty_segment",
            Hygiene::TooDeep => "too_deep",
            Hygiene::DotDot => "dot_dot",
            Hygiene::EncodedUnreserved => "encoded_unreserved",
        })
    }
}

/// The TS23 refusals over the raw path (the part before `?`): `%2f`, `%5c`, `%2e`, `%00` or `%25` in any hex case,
/// any `%XX` that decodes to an unreserved character, a backslash, an empty segment other than the final one, or more
/// than 64 segments. Run when any rule applies, so the rule's reading and the upstream's cannot differ.
pub(crate) fn hygiene_refusal(raw_path: &str) -> Option<Hygiene> {
    let path = raw_path.split('?').next().unwrap_or("");
    if has_encoded_separator(path) {
        return Some(Hygiene::EncodedSeparator);
    }
    if has_encoded_unreserved(path) {
        return Some(Hygiene::EncodedUnreserved);
    }
    if path.contains('\\') {
        return Some(Hygiene::Backslash);
    }
    let segs = segments(path);
    // A `..` segment is refused by every route's traversal check; refusing it here too keeps a rule from ever reading a
    // path an upstream would resolve differently.
    if segs.contains(&"..") {
        return Some(Hygiene::DotDot);
    }
    if segs[..segs.len() - 1].iter().any(|s| s.is_empty()) {
        return Some(Hygiene::EmptySegment);
    }
    if segs.len() > MAX_REQUEST_SEGMENTS {
        return Some(Hygiene::TooDeep);
    }
    None
}

fn has_encoded_separator(path: &str) -> bool {
    path.as_bytes().windows(3).any(|w| {
        w[0] == b'%'
            && matches!(
                [w[1].to_ascii_lowercase(), w[2].to_ascii_lowercase()],
                [b'2', b'f'] | [b'5', b'c'] | [b'2', b'e'] | [b'0', b'0'] | [b'2', b'5']
            )
    })
}

/// A `%XX` that decodes to an RFC 3986 unreserved character (ALPHA, DIGIT, `-`, `.`, `_`, `~`). An upstream that
/// normalises it reads a different path than a rule does (`/%61dmin` is `/admin`), so it is refused rather than
/// normalised.
fn has_encoded_unreserved(path: &str) -> bool {
    path.as_bytes().windows(3).any(|w| {
        w[0] == b'%' && w[1].is_ascii_hexdigit() && w[2].is_ascii_hexdigit() && {
            let b = (hex(w[1]) << 4) | hex(w[2]);
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')
        }
    })
}

fn hex(c: u8) -> u8 {
    (c as char).to_digit(16).unwrap_or(0) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scope::{RequestRules, RuleLimits};
    use serde_json::{json, Value};

    fn rules(v: Value) -> RequestRules {
        RequestRules::parse(&v, &RuleLimits::catalog(), "t").expect("rules parse")
    }

    fn allow_only(path: &str) -> RequestRules {
        rules(json!({"allow": [{"methods": ["*"], "path": path}]}))
    }

    fn passes(r: &RequestRules, method: &str, path: &str) -> bool {
        matches!(evaluate(r, method, path), RuleVerdict::Allow)
    }

    #[test]
    fn star_matches_one_nonempty_segment() {
        let r = allow_only("/a/*");
        assert!(passes(&r, "GET", "/a/b"));
        assert!(!passes(&r, "GET", "/a/"));
        assert!(!passes(&r, "GET", "/a"));
        assert!(!passes(&r, "GET", "/a/b/c"));
        let mid = allow_only("/a/*/c");
        assert!(passes(&mid, "GET", "/a/x/c"));
        assert!(!passes(&mid, "GET", "/a//c"));
        assert!(!passes(&mid, "GET", "/a/c"));
    }

    #[test]
    fn double_star_matches_zero_or_more_and_a_trailing_slash() {
        let r = allow_only("/a/**");
        for p in ["/a", "/a/", "/a/b", "/a/b/c", "/a/b/c/"] {
            assert!(passes(&r, "GET", p), "{p}");
        }
        for p in ["/ab", "/b", "/", "/b/a"] {
            assert!(!passes(&r, "GET", p), "{p}");
        }
        let all = allow_only("/**");
        assert!(passes(&all, "GET", "/"));
        assert!(passes(&all, "GET", "/x/y"));
        let mid = allow_only("/a/**/z");
        for p in ["/a/z", "/a/b/z", "/a/b/c/z"] {
            assert!(passes(&mid, "GET", p), "{p}");
        }
        for p in ["/a/z/", "/a/b", "/z"] {
            assert!(!passes(&mid, "GET", p), "{p}");
        }
    }

    #[test]
    fn trailing_slash_and_case_are_significant() {
        let r = allow_only("/a/b");
        assert!(passes(&r, "GET", "/a/b"));
        assert!(!passes(&r, "GET", "/a/b/"));
        let slash = allow_only("/a/b/");
        assert!(passes(&slash, "GET", "/a/b/"));
        assert!(!passes(&slash, "GET", "/a/b"));
        let upper = allow_only("/Repos");
        assert!(passes(&upper, "GET", "/Repos"));
        assert!(!passes(&upper, "GET", "/repos"));
        let root = allow_only("/");
        assert!(passes(&root, "GET", "/"));
        assert!(!passes(&root, "GET", "/a"));
    }

    #[test]
    fn deny_wins_over_allow() {
        let r = rules(json!({
            "allow": [{"methods": ["*"], "path": "/**"}],
            "deny": [
                {"methods": ["DELETE"], "path": "/x/**"},
                {"methods": ["*"], "path": "/secret/**"}
            ]
        }));
        // Canonical order is by path: /secret/** then /x/**.
        assert_eq!(
            evaluate(&r, "GET", "/secret/k"),
            RuleVerdict::Deny {
                list: List::Deny,
                index: 0
            }
        );
        assert_eq!(
            evaluate(&r, "DELETE", "/x/1"),
            RuleVerdict::Deny {
                list: List::Deny,
                index: 1
            }
        );
        assert!(passes(&r, "GET", "/x/1"));
        assert!(passes(&r, "GET", "/pub"));
    }

    #[test]
    fn deny_only_allows_everything_else() {
        let r = rules(json!({"deny": [{"methods": ["DELETE"], "path": "/**"}]}));
        assert!(passes(&r, "GET", "/anything/at/all"));
        assert!(passes(&r, "POST", "/"));
        assert_eq!(
            evaluate(&r, "DELETE", "/a"),
            RuleVerdict::Deny {
                list: List::Deny,
                index: 0
            }
        );
    }

    #[test]
    fn allow_list_refuses_the_unmatched() {
        let r = rules(json!({"allow": [{"methods": ["GET"], "path": "/ok/**"}]}));
        assert!(passes(&r, "GET", "/ok/1"));
        assert_eq!(evaluate(&r, "GET", "/other"), RuleVerdict::AllowMiss);
        assert_eq!(evaluate(&r, "POST", "/ok/1"), RuleVerdict::AllowMiss);
    }

    #[test]
    fn methods_are_exact_and_head_is_not_get() {
        let r = rules(json!({"allow": [{"methods": ["GET", "POST"], "path": "/a"}]}));
        assert!(passes(&r, "GET", "/a"));
        assert!(passes(&r, "POST", "/a"));
        assert!(!passes(&r, "HEAD", "/a"));
        // Case-insensitive on the request side: a spelling cannot dodge a rule.
        assert!(passes(&r, "get", "/a"));
        assert!(passes(&r, "Post", "/a"));
        assert!(!passes(&r, "head", "/a"));
        assert!(!passes(&r, "PUT", "/a"));
        let any = allow_only("/a");
        assert!(passes(&any, "PROPFIND", "/a"));
        assert!(passes(&any, "HEAD", "/a"));
    }

    #[test]
    fn two_double_stars_are_bounded_in_work() {
        let segs: Vec<&str> = std::iter::repeat_n("a", 64).collect();
        let req = format!("/{}", segs.join("/"));
        for rule in ["/**/**", "/**/**/b", "/**/a/**/b", "/**/a/**"] {
            let (rule_segs, req_segs) = (segments(rule), segments(&req));
            let (_, steps) = segments_match_counting(&rule_segs, &req_segs);
            let bound = (rule_segs.len() + 1) * (req_segs.len() + 1);
            assert!(
                steps <= bound,
                "{rule}: {steps} steps over the bound {bound}"
            );
        }
        let r = allow_only("/**/**");
        assert!(passes(&r, "GET", &req));
        let miss = allow_only("/**/a/**/b");
        assert!(!passes(&miss, "GET", &req));
    }

    #[test]
    fn rule_grammar_table() {
        let ok = |path: &str| {
            RequestRules::parse(
                &json!({"allow": [{"methods": ["GET"], "path": path}]}),
                &RuleLimits::catalog(),
                "t",
            )
            .is_ok()
        };
        for p in [
            "/",
            "/a/b",
            "/a/*/c",
            "/**",
            "/a/**/b/**",
            "/a-b_c.d~e!$&'()+,;=:@",
        ] {
            assert!(ok(p), "{p} should parse");
        }
        let too_long = format!("/{}", "a".repeat(256));
        for p in [
            "a",
            "",
            "/a*",
            "/*a",
            "/a/**/b/**/c/**",
            "/a b",
            "/a%2f",
            "/a?x",
            "/a\\b",
            "/a#f",
            too_long.as_str(),
        ] {
            assert!(!ok(p), "{p:?} should be refused");
        }
        let methods = |m: Value| {
            RequestRules::parse(
                &json!({"deny": [{"methods": m, "path": "/a"}]}),
                &RuleLimits::catalog(),
                "t",
            )
            .is_ok()
        };
        assert!(methods(json!(["*"])));
        assert!(methods(json!(["GET", "M-SEARCH", "X_Y9"])));
        assert!(!methods(json!([])));
        assert!(!methods(json!(["get"])));
        assert!(!methods(json!(["*", "GET"])));
        assert!(!methods(json!(["GET HEAD"])));
        assert!(!methods(json!([
            "A", "B", "C", "D", "E", "F", "G", "H", "I"
        ])));
    }

    #[test]
    fn hygiene_table() {
        let refused = [
            ("/a%2fb", Hygiene::EncodedSeparator),
            ("/a%2Fb", Hygiene::EncodedSeparator),
            ("/a%5cb", Hygiene::EncodedSeparator),
            ("/a%5Cb", Hygiene::EncodedSeparator),
            ("/a%2eb", Hygiene::EncodedSeparator),
            ("/a%2Eb", Hygiene::EncodedSeparator),
            ("/a%00b", Hygiene::EncodedSeparator),
            ("/a%25b", Hygiene::EncodedSeparator),
            ("/%61dmin", Hygiene::EncodedUnreserved),
            ("/%41dmin", Hygiene::EncodedUnreserved),
            ("/a%7e", Hygiene::EncodedUnreserved),
            ("/a%7E", Hygiene::EncodedUnreserved),
            ("/a%2d", Hygiene::EncodedUnreserved),
            ("/a%5F", Hygiene::EncodedUnreserved),
            ("/a%30", Hygiene::EncodedUnreserved),
            ("/a%39", Hygiene::EncodedUnreserved),
            ("/a\\b", Hygiene::Backslash),
            ("//", Hygiene::EmptySegment),
            ("/a//b", Hygiene::EmptySegment),
            ("//a", Hygiene::EmptySegment),
            ("/a//", Hygiene::EmptySegment),
            ("/..", Hygiene::DotDot),
            ("/a/..", Hygiene::DotDot),
            ("/a/../b", Hygiene::DotDot),
        ];
        for (p, kind) in refused {
            assert_eq!(hygiene_refusal(p), Some(kind), "{p}");
        }
        for ok in [
            "/", "/a", "/a/", "/a/b/", "/a%2", "/a%20b", "/a%20", "/a%7B", "/a%2g", "/a%3a",
            "/a.b", "/a..b", "/..a", "/.a",
        ] {
            assert_eq!(hygiene_refusal(ok), None, "{ok}");
        }
        // The query never counts.
        assert_eq!(hygiene_refusal("/a?x=%2f//\\"), None);
        // Depth: 64 segments pass (with or without a final slash), 65 are refused.
        let deep = |n: usize| format!("/{}", vec!["a"; n].join("/"));
        assert_eq!(hygiene_refusal(&deep(64)), None);
        assert_eq!(hygiene_refusal(&format!("{}/", deep(63))), None);
        assert_eq!(hygiene_refusal(&deep(65)), Some(Hygiene::TooDeep));
        assert_eq!(
            hygiene_refusal(&format!("{}/", deep(64))),
            Some(Hygiene::TooDeep)
        );
    }

    #[test]
    fn hygiene_kinds_render_for_the_audit_line() {
        assert_eq!(Hygiene::EncodedSeparator.to_string(), "encoded_separator");
        assert_eq!(Hygiene::Backslash.to_string(), "backslash");
        assert_eq!(Hygiene::EmptySegment.to_string(), "empty_segment");
        assert_eq!(Hygiene::TooDeep.to_string(), "too_deep");
        assert_eq!(Hygiene::EncodedUnreserved.to_string(), "encoded_unreserved");
    }

    #[test]
    fn method_override_headers_are_lower_case_names() {
        assert_eq!(
            METHOD_OVERRIDE_HEADERS,
            [
                "x-http-method-override",
                "x-http-method",
                "x-method-override"
            ]
        );
    }

    #[test]
    fn matched_path_is_the_serialised_path() {
        let r = allow_only("/a/c");
        let serialised =
            super::super::path::url_serialised("https", "h.example", "/a/./b/../c?q=/z");
        let path = serialised.split('?').next().unwrap();
        assert_eq!(path, "/a/c");
        assert!(passes(&r, "GET", path));
        // A raw dot segment is a literal segment to the matcher: the caller serialises first.
        assert!(!passes(&r, "GET", "/a/./c"));
    }

    #[test]
    fn a_deny_is_not_dodged_by_method_spelling() {
        let r = rules(json!({"deny": [{"methods": ["DELETE"], "path": "/x"}]}));
        for m in ["DELETE", "delete", "Delete", "dElEtE"] {
            assert!(
                matches!(evaluate(&r, m, "/x"), RuleVerdict::Deny { .. }),
                "{m}"
            );
        }
        assert!(passes(&r, "GET", "/x"));
        let a = rules(json!({"allow": [{"methods": ["GET"], "path": "/x"}]}));
        assert_eq!(evaluate(&a, "HEAD", "/x"), RuleVerdict::AllowMiss);
        assert_eq!(evaluate(&a, "head", "/x"), RuleVerdict::AllowMiss);
    }

    #[test]
    fn path_parameters_are_part_of_the_segment_an_accepted_gap() {
        // `/admin;x=1` is one segment `admin;x=1`: a deny on `/admin` does not match it. Some upstreams strip
        // `;params` before routing; the spec accepts this gap (rules match the serialised path as written).
        let r = rules(json!({"deny": [{"methods": ["*"], "path": "/admin"}]}));
        assert!(passes(&r, "GET", "/admin;x=1"));
        assert!(matches!(
            evaluate(&r, "GET", "/admin"),
            RuleVerdict::Deny { .. }
        ));
    }

    #[test]
    fn literal_encoded_dot_dot_is_refused_and_case_is_exact() {
        assert_eq!(
            hygiene_refusal("/a/%2e%2e/admin"),
            Some(Hygiene::EncodedSeparator)
        );
        assert_eq!(
            hygiene_refusal("/a/%2E%2E/admin"),
            Some(Hygiene::EncodedSeparator)
        );
        let r = rules(json!({"deny": [{"methods": ["*"], "path": "/admin"}]}));
        assert!(passes(&r, "GET", "/ADMIN"));
    }
}
