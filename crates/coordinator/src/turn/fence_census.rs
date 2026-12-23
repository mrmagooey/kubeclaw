//! Source census of the turn-attributed writers (docs/specs/2026-12-11-v2-coordinator-ha.md section 8 item 13, HA-D2): production code in
//! `crates/coordinator/src` must not call an unfenced turn writer, and every call of a guarded store writer must name the turn's fence.
//!
//! The scan lexes each production file (test modules cut by `crate::source_scan::non_test_code`, comments dropped by the lexer) and
//! finds calls: an identifier followed by `(`, not a `fn` definition. Two rules:
//! 1. A denylisted wrapper that writes without a fence is never called (`append_message(`, `append_message_from(`, `create_task(`,
//!    `usage::record(`).
//! 2. A call of a guarded store writer has an identifier containing `fence` among its own arguments (the brief's "next 600
//!    characters" cut a call with a large struct literal off from its trailing fence argument).
//!
//! Known heuristic: rule 2 checks that the word is present, not that the right fence is passed; review still reads each site. The usage
//! ledger (`usage::record_at`) is class X (W45) and has no fence parameter, so it is not in the guarded list. The allowed sites
//! below are class X (W47): an agent run started by an API key, or by a capability background start, has no owning turn.

use crate::source_scan::{lex_full, non_test_code, production_sources, Tok};

/// Unfenced wrappers: any call is an offence. `(path, name)`: with a path the call must be spelled `path::name(`.
const DENIED: &[(Option<&str>, &str)] = &[
    (None, "append_message"),
    (None, "append_message_from"),
    (None, "create_task"),
    (Some("usage"), "record"),
    // The fence-less test form of the approval row task: production spawns `spawn_row_task_for_turn`.
    (None, "spawn_row_task"),
];

/// Guarded store writers: a call must name a `fence` identifier in its arguments.
const GUARDED: &[(Option<&str>, &str)] = &[
    (None, "finish_assistant_rows"),
    (None, "set_delivered_summary"),
    (None, "insert_summary_if_newer"),
    (None, "insert_tool_result_unless_answered"),
    (None, "store_outbound_attachments"),
    (None, "create_task_for_turn"),
    (Some("agent_run"), "insert"),
    (None, "insert_in"),
    (None, "resolve_with_audit_by"),
    (None, "append_message_fenced"),
    (None, "cancel_pending_for_turn_fenced"),
];

/// Guarded calls that legitimately pass no fence: `(file, name)`, class X sites of the writer table.
const UNFENCED_OK: &[(&str, &str)] = &[
    // W47: an agent run started through the API has no owning turn.
    ("turn/agent/api.rs", "create_task_for_turn"),
    ("turn/agent/api.rs", "insert"),
    // W47: a capability background start has no owning turn, because its parent is a task reached through a Task token. The run
    // insert happens after the start transaction (which creates the child task) has committed; it is protected by the `StartGuard`
    // (a failed insert cancels the child task) and the pending sweep (a pending run of an ended task is finished), so it is a class X
    // writer like the API start.
    ("turn/agent/capability_bg.rs", "insert"),
];

/// One call that breaks a rule: where it is and which rule.
#[derive(Debug, PartialEq, Eq)]
struct Offender {
    file: String,
    line: usize,
    call: String,
    rule: &'static str,
}

/// The tokens inside the parentheses that open at `open` (the matching close included or the end of the file).
fn call_args(toks: &[crate::source_scan::Lexed], open: usize) -> &[crate::source_scan::Lexed] {
    let mut depth = 0i32;
    for (k, t) in toks.iter().enumerate().skip(open) {
        match &t.tok {
            Tok::Punct(p) if p == "(" => depth += 1,
            Tok::Punct(p) if p == ")" => {
                depth -= 1;
                if depth == 0 {
                    return &toks[open..=k];
                }
            }
            _ => {}
        }
    }
    &toks[open..]
}

