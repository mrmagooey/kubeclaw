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
//! needed; a heading's text is trimmed and compared whole, never by substring.
//!
//! The second half of the file checks field and error-code sets (the approval, agent-run, schedule and audit objects, the
//! channel-instance body, the run statuses and the `409` codes) against sets derived from the code. Value-level accuracy
//! (types, meanings, the `via` values) is not checked.

use std::collections::BTreeSet;

use kubeclaw_coordinator::admin::access::Access;
use kubeclaw_coordinator::admin::route_table;

/// Documented routes served by something other than the admin access table: the blob listener (port 9001),
/// the unauthenticated probe `GET /healthz`, which is
/// outside the access middleware.
const OTHER_LISTENER_ROUTES: &[(&str, &str)] = &[
    ("POST", "/v1/blobs"),
    ("GET", "/v1/blobs/:sha256"),
    ("POST", "/v1/channel-token"),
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

// ---------------------------------------------------------------------------------------------------------------------
// Field-level and error-code checks. Each derives its expected set from the code (a serialized struct, a handler's source,
// the request schema or the status enum), never from a list kept here, and asserts the set is non-trivial so a broken
// extraction cannot pass by comparing two empty sets.
// ---------------------------------------------------------------------------------------------------------------------

use std::collections::BTreeSet as Set;

fn route_section(doc: &str, method: &str, path: &str) -> String {
    let (at, _, _) = route_headings(doc)
        .into_iter()
        .find(|(_, m, p)| m == method && p == path)
        .unwrap_or_else(|| panic!("no heading for {method} {path}"));
    section(doc, at)
}

/// The names between the first `{` and the next `}` after `marker` in `text`, split on commas (newlines and spaces trimmed).
fn brace_set(text: &str, marker: &str) -> Set<String> {
    let at = text
        .find(marker)
        .unwrap_or_else(|| panic!("marker {marker:?} not found in the doc section"));
    let rest = &text[at + marker.len()..];
    let open = rest.find('{').expect("no `{` after the marker");
    let close = rest[open..].find('}').expect("no closing `}`") + open;
    rest[open + 1..close]
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Every backticked token in the first cell of each markdown table row of `text`.
fn first_cell_tokens(text: &str) -> Set<String> {
    let mut out = Set::new();
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("| ") else {
            continue;
        };
        let cell = rest.split(" | ").next().unwrap_or("");
        let mut parts = cell.split('`');
        parts.next();
        while let (Some(tok), Some(_)) = (parts.next(), parts.next()) {
            out.insert(tok.to_string());
        }
    }
    out
}

/// The backticked tokens in the first column of the markdown table whose header row is exactly `header` (and no other table).
fn table_first_column(text: &str, header: &str) -> Set<String> {
    let mut lines = text.lines().skip_while(|l| *l != header);
    assert!(lines.next().is_some(), "table {header:?} not found");
    let mut out = Set::new();
    for line in lines.skip(1).take_while(|l| l.starts_with("| ")) {
        let cell = line[2..].split(" | ").next().unwrap_or("");
        let mut parts = cell.split('`');
        parts.next();
        while let (Some(tok), Some(_)) = (parts.next(), parts.next()) {
            out.insert(tok.to_string());
        }
    }
    out
}

/// The source of the free function `name` in `src`, up to its closing `\n}` at column 0.
fn fn_body<'a>(src: &'a str, name: &str) -> &'a str {
    let start = src
        .find(&format!("fn {name}("))
        .unwrap_or_else(|| panic!("fn {name} not found"));
    let end = src[start..].find("\n}\n").expect("fn end") + start;
    &src[start..end]
}

/// Keys written as `"key":` at the start of a line (a `json!({ ... })` literal, one key per line).
fn json_literal_keys(body: &str) -> Set<String> {
    body.lines()
        .filter_map(|l| {
            let l = l.trim_start().strip_prefix('"')?;
            let (key, rest) = l.split_once('"')?;
            rest.starts_with(':').then(|| key.to_string())
        })
        .collect()
}

