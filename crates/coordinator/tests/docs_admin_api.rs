//! `docs/ADMIN-API.md` and the coordinator's routes must agree, in both directions.
//!
//! The admin listener's routes (port 9002) come from `kubeclaw_coordinator::admin::route_table()` (the access
//! table, spec 2026-11-29-v2-central-admin-authz A9). The blob listener's routes (port 9001) are parsed from the
//! `.route(` calls in `blob.rs`.
//!
//! * Direction 1: every `(method, path)` in the table has an exactly matching `### METHOD /path` heading.
//! * Direction 2: every such heading is in the table or in `OTHER_LISTENER_ROUTES` (pinned below; each entry must
//!   itself be a heading, and every route `blob.rs` registers must be documented).
//! * Grants: for every `Grant` route, the section under its heading, or else the intro of its enclosing `##` group,
//!   mentions the route's resource string.
//!
//! Matching is exact after normalisation: the doc and axum both spell path parameters `:name`, so no rewriting is
//! needed; a heading's text is trimmed and compared whole, never by substring. Field-level accuracy is out of scope.

use std::collections::BTreeSet;

use kubeclaw_coordinator::admin::access::Access;
use kubeclaw_coordinator::admin::route_table;

/// Documented routes served by something other than the admin access table: the blob listener (port 9001),
/// the workload gateway's cross-listed `POST /v1/agent-runs` and the unauthenticated probe `GET /healthz`, which is
/// outside the access middleware.
const OTHER_LISTENER_ROUTES: &[(&str, &str)] = &[
    ("POST", "/v1/blobs"),
    ("GET", "/v1/blobs/:sha256"),
    ("POST", "/v1/channel-token"),
    ("POST", "/v1/agent-runs"),
    ("GET", "/healthz"),
];

/// Every `(METHOD, path)` registered by the `.route(` calls in `src`.
fn routes_in(src: &str) -> BTreeSet<(String, String)> {
    let mut out = BTreeSet::new();
    for chunk in src.split(".route(").skip(1) {
        // The argument list of this call: up to its closing paren at depth 0.
        let mut depth = 1usize;
        let mut end = chunk.len();
        for (i, c) in chunk.char_indices() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = i;
                        break;
                    }
                }
                _ => {}
            }
        }
        let args = chunk[..end].trim_start();
        let Some(rest) = args.strip_prefix('"') else {
            continue;
        };
        let Some((path, handlers)) = rest.split_once('"') else {
            continue;
        };
        let mut found = false;
        for method in ["get", "post", "put", "delete", "patch"] {
            // `get(` as a whole word: not `list_get(` and not `get_tool_route(`.
            let needle = format!("{method}(");
            let mut from = 0;
            while let Some(pos) = handlers[from..].find(&needle) {
                let at = from + pos;
                let prev = handlers[..at].chars().next_back();
                if !prev.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                    out.insert((method.to_uppercase(), path.to_string()));
                    found = true;
                }
                from = at + needle.len();
            }
        }
        assert!(found, "route {path:?} registers no recognised method");
    }
    out
}

fn read(rel: &str) -> String {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("reading {}: {e}", p.display()))
}

/// The route headings of the doc: `### METHOD /path`, with the line index of each. Lines inside fenced code blocks are skipped.
fn route_headings(doc: &str) -> Vec<(usize, String, String)> {
    let mut out = Vec::new();
    let mut fenced = false;
    for (i, line) in doc.lines().enumerate() {
        if line.trim_start().starts_with("```") || line.trim_start().starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        let Some(rest) = line.strip_prefix("### ") else {
            continue;
        };
        let Some((method, path)) = rest.split_once(' ') else {
            continue;
        };
        if ["GET", "POST", "PUT", "PATCH", "DELETE"].contains(&method)
            && path.trim().starts_with('/')
        {
            out.push((i, method.to_string(), path.trim().to_string()));
        }
    }
    out
}