fn scan(rel: &str, src: &str) -> (Vec<Offender>, Vec<(String, String)>) {
    let code = non_test_code(src);
    let toks = lex_full(&code, false);
    let mut offenders = Vec::new();
    let mut allowed = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        let Tok::Ident(name) = &t.tok else { continue };
        if toks.get(i + 1).map(|n| &n.tok) != Some(&Tok::Punct("(".into())) {
            continue;
        }
        if i > 0 && toks[i - 1].tok == Tok::Ident("fn".into()) {
            continue;
        }
        let path = (i >= 2 && toks[i - 1].tok == Tok::Punct("::".into())).then(|| {
            match &toks[i - 2].tok {
                Tok::Ident(p) => Some(p.as_str()),
                _ => None,
            }
        });
        let path = path.flatten();
        let matches =
            |&(want, n): &(Option<&str>, &str)| n == name && want.is_none_or(|w| path == Some(w));
        if DENIED.iter().any(matches) {
            offenders.push(Offender {
                file: rel.to_string(),
                line: t.line,
                call: name.clone(),
                rule: "unfenced wrapper called",
            });
        } else if GUARDED.iter().any(matches) {
            let names_fence = call_args(&toks, i + 1)
                .iter()
                .any(|n| matches!(&n.tok, Tok::Ident(id) if id.to_lowercase().contains("fence")));
            if names_fence {
                continue;
            }
            if UNFENCED_OK.iter().any(|(f, n)| *f == rel && n == name) {
                allowed.push((rel.to_string(), name.clone()));
            } else {
                offenders.push(Offender {
                    file: rel.to_string(),
                    line: t.line,
                    call: name.clone(),
                    rule: "guarded writer without a fence",
                });
            }
        }
    }
    (offenders, allowed)
}

fn scan_tree() -> (Vec<Offender>, Vec<(String, String)>) {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let (mut offenders, mut allowed) = (Vec::new(), Vec::new());
    for (rel, src) in production_sources(&root) {
        let (o, a) = scan(&rel, &src);
        offenders.extend(o);
        allowed.extend(a);
    }
    (offenders, allowed)
}

fn report(offenders: &[&Offender]) -> String {
    offenders
        .iter()
        .map(|o| format!("  {}:{} {}( {}", o.file, o.line, o.call, o.rule))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn no_production_code_calls_an_unfenced_turn_writer() {
    let (offenders, _) = scan_tree();
    let bad: Vec<&Offender> = offenders
        .iter()
        .filter(|o| o.rule == "unfenced wrapper called")
        .collect();
    assert!(
        bad.is_empty(),
        "unfenced turn writers are called (use the fenced form):\n{}",
        report(&bad)
    );
}

#[test]
fn every_guarded_store_call_names_a_fence() {
    let (offenders, allowed) = scan_tree();
    let bad: Vec<&Offender> = offenders
        .iter()
        .filter(|o| o.rule == "guarded writer without a fence")
        .collect();
    assert!(
        bad.is_empty(),
        "guarded store writers are called without a fence:\n{}",
        report(&bad)
    );
    for (file, name) in UNFENCED_OK {
        assert!(
            allowed.iter().any(|(f, n)| f == file && n == name),
            "the class X allowance for {file}::{name} matched nothing; remove it"
        );
    }
}

#[test]
fn the_scan_flags_what_it_claims_to_and_ignores_comments_tests_and_definitions() {
    let src = r#"
        // append_message( in a comment
        fn append_message(x: u8) {}
        fn f() {
            let a = append_message(1);
            usage::record(2);
            other::record(3);
            create_task_for_turn(&p, &n, None);
            create_task_for_turn(&p, &n, fence.as_ref());
            agent_run::insert(&p, &r, o, l, None);
            let s = "append_message(";
        }
        #[cfg(test)]
        mod tests {
            fn t() { append_message(9); }
        }
    "#;
    let (offenders, allowed) = scan("x.rs", src);
    let got: Vec<(usize, &str)> = offenders
        .iter()
        .map(|o| (o.line, o.call.as_str()))
        .collect();
    assert_eq!(
        got,
        vec![
            (5, "append_message"),
            (6, "record"),
            (8, "create_task_for_turn"),
            (10, "insert")
        ]
    );
    assert!(allowed.is_empty());
}