/// Keys assigned as `v["key"] = ...`.
fn index_assigned_keys(body: &str) -> Set<String> {
    body.lines()
        .filter_map(|l| {
            let l = l.trim_start().strip_prefix("v[\"")?;
            let (key, rest) = l.split_once('"')?;
            rest.starts_with("] =").then(|| key.to_string())
        })
        .collect()
}

#[test]
fn the_field_extractors_read_the_known_shapes() {
    let doc = "A run is `{id, profile,\nmode}` x\n| `a`, `b` | t |\n| `c` | t |\n| plain | t |\n";
    assert_eq!(
        brace_set(doc, "A run is `"),
        ["id", "profile", "mode"].map(String::from).into_iter().collect()
    );
    assert_eq!(
        first_cell_tokens(doc),
        ["a", "b", "c"].map(String::from).into_iter().collect()
    );
    let tbl = "| `x` | t |\n| `a`, `b` | t |\n\n| `status` | M |\n| --- | --- |\n| `p` | `q` |\n| `r`, `s` | t |\n\n| `z` | t |\n";
    assert_eq!(
        table_first_column(tbl, "| `status` | M |"),
        ["p", "r", "s"].map(String::from).into_iter().collect()
    );
    let src = "fn f() -> Value {\n    json!({\n        \"id\": r.id,\n        \"x\": 1,\n    })\n}\n";
    assert_eq!(json_literal_keys(fn_body(src, "f")).len(), 2);
    assert_eq!(index_assigned_keys("    v[\"a\"] = 1;\n    v[\"b\"] = 2;\n    other[\"c\"] = 3;\n").len(), 2);
}

#[test]
fn the_approval_object_documents_every_serialized_field() {
    use kubeclaw_coordinator::turn::approval::{ApprovalState, ApprovalView};
    use kubeclaw_store::PrincipalId;
    let now = chrono::Utc::now();
    let view = ApprovalView {
        id: uuid::Uuid::nil(),
        principal: PrincipalId(uuid::Uuid::nil()),
        state: ApprovalState::Pending,
        resolution: None,
        tool: "t".into(),
        source: serde_json::json!({}),
        reasons: serde_json::json!([]),
        rewritten_by: None,
        arguments_sha256: String::new(),
        turn_id: String::new(),
        channel_instance: String::new(),
        conversation_ref: String::new(),
        created_at: now,
        expires_at: now,
        decided_at: None,
        rationale: None,
        agent_run: None,
        parked: false,
        announced: false,
        decided_by: None,
        started_via: None,
        parent_task: None,
    };
    let keys: Set<String> = serde_json::to_value(&view)
        .unwrap()
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    assert!(keys.len() >= 17 && keys.contains("announced"), "{keys:?}");
    let doc = read("../../docs/ADMIN-API.md");
    // The object is documented in the intro of the `## User approvals` group, not under a route.
    let (at, _, _) = route_headings(&doc)
        .into_iter()
        .find(|(_, m, p)| m == "GET" && p == "/v1/approvals")
        .unwrap();
    let intro = group_intro(&doc, at);
    // The base fields, then the subagent fields as a second group; the two must not overlap.
    let base = brace_set(&intro, "- **Object.** `");
    let extra = brace_set(&intro, "the subagent fields `");
    assert!(base.is_disjoint(&extra), "{base:?} {extra:?}");
    let documented: Set<String> = base.union(&extra).cloned().collect();
    assert_eq!(documented, keys, "User approvals `Object.` lists vs the serialized ApprovalView");
}