/// The text under the heading at line `at`, up to the next `###` or `##` heading.
fn section(doc: &str, at: usize) -> String {
    let mut out = String::new();
    for line in doc.lines().skip(at + 1) {
        if line.starts_with("## ") || line.starts_with("### ") {
            break;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// The intro of the `##` group enclosing the heading at line `at`: the text between the `## ` line and the next heading.
fn group_intro(doc: &str, at: usize) -> String {
    let lines: Vec<&str> = doc.lines().collect();
    let start = (0..at)
        .rev()
        .find(|&i| lines[i].starts_with("## "))
        .unwrap_or(0);
    section(doc, start)
}

/// `METHOD /path` strings that appear as a heading more than once.
fn duplicate_headings(doc: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut dups = BTreeSet::new();
    for (_, m, p) in route_headings(doc) {
        if !seen.insert((m.clone(), p.clone())) {
            dups.insert(format!("{m} {p}"));
        }
    }
    dups.into_iter().collect()
}

fn doc_set(doc: &str) -> BTreeSet<(String, String)> {
    route_headings(doc)
        .into_iter()
        .map(|(_, m, p)| (m, p))
        .collect()
}

fn table_set() -> BTreeSet<(String, String)> {
    route_table()
        .into_iter()
        .map(|s| (s.method.to_string(), s.path.to_string()))
        .collect()
}

#[test]
fn the_route_extractor_reads_the_known_shapes() {
    let src = r#"
        .route("/a", get(x::list_get_route).post(y))
        .route(
            "/b/:id",
            put(f).get(g::get_b_route).delete(d),
        )
    "#;
    let got: Vec<_> = routes_in(src).into_iter().collect();
    assert_eq!(
        got,
        vec![
            ("DELETE".to_string(), "/b/:id".to_string()),
            ("GET".to_string(), "/a".to_string()),
            ("GET".to_string(), "/b/:id".to_string()),
            ("POST".to_string(), "/a".to_string()),
            ("PUT".to_string(), "/b/:id".to_string()),
        ]
    );
}

#[test]
fn the_heading_parser_skips_fences_and_finds_duplicates() {
    let doc = "### GET /a\n\n```\n### POST /in-fence\n```\n\n~~~\n### PUT /tilde\n~~~\n### POST /b\n### GET /a\n### not a route\n";
    let got: Vec<_> = route_headings(doc)
        .into_iter()
        .map(|(_, m, p)| format!("{m} {p}"))
        .collect();
    assert_eq!(got, vec!["GET /a", "POST /b", "GET /a"]);
    assert_eq!(duplicate_headings(doc), vec!["GET /a".to_string()]);
    assert!(duplicate_headings("### GET /a\n### POST /a\n").is_empty());
}

#[test]
fn no_route_heading_appears_twice() {
    let doc = read("../../docs/ADMIN-API.md");
    let dups = duplicate_headings(&doc);
    assert!(dups.is_empty(), "duplicate `### METHOD /path` headings: {dups:#?}");
}

#[test]
fn every_table_route_has_an_exact_heading() {
    let doc = read("../../docs/ADMIN-API.md");
    let headings = doc_set(&doc);
    let table = table_set();
    assert!(table.len() >= 50, "route table looks broken: {table:?}");
    let missing: Vec<String> = table
        .difference(&headings)
        .map(|(m, p)| format!("{m} {p}"))
        .collect();
    assert!(
        missing.is_empty(),
        "routes in the access table without a `### METHOD /path` heading: {missing:#?}"
    );
}

#[test]
fn every_heading_is_a_served_route() {
    let doc = read("../../docs/ADMIN-API.md");
    let headings = doc_set(&doc);
    let mut known = table_set();
    known.extend(
        OTHER_LISTENER_ROUTES
            .iter()
            .map(|(m, p)| (m.to_string(), p.to_string())),
    );
    let stale: Vec<String> = headings
        .difference(&known)
        .map(|(m, p)| format!("{m} {p}"))
        .collect();
    assert!(stale.is_empty(), "headings for routes that are neither in the access table nor OTHER_LISTENER_ROUTES: {stale:#?}");
}

#[test]
fn the_other_listener_allow_list_cannot_rot() {
    let doc = read("../../docs/ADMIN-API.md");
    let headings = doc_set(&doc);
    let table = table_set();
    for (m, p) in OTHER_LISTENER_ROUTES {
        let key = (m.to_string(), p.to_string());
        assert!(
            headings.contains(&key),
            "OTHER_LISTENER_ROUTES entry {m} {p} has no heading in ADMIN-API.md"
        );
        assert!(
            !table.contains(&key),
            "{m} {p} is in the access table: remove it from OTHER_LISTENER_ROUTES"
        );
    }
    // Every route the blob listener registers is documented, and is on the allow-list.
    let blob = routes_in(&read("src/blob.rs"));
    assert!(
        blob.len() >= 3,
        "blob route extraction looks broken: {blob:?}"
    );
    for (m, p) in blob {
        assert!(
            headings.contains(&(m.clone(), p.clone())),
            "blob route {m} {p} is not documented in ADMIN-API.md"
        );
        assert!(
            OTHER_LISTENER_ROUTES
                .iter()
                .any(|(am, ap)| *am == m && *ap == p),
            "blob route {m} {p} is missing from OTHER_LISTENER_ROUTES"
        );
    }
}

#[test]
fn every_grant_route_section_names_its_resource() {
    let doc = read("../../docs/ADMIN-API.md");
    let headings = route_headings(&doc);
    let mut failures = Vec::new();
    for spec in route_table() {
        let Access::Grant { resource, .. } = spec.access else {
            continue;
        };
        let Some((at, _, _)) = headings
            .iter()
            .find(|(_, m, p)| *m == spec.method.as_str() && p == spec.path)
        else {
            continue; // reported by every_table_route_has_an_exact_heading
        };
        // The grant is stated either in the route's own section or once in the intro of its `##` group.
        if !section(&doc, *at).contains(resource) && !group_intro(&doc, *at).contains(resource) {
            failures.push(format!(
                "{} {} does not mention {resource}",
                spec.method, spec.path
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "grant not stated in the route's own section: {failures:#?}"
    );
}

#[test]
fn the_reference_states_the_cross_cutting_facts() {
    let doc = read("../../docs/ADMIN-API.md");
    for needle in [
        "next_cursor",
        "one hour",
        "same-origin",
        "external_ref",
        "KUBECLAW_CHANNEL_TOKEN_MAX_TTL_SECS",
        "x-kubeclaw-channel-credential",
        "API keys",
        "reply_default",
        "detail_in_groups",
        "channel_instance:<id>:output",
        "Authorization order",
    ] {
        assert!(doc.contains(needle), "ADMIN-API.md must mention {needle:?}");
    }
}
