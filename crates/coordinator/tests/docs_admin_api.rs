//! `docs/ADMIN-API.md` must document every route the coordinator serves: the admin listener (port 9002; its routes are
//! read from `kubeclaw_coordinator::admin::route_table()`) and the blob listener's channel-token renewal (`blob.rs`,
//! port 9001, parsed from its `.route(` calls). `admin/approval_routes.rs` is parsed too but has no `.route(` calls.
//! A route added without a doc entry fails here.
//! Each route must appear in the doc as `METHOD /path` (axum `:param` syntax, as the router spells it).

use std::collections::BTreeSet;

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
        let args = &chunk[..end];
        let args = args.trim_start();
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
fn every_registered_route_is_documented_in_admin_api_md() {
    let doc = read("../../docs/ADMIN-API.md");
    // The admin listener's routes (mod.rs, approval_api.rs, activity_api.rs) now come from the access table.
    let mut routes: BTreeSet<(String, String)> = kubeclaw_coordinator::admin::route_table()
        .into_iter()
        .map(|s| (s.method.to_string(), s.path.to_string()))
        .collect();
    routes.extend(routes_in(&read("src/blob.rs")));
    routes.extend(routes_in(&read("src/admin/approval_routes.rs")));
    assert!(
        routes.len() >= 50,
        "route extraction looks broken: {routes:?}"
    );

    let missing: Vec<String> = routes
        .iter()
        .filter(|(m, p)| !doc.contains(&format!("{m} {p}")))
        .map(|(m, p)| format!("{m} {p}"))
        .collect();
    assert!(
        missing.is_empty(),
        "routes registered but absent from docs/ADMIN-API.md: {missing:#?}"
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
    ] {
        assert!(doc.contains(needle), "ADMIN-API.md must mention {needle:?}");
    }
}