#[test]
fn the_run_schedule_and_audit_objects_document_every_field() {
    let doc = read("../../docs/ADMIN-API.md");

    // Agent runs: the list object, then the extra detail fields.
    let agent = read("src/admin/agent_routes.rs");
    // The operator list object: the keys of every run object, the agent run's counters, and the operator-only keys `run_summary` adds as
    // `("key", json!(..))` pairs.
    let mut summary: Set<String> = kubeclaw_coordinator::admin::run_view::COMMON_KEYS.iter().map(|k| k.to_string()).collect();
    summary.extend(kubeclaw_coordinator::admin::run_view::AGENT_KEYS.iter().map(|k| k.to_string()));
    summary.extend(fn_body(&agent, "run_summary").lines().filter_map(|l| {
        let l = l.trim_start().strip_prefix("(\"")?;
        let (key, rest) = l.split_once('"')?;
        (rest.starts_with(", json!(") || rest.starts_with(", timefmt::value(")).then(|| key.to_string())
    }));
    let detail = index_assigned_keys(fn_body(&agent, "run_full"));
    assert!(summary.len() >= 20 && detail.len() >= 11, "{summary:?} {detail:?}");
    let list = route_section(&doc, "GET", "/admin/agent-runs");
    assert_eq!(brace_set(&list, "A run in a list is `"), summary, "agent run list object");
    let one = route_section(&doc, "GET", "/admin/agent-runs/:id");
    let documented = first_cell_tokens(&one);
    // The detail view adds exactly the keys `run_full` assigns on top of the summary.
    for k in detail.iter().filter(|k| !summary.contains(*k)) {
        assert!(documented.contains(k), "agent run detail field {k} is not in the detail table");
    }
    for k in &documented {
        assert!(
            summary.contains(k) || detail.contains(k),
            "agent run detail table documents {k}, which the handler does not serialize"
        );
    }

    // Run statuses: every `as_str` arm of the store enum is a row of the status table.
    let store = read("../store/src/agent_run.rs");
    let as_str = fn_body_method(&store, "as_str", "RunStatus::Pending");
    let statuses: Set<String> = as_str
        .lines()
        .filter_map(|l| {
            let (_, v) = l.split_once("=> \"")?;
            Some(v.split('"').next()?.to_string())
        })
        .collect();
    assert!(statuses.len() >= 9 && statuses.contains("waiting"), "{statuses:?}");
    let doc_statuses = table_first_column(&list, "| `status` | Meaning |");
    assert_eq!(doc_statuses, statuses, "run status table vs RunStatus::as_str");

    // Schedules.
    let sched = read("src/admin/schedule_routes.rs");
    let keys = json_literal_keys(fn_body(&sched, "schedule_json"));
    assert!(keys.len() >= 13, "{keys:?}");
    let doc_sched = route_section(&doc, "GET", "/admin/schedules");
    assert_eq!(brace_set(&doc_sched, "each `"), keys, "schedule object");

    // Audit rows: the fields of the response struct.
    let audit = read("src/admin/audit_routes.rs");
    let start = audit.find("struct AuditRowResponse {").expect("struct");
    let end = audit[start..].find("\n}").unwrap() + start;
    let fields: Set<String> = audit[start..end]
        .lines()
        .skip(1)
        .filter_map(|l| {
            let l = l.trim();
            let (name, _) = l.split_once(": ")?;
            (!l.starts_with("//") && !name.contains(' ')).then(|| name.to_string())
        })
        .collect();
    assert!(fields.len() >= 11 && fields.contains("via") && fields.contains("turn_id"), "{fields:?}");
    let doc_audit = route_section(&doc, "GET", "/admin/audit/authz");
    // The field table lists exactly the response struct's fields.
    assert_eq!(first_cell_tokens(&doc_audit), fields, "audit row field table vs AuditRowResponse");
}

/// The text of the `fn name` whose body mentions `needle` (an enum's `as_str` among several types' in one file).
fn fn_body_method<'a>(src: &'a str, name: &str, needle: &str) -> &'a str {
    let mut from = 0;
    while let Some(p) = src[from..].find(&format!("fn {name}(")) {
        let start = from + p;
        let end = src[start..].find("\n    }\n").map_or(src.len(), |e| start + e);
        if src[start..end].contains(needle) {
            return &src[start..end];
        }
        from = start + 1;
    }
    panic!("no fn {name} containing {needle}");
}

