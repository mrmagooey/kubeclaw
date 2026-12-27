//! Source scan: the extend statement is one guarded `UPDATE` on the database clock, and the handler never reads the
//! process clock.

const STORE: &str = include_str!("../../store/src/task.rs");
const HANDLER: &str = include_str!("../src/gateway/task_state.rs");

/// The text of `fn <name>` up to the next top-level item.
fn function<'a>(src: &'a str, name: &str) -> &'a str {
    let start = src
        .find(&format!("pub async fn {name}("))
        .unwrap_or_else(|| panic!("fn {name} not found"));
    let rest = &src[start..];
    let end = rest.find("\n}\n").map_or(rest.len(), |i| i + 3);
    &rest[..end]
}

const REQUIRED: [&str; 5] = [
    "source = 'capability'",
    "status = 'running'",
    "deadline_at > now()",
    "deadline_at <= created_at",
    "now()",
];

fn violations(update: &str, handler: &str) -> Vec<String> {
    let mut v: Vec<String> = REQUIRED
        .iter()
        .filter(|s| !update.contains(**s))
        .map(|s| format!("missing {s}"))
        .collect();
    for (what, text) in [("store function", update), ("handler", handler)] {
        if text.contains("Utc::now") {
            v.push(format!("{what} reads the process clock"));
        }
    }
    v
}

/// The handler's own code, without its unit tests (which build fixtures with the process clock).
fn handler_code(src: &str) -> &str {
    src.split("#[cfg(test)]").next().unwrap()
}

#[test]
fn the_extend_statement_and_handler_hold_their_guards() {
    let update = function(STORE, "extend_deadline");
    let found = violations(update, handler_code(HANDLER));
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn the_scan_finds_the_strings_in_a_known_good_fixture_and_fails_a_doctored_one() {
    let good = "UPDATE task SET deadline_at = created_at + $2 WHERE id = $1 AND source = 'capability' AND status = 'running' \
                AND deadline_at > now() AND deadline_at <= created_at + $2";
    assert!(violations(good, "fn h() {}").is_empty());
    for doctored in [
        good.replace("source = 'capability' AND ", ""),
        good.replace("AND deadline_at > now()", ""),
        good.replace("AND deadline_at <= created_at + $2", ""),
        good.replace("status = 'running' ", ""),
    ] {
        assert!(!violations(&doctored, "fn h() {}").is_empty(), "{doctored}");
    }
    assert!(!violations(good, "let t = Utc::now();").is_empty());
    assert!(!violations(&format!("{good} Utc::now()"), "").is_empty());
}
