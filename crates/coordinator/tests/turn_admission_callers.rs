//! HA R7 Task 1 (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D9, section 8 item 10): the callers of `TurnControl`'s admission and cancel
//! calls are exactly the ones the spec's admission table lists. A new caller fails this test until it is classified in the table (and
//! here), the shape of `turn_fencing_writers.rs`. Production code only: everything from the file's inline `#[cfg(test)] mod` on is
//! ignored, comments and string literals are blanked first, and `control.rs` (the definitions) is skipped.
use std::path::{Path, PathBuf};

/// `(file under src/, method, call count, the HA-D9 table row that owns it)`.
const CALLERS: &[(&str, &str, usize, &str)] = &[
    (
        "admin/turn_routes.rs",
        "cancel_turn",
        1,
        "Admin cancel (row flag, HA-D10)",
    ),
    (
        "turn/cancel_poll.rs",
        "cancel_turn",
        1,
        "Owner cancel poll (HA-D10, R6)",
    ),
    (
        "turn/db_slots.rs",
        "cancel_turn",
        1,
        "Post-registration flag gate (HA-D10, R7)",
    ),
    (
        "channel/admit.rs",
        "enter",
        1,
        "Inbound message (single mode; active mode admits through the database)",
    ),
    (
        "channel/mod.rs",
        "cancel_for_owner",
        1,
        "Queued message cancelled (/stop)",
    ),
    ("channel/delete.rs", "cancel_key", 1, "Conversation delete"),
    (
        "channel/delete.rs",
        "try_start",
        1,
        "Retention and conversation delete (maintenance)",
    ),
    (
        "principal_erase.rs",
        "cancel_principal",
        1,
        "Principal erase (flag writer)",
    ),
    (
        "retention.rs",
        "try_start",
        1,
        "Retention conversation step (maintenance)",
    ),
    ("schedule/mod.rs", "try_start", 1, "Scheduled fire"),
    (
        "task/delivery.rs",
        "try_start",
        2,
        "Task and task-group result delivery",
    ),
    (
        "turn/recovery.rs",
        "enter_recovered",
        1,
        "Recovered queued inbound",
    ),
    (
        "turn/recovery.rs",
        "try_start",
        1,
        "Orphan tool_use heal (maintenance)",
    ),
];

const METHODS: &[&str] = &[
    "enter",
    "enter_recovered",
    "try_start",
    "key_busy",
    "cancel_for_owner",
    "cancel_key",
    "cancel_principal",
    "cancel_turn",
];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            rust_files(&p, out);
        } else if p.extension().is_some_and(|e| e == "rs") {
            out.push(p);
        }
    }
}

/// The length of the char literal at the start of `b` (`'x'`, `'\x'`, `'\u{..}'`, `'"'`), or `None` when it is a lifetime or a label
/// (`'a`, `'static`, `'outer:`), which has no closing quote right after one character.
fn char_literal_len(b: &[char]) -> Option<usize> {
    if b.first() != Some(&'\'') {
        return None;
    }
    if b.get(1) == Some(&'\\') {
        let close = b.iter().skip(3).position(|&c| c == '\'')?;
        // An escape is short (`'\n'`, `'\x7f'`, `'\u{10ffff}'`); a longer gap is no char literal.
        return (close + 4 <= 12).then_some(close + 4);
    }
    (b.get(2) == Some(&'\'') && b.get(1) != Some(&'\'')).then_some(3)
}