#[test]
fn the_channel_instance_body_documents_every_schema_property() {
    let schema: serde_json::Value = serde_json::from_str(&read("../proto/schemas/manifest-channel-instance.schema.json")).unwrap();
    let props = schema["properties"].as_object().unwrap();
    let output = props["output"]["properties"].as_object().unwrap();
    assert!(props.len() >= 9 && output.len() >= 8, "schema read looks broken");
    let doc = read("../../docs/ADMIN-API.md");
    let put = route_section(&doc, "PUT", "/admin/channel-instances/:id");
    let table = first_cell_tokens(&put);
    for k in props.keys() {
        assert!(table.contains(k), "channel instance body field {k} is not in the body table");
    }
    // The `output` keys are described in the paragraph that introduces the `output` object, each as "`key` (".
    let para_at = put.find("An optional `output` object").expect("the `output` paragraph");
    let para = put[para_at..].split("\n\n").next().unwrap();
    for k in output.keys() {
        assert!(para.contains(&format!("`{k}` (")), "channel instance output key {k} is not described in the output paragraph");
    }
    for k in &table {
        assert!(
            props.contains_key(k),
            "the body table documents {k}, which the schema does not allow"
        );
    }
}

/// The `409` codes of the admin listener: every code of the registry (`admin/codes.rs`) with status 409, and the concrete members of
/// the `cannot_<action>_self` family (the actions are asserted to be the `StatusAction` variants of the user routes plus `erase`).
#[test]
fn every_409_code_is_in_the_conflict_table_and_back() {
    use kubeclaw_coordinator::admin::codes;
    let mut codes: Set<String> = codes::CODES.iter().filter(|s| s.status == 409).map(|s| s.code.to_string()).collect();
    let users = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/admin/user_routes.rs")).unwrap();
    assert!(users.contains("format!(\"cannot_{action_name}_self\")"), "the self-action codes moved: update this test");
    for a in ["approve", "disable", "enable", "erase"] {
        codes.insert(format!("cannot_{a}_self"));
    }
    assert!(
        codes.len() >= 30 && ["not_pending", "in_use", "secret_referenced", "backend_read_only", "cannot_erase_self", "username_taken"].iter().all(|c| codes.contains(*c)),
        "extraction looks broken: {codes:?}"
    );

    let doc = read("../../docs/ADMIN-API.md");
    let (at, _) = doc
        .lines()
        .enumerate()
        .find(|(_, l)| *l == "### 409 conflict codes")
        .expect("ADMIN-API.md needs a `### 409 conflict codes` section");
    let documented = first_cell_tokens(&section(&doc, at));
    let missing: Vec<_> = codes.difference(&documented).collect();
    assert!(missing.is_empty(), "409 codes in the handlers but not in the table: {missing:?}");
    let stale: Vec<_> = documented.difference(&codes).filter(|c| *c != "code").collect();
    assert!(stale.is_empty(), "409 codes in the table that no handler returns: {stale:?}");
}

#[test]
fn the_agent_run_api_object_and_list_item_document_the_production_keys() {
    use kubeclaw_coordinator::admin::agent_run_api::{fresh_view, list_item};
    use kubeclaw_store::agent_run::{ApiRun, NewRun, RunStatus, StartedBy};
    let now = chrono::Utc::now();
    let new = NewRun {
        id: None,
        profile: "p".into(),
        mode: "background".into(),
        principal: uuid::Uuid::nil(),
        conversation_id: uuid::Uuid::nil(),
        channel_instance_id: "kubeclaw-api".into(),
        conversation_ref: String::new(),
        parent_turn_id: String::new(),
        parent_tool_use_id: String::new(),
        task_id: None,
        status: RunStatus::Pending,
        profile_snapshot: serde_json::json!({}),
        effective_tools: serde_json::json!([]),
        model: None,
        task_text: "t".into(),
        chain_depth: 0,
        attachments: vec![],
        started_by: StartedBy::Api,
        started_via: None,
        approval_reachable: true,
        run_depth: 0,
        parent_run_id: None,
        api_key: None,
    };
    let run = ApiRun::fresh(&new, uuid::Uuid::nil(), now, now);
    let keys = |v: serde_json::Value| -> Set<String> { v.as_object().unwrap().keys().cloned().collect() };
    let user = serde_json::Value::Null;
    let full = keys(fresh_view(&run, &user));
    let item = keys(list_item(&run, &user));
    assert!(full.len() >= 22 && item.len() >= 18 && full.contains("pending_approval_id"), "{full:?} {item:?}");

    let doc = read("../../docs/ADMIN-API.md");
    let at = doc.find("- **Object.** `{id, kind, user, profile, status").expect("the agent runs API Object bullet");
    let documented = brace_set(&doc[at..], "- **Object.** `");
    assert_eq!(documented, full, "ADMIN-API `/v1/agent-runs` Object vs the production fresh_view keys");

    // The list item is the object without the five keys the GET list section names; derive that omission from the doc too.
    let list = route_section(&doc, "GET", "/v1/agent-runs");
    let tail = list.split("An item is the run object without ").nth(1).expect("the list item sentence");
    let omitted: Set<String> = tail
        .split('.')
        .next()
        .unwrap()
        .split('`')
        .skip(1)
        .step_by(2)
        .map(String::from)
        .collect();
    assert_eq!(omitted.len(), 5, "{omitted:?}");
    let expected: Set<String> = full.difference(&omitted).cloned().collect();
    assert_eq!(item, expected, "list item keys vs the documented omission");
}

/// Every field the request bodies leave open (`kubeclaw_coordinator::admin::OPEN_BODY_FIELDS`, which the conventions test skips when it injects
/// unknown keys) is named in the "Open values" paragraph of the reference, and the paragraph names nothing else as open.
#[test]
fn the_open_body_fields_are_the_documented_open_values() {
    let doc = read("../../docs/ADMIN-API.md");
    let para = doc
        .lines()
        .find(|l| l.starts_with("**Open values.**"))
        .expect("the Open values paragraph");
    for f in kubeclaw_coordinator::admin::OPEN_BODY_FIELDS {
        assert!(
            para.contains(&format!("{f}`")),
            "`{f}` is open in the code but not named in the Open values paragraph"
        );
    }
    assert!(
        !para.contains("`limit` of a usage budget") && para.contains("`commands.<name>`"),
        "a sandbox's `commands` and a budget's `limit` are closed"
    );
}

/// The reference restates the twelve conventions (programme spec section 3) and the probes it does not promise (D-17).
#[test]
fn the_reference_restates_the_conventions_and_the_probes() {
    let doc = read("../../docs/ADMIN-API.md");
    let start = doc.find("### The twelve conventions").expect("the Conventions part has no numbered restatement");
    let block = &doc[start..];
    let end = block.find("\n### ").map_or(block.len(), |i| i + 1);
    let numbered: Vec<&str> = block[..end].lines().filter(|l| l.chars().next().is_some_and(|c| c.is_ascii_digit())).collect();
    assert_eq!(numbered.len(), 12, "{numbered:?}");
    for (i, l) in numbered.iter().enumerate() {
        assert!(l.starts_with(&format!("{}. **", i + 1)), "{l}");
    }
    assert!(doc.lines().any(|l| l == "## Probes and metrics"), "docs/ADMIN-API.md needs the section `## Probes and metrics`");
    for needle in ["`GET /readyz`", "`GET /metrics`", "KUBECLAW_METRICS_BIND", "not part of the `/v1` compatibility promise", "**30 seconds**", "**120 seconds**"] {
        assert!(doc.split_whitespace().collect::<Vec<_>>().join(" ").contains(needle), "the probes section lacks `{needle}`");
    }
}