/// `src` with comments and string or char literals blanked (newlines kept).
fn strip(src: &str) -> String {
    let b: Vec<char> = src.chars().collect();
    let mut out = String::with_capacity(src.len());
    let blank = |c: char| if c == '\n' { '\n' } else { ' ' };
    let mut i = 0;
    while i < b.len() {
        let (c, next) = (b[i], b.get(i + 1).copied());
        if c == '/' && next == Some('/') {
            while i < b.len() && b[i] != '\n' {
                out.push(' ');
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            let mut depth = 0;
            while i < b.len() {
                if b[i] == '/' && b.get(i + 1) == Some(&'*') {
                    depth += 1;
                    out.push_str("  ");
                    i += 2;
                } else if b[i] == '*' && b.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    out.push_str("  ");
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    out.push(blank(b[i]));
                    i += 1;
                }
            }
        } else if let Some(len) = char_literal_len(&b[i..]) {
            for &ch in &b[i..i + len] {
                out.push(blank(ch));
            }
            i += len;
        } else if c == '"' {
            out.push(' ');
            i += 1;
            while i < b.len() && b[i] != '"' {
                if b[i] == '\\' {
                    out.push(' ');
                    i += 1;
                }
                if i < b.len() {
                    out.push(blank(b[i]));
                    i += 1;
                }
            }
            out.push(' ');
            i += 1;
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

/// Where the file's inline `#[cfg(test)] mod name { .. }` starts (the end of the file when it has none); a `#[cfg(test)]` on a
/// declaration or an item is production-side and does not count.
fn inline_test_module(src: &str) -> usize {
    let mut from = 0;
    while let Some(at) = src[from..].find("#[cfg(test)]") {
        let start = from + at;
        let rest = src[start + "#[cfg(test)]".len()..].trim_start();
        if let Some(r) = rest.strip_prefix("mod ") {
            let name_end = r
                .find(|c: char| !(c.is_alphanumeric() || c == '_'))
                .unwrap_or(0);
            if r[name_end..].trim_start().starts_with('{') {
                return start;
            }
        }
        from = start + 1;
    }
    src.len()
}

/// Every method-call site `.name(` with at least one argument, counted per `(file, name)`.
fn calls() -> Vec<(String, String, usize)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    let mut found: std::collections::BTreeMap<(String, String), usize> = Default::default();
    for f in files {
        let rel = f
            .strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        if rel == "turn/control.rs" {
            continue;
        }
        let src = std::fs::read_to_string(&f).unwrap();
        let prod = &src[..inline_test_module(&src)];
        let text = strip(prod);
        for m in METHODS {
            let needle = format!(".{m}(");
            let mut from = 0;
            while let Some(at) = text[from..].find(&needle) {
                let after = &text[from + at + needle.len()..];
                // A zero-argument `.enter()` is the rendezvous test double, not `TurnControl::enter(key, admission)`.
                if !after.trim_start().starts_with(')') {
                    *found.entry((rel.clone(), m.to_string())).or_default() += 1;
                }
                from += at + needle.len();
            }
        }
    }
    found.into_iter().map(|((f, m), n)| (f, m, n)).collect()
}

#[test]
fn admission_callers_are_the_ones_the_spec_table_lists() {
    let found = calls();
    let want: Vec<(String, String, usize)> = {
        let mut v: Vec<_> = CALLERS
            .iter()
            .map(|(f, m, n, _)| (f.to_string(), m.to_string(), *n))
            .collect();
        v.sort();
        v
    };
    assert_eq!(
        found, want,
        "a TurnControl admission or cancel call changed: classify it in the HA-D9 table of docs/specs/2026-12-11-v2-coordinator-ha.md \
         and in CALLERS here"
    );
}

#[test]
fn the_scan_sees_a_call_in_production_code_and_ignores_comments_strings_and_test_modules() {
    let text = strip("fn a() { c.enter(k, a); // c.try_start(x)\n let _ = \"c.enter(k, a)\"; }");
    assert_eq!(text.matches(".enter(").count(), 1);
    assert_eq!(text.matches(".try_start(").count(), 0);
}

#[test]
fn strip_skips_char_literals_and_keeps_lifetimes() {
    // A quote char literal must not open a string that swallows the call after it.
    let text =
        strip("fn a() { let q = '\"'; c.enter(k, a); let e = '\\''; let s = \"c.try_start(x)\"; }");
    assert_eq!(text.matches(".enter(").count(), 1, "{text}");
    assert_eq!(text.matches(".try_start(").count(), 0, "{text}");
    // Plain, escaped and unicode char literals are blanked; a lifetime and a label are kept.
    let text = strip("fn f<'a>(x: &'a str) { let c = 'x'; let n = '\\n'; let u = '\\u{1f600}'; 'outer: loop { c.enter(k, a); } }");
    assert_eq!(text.matches(".enter(").count(), 1, "{text}");
    assert!(
        text.contains("<'a>") && text.contains("&'a str") && text.contains("'outer:"),
        "{text}"
    );
    assert!(!text.contains("'x'") && !text.contains("1f600"), "{text}");
}
