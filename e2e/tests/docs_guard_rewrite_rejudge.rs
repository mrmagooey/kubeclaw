//! Docs gate for the judgement of a rewritten tool call by the other guards
//! (docs/specs/2026-12-27-v2-guard-rewrite-rejudge.md, GR1 to GR20, mainly GR16 to GR18): the author guide's sentences in 5n-1,
//! 5n-3 and 5n-4 and the two known gaps rows, INSTALL's sentence, the audit reason prefix compared with the store source,
//! PROJECT-STATE (status row, "Current numbers", risk 598), the changelog, the doc test list and the gate list, and the words
//! the public docs avoid. No cluster: string presence in the shipped docs, whitespace-normalised.
mod support_docs;
use support_docs::{
    assert_changelog_mentions, assert_mentions, assert_table_row, highest_risk, normalise,
    read_norm, read_raw,
};

const GUIDE: &str = "docs/capability-author-guide.md";
const INSTALL: &str = "docs/INSTALL.md";
const STATE: &str = "docs/PROJECT-STATE.md";
const SOURCE: &str = "crates/store/src/audit.rs";

const SEVERAL: &str = "When exactly one guard rewrites, the other guards that ran are called once more with the rewritten arguments (the rewriting guard is not asked again). A deny or a closed failure on that pass refuses the call, a second rewrite refuses it as `tool call refused: guards disagree`, and an `ask` holds it for approval together with any first-pass ask. There is no third pass.";
const OPEN: &str = "A peer guard with `on_error: \"open\"` that fails or times out on that pass contributes nothing and writes no row, as on the first pass.";
const AUDIT: &str = "A rewritten call also writes `call_rewritten_digest;args_sha256=<first 16 hex of the SHA-256 of the rewritten arguments in compact JSON with sorted keys, the canonical form the approval prompt hashes, with bidi and invisible characters escaped as lowercase \\uXXXX>` (verdict `allow`) right after its `call_rewritten` row, so an audit reader can tie the call to the arguments it ran with. The arguments themselves are never written. An audit query that matches `call_rewritten%` now sees two rows per rewritten call; match the exact string `call_rewritten` for one.";
const ECHO: &str = "`guard-call-evade` (rewrite once, replacing each occurrence with `guard-call-evaded`), `guard-call-tag` (append ` [tagged]` to each string containing it; the trigger survives, so a guard that rewrites the already-rewritten call on the second pass gets the call refused with `tool call refused: guards disagree`),";
const ECHO_PEER: &str = "An echo endpoint registered with `?peer=1` is a peer guard: it never rewrites or asks, denies `guard-call-evaded` and passes everything else. In peer mode the endpoint verifies identity tokens against the audience `<capability_name>_peer`, so register it under the name `<name>_peer` (for `echo`, `echo_peer`); a token minted for the plain name is not accepted there, and a peer token is not accepted without `?peer=1`.";
const NOTE: &str = "The `arguments were modified by guard <cap>` note is also applied after the result guards, so a `replace` or a withhold from any guard, the rewriter included, does not remove it.";
const ASK: &str = "When another guard asks on the rewritten arguments, the prompt shows the final (rewritten) arguments and the approval is bound to them; a guard that asks on both passes is one entry with one `call_asked` row, carrying its second-pass reason.";
const LIMIT: &str = "A rewriting guard is not asked about its own output, so a guard that rewrites must validate what it produces.";
const MCP: &str = "A rewritten `/mcp` call is judged once more by the other guards on the rewritten arguments in the same way (the rewriting guard and the calling capability's own guard are left out, the request deadline is held open for both passes, and an ask is refused as above).";
const ONE_FIRST: &str = "For `on_tool_call`, a call that one guard rewrites is judged once more by the other guards (5n-3).";
const DIGEST_FIRST: &str = "A rewritten tool call also writes a `call_rewritten_digest;args_sha256=<16 hex>` row right after its `call_rewritten` row (5n-3).";
const GAP_ONE: &str = "| A guard's own rewrite is not shown to that guard | The other guards judge a rewrite once; the rewriting guard is not asked about its own output, so a guard that rewrites must validate its own output; risk 598 |";
const GAP_TWO: &str = "| The rewritten arguments are judged once, by the peers that ran on the first pass | A guard that was not called on the first pass (not authorized, out of scope) is not called on the second; bind guards to every principal or use `scope: \"all\"` |";
const INSTALL_SENTENCE: &str = "When one guard rewrites a call's arguments, the other guards are called once more with the rewritten arguments and may deny it, and the rewritten call's audit has an extra row, `call_rewritten_digest;args_sha256=...`.";
const INSTALL_UPGRADE: &str = "Upgrade note: an audit query that matches `call_rewritten%` now sees two rows per rewritten call; match the exact string `call_rewritten` for one.";
const SECURITY: &str = "A tool call's rewritten arguments are now judged by the other argument guards, and the `arguments were modified by guard <cap>` note survives a result guard's `replace`: before, a guard that rewrote could neutralise a peer's argument check, and could erase the note (PROJECT-STATE risk 598).";
const CHANGED: &str = "Operator change (behaviour): when one `on_tool_call` guard rewrites a call, the other guards that judged it are called once more with the rewritten arguments (up to the largest guard budget more, on rewritten calls only), and a deny, a closed failure or a second rewrite on that pass refuses the call. A rewritten call also writes a second audit row on the rewriter's resource, reason `call_rewritten_digest;args_sha256=<16 hex>`, after its `call_rewritten` row. Audit consumers that match `LIKE 'call_rewritten%'` now see two rows per rewritten call; match the exact string `call_rewritten` to keep one. There is no switch to turn the second pass off.";
const ROW_TITLE: &str =
    "| **A guard's rewritten arguments are judged by the other guards (guard rewrites)** |";

/// The words are built from parts so that this file does not hold them as one literal.
fn joined(parts: &[&str]) -> String {
    parts.concat()
}

/// The text after `start` up to the next occurrence of `end` (or the end of the document).
fn between<'a>(doc: &'a str, start: &str, end: &str) -> &'a str {
    let from = doc.find(start).unwrap_or_else(|| panic!("no {start:?}"));
    let rest = &doc[from + start.len()..];
    let to = rest.find(end).unwrap_or(rest.len());
    &rest[..to]
}

fn risk_line(raw: &str, n: u32) -> String {
    let prefix = format!("{n}. **");
    raw.lines()
        .find(|l| l.starts_with(&prefix))
        .unwrap_or_else(|| panic!("no risk {n}"))
        .to_string()
}

/// The audit reason prefix as the store source spells it.
fn source_prefix() -> String {
    let src = read_raw(SOURCE);
    let at = src
        .find("pub const GUARD_DIGEST_REASON_PREFIX")
        .expect("GUARD_DIGEST_REASON_PREFIX");
    let rest = &src[at..];
    let open = rest.find('"').expect("prefix start") + 1;
    let close = rest[open..].find('"').expect("prefix end");
    rest[open..open + close].to_string()
}

fn changelog_unreleased(log: &str) -> &str {
    let from = log.find("## [Unreleased]").expect("Unreleased");
    let rest = &log[from + 5..];
    let to = rest.find("\n## [").unwrap_or(rest.len());
    &log[from..from + 5 + to]
}

/// The status row, the bullet and risk 598 of PROJECT-STATE, as written.
fn state_texts(state: &str) -> (String, String, String) {
    let row = state
        .lines()
        .find(|l| l.starts_with(ROW_TITLE))
        .expect("status row")
        .to_string();
    let bullet = state
        .lines()
        .find(|l| l.starts_with("- **Guard rewrites ("))
        .expect("Current numbers bullet")
        .to_string();
    (row, bullet, risk_line(state, 598))
}

#[test]
fn the_author_guide_documents_the_second_pass() {
    let guide = read_norm(GUIDE);
    assert_mentions(
        GUIDE,
        &guide,
        &[
            SEVERAL,
            OPEN,
            AUDIT,
            NOTE,
            ASK,
            LIMIT,
            MCP,
            ONE_FIRST,
            DIGEST_FIRST,
            ECHO,
            ECHO_PEER,
        ],
    );
    // the 5n-3 sentences sit in 5n-3 and the 5n-4 one in 5n-4
    let raw = read_raw(GUIDE);
    let s3 = normalise(between(
        &raw,
        "## 5n-3. Argument guard",
        "\n## 5n-4. Mandatory scope",
    ));
    assert_mentions("5n-3", &s3, &[SEVERAL, OPEN, AUDIT, NOTE, ASK, LIMIT]);
    let s4 = normalise(between(&raw, "## 5n-4. Mandatory scope", "\n## 5o"));
    assert_mentions("5n-4", &s4, &[MCP]);
    let s1 = normalise(between(
        &raw,
        "## 5n-1. Guard hooks",
        "\n## 5n-2. Reply hooks",
    ));
    assert_mentions("5n-1", &s1, &[ONE_FIRST, DIGEST_FIRST]);
}

#[test]
fn the_known_gaps_table_has_the_two_rows() {
    let raw = read_raw(GUIDE);
    let table = between(&raw, "### Known gaps and their levers", "\n### Recipes");
    for row in [GAP_ONE, GAP_TWO] {
        assert!(
            table.lines().any(|l| normalise(l) == normalise(row)),
            "known gaps lacks {row:?}"
        );
        assert_table_row(GUIDE, &raw, &row[..row.find(" | ").unwrap()]);
    }
}

#[test]
fn install_has_the_sentence_and_the_upgrade_note() {
    let install = read_norm(INSTALL);
    assert_mentions(INSTALL, &install, &[INSTALL_SENTENCE, INSTALL_UPGRADE]);
    let raw = read_raw(INSTALL);
    let bullet = normalise(between(&raw, "- **Argument guard.**", "\n- **"));
    assert_mentions("argument guard bullet", &bullet, &[INSTALL_SENTENCE]);
}

#[test]
fn the_audit_reason_prefix_is_the_one_the_store_writes() {
    let prefix = source_prefix();
    assert_eq!(prefix, "call_rewritten_digest;args_sha256=");
    for doc in [GUIDE, INSTALL, "CHANGELOG.md", STATE] {
        assert!(
            read_norm(doc).contains(&prefix),
            "{doc} lacks the audit reason prefix {prefix:?}"
        );
    }
}

#[test]
fn project_state_has_the_row_the_bullet_and_risk_598() {
    let raw = read_raw(STATE);
    let (row, bullet, risk) = state_texts(&raw);
    assert_table_row(STATE, &raw, ROW_TITLE);
    for needle in [
        "docs/specs/2026-12-27-v2-guard-rewrite-rejudge.md",
        "guards disagree",
        "`call_rewritten_digest;args_sha256=<16 hex>`",
        "Risk 598",
    ] {
        assert!(
            normalise(&row).contains(&normalise(needle)),
            "the status row lacks {needle:?}"
        );
    }
    for needle in [
        "docs/specs/2026-12-27-v2-guard-rewrite-rejudge.md",
        "no migration; no new environment variable; no manifest member",
        "one new audit reason string",
        "one new store function",
        "highest accepted risk 598 (next is 599)",
    ] {
        assert!(
            normalise(&bullet).contains(&normalise(needle)),
            "the bullet lacks {needle:?}"
        );
    }
    for needle in [
        "(guard rewrites)",
        "`call_rewritten_digest`",
        "not judged by itself",
        "unkeyed SHA-256",
        "`on_error: open`",
        "writes no row, the same as on the first pass",
    ] {
        assert!(
            normalise(&risk).contains(&normalise(needle)),
            "risk 598 lacks {needle:?}: {risk}"
        );
    }
    assert!(
        highest_risk(&raw) >= 598,
        "the highest accepted risk is at least 598"
    );
    assert!(
        !risk_line(&raw, 400).contains("598"),
        "risk 400 is not edited"
    );
}

#[test]
fn the_changelog_doc_tests_and_gate_list_the_work() {
    assert_changelog_mentions(&["call_rewritten_digest", "LIKE 'call_rewritten%'"]);
    let log = read_raw("CHANGELOG.md");
    let unreleased = changelog_unreleased(&log);
    let changed = between(unreleased, "\n### Changed\n", "\n### ");
    assert!(
        normalise(changed).contains(&normalise(CHANGED)),
        "the behaviour entry is under Changed"
    );
    let security = between(unreleased, "\n### Security\n", "\n### ");
    assert!(
        normalise(security).contains(&normalise(SECURITY)),
        "the security entry is under Security"
    );
    let doc_tests = read_norm("docs/DOC-TESTS.md");
    assert_mentions(
        "docs/DOC-TESTS.md",
        &doc_tests,
        &["`docs_guard_rewrite_rejudge.rs`", "risk 598"],
    );
    let gate = read_raw("e2e/gate/no-cluster.txt");
    assert!(
        gate.lines()
            .any(|l| l.trim() == "docs_guard_rewrite_rejudge"),
        "docs_guard_rewrite_rejudge is a no-cluster file"
    );
    let durations = read_raw("e2e/gate/baseline-durations.txt");
    assert!(
        durations
            .lines()
            .any(|l| l.starts_with("0.00 docs_guard_rewrite_rejudge ")),
        "the baseline durations list the file"
    );
}

/// Every piece of text this change added to the shipped docs.
fn new_text() -> Vec<(&'static str, String)> {
    let state = read_raw(STATE);
    let (row, bullet, risk) = state_texts(&state);
    let mut v: Vec<(&'static str, String)> = vec![
        ("several", SEVERAL.to_string()),
        ("open", OPEN.to_string()),
        ("audit", AUDIT.to_string()),
        ("echo", format!("{ECHO} {ECHO_PEER}")),
        ("note", NOTE.to_string()),
        ("ask", ASK.to_string()),
        ("limit", LIMIT.to_string()),
        ("mcp", MCP.to_string()),
        ("5n-1 first", ONE_FIRST.to_string()),
        ("5n-1 audit", DIGEST_FIRST.to_string()),
        ("gap one", GAP_ONE.to_string()),
        ("gap two", GAP_TWO.to_string()),
        ("install", format!("{INSTALL_SENTENCE} {INSTALL_UPGRADE}")),
        ("security", SECURITY.to_string()),
        ("changed", CHANGED.to_string()),
        ("status row", row),
        ("bullet", bullet),
        ("risk 598", risk),
    ];
    let doc_tests = read_raw("docs/DOC-TESTS.md");
    let line = doc_tests
        .lines()
        .find(|l| {
            l.trim_start()
                .starts_with("`docs_guard_rewrite_rejudge.rs`")
        })
        .expect("DOC-TESTS paragraph")
        .to_string();
    v.push(("doc tests", line));
    v
}

#[test]
fn the_new_text_avoids_the_words_identifiers_and_paths_public_docs_avoid() {
    let banned_phrases = [joined(&["por", "ter"]), joined(&["third", " ", "party"])];
    let banned_words = [
        joined(&["pro", "gramme"]),
        joined(&["cy", "cle"]),
        joined(&["cy", "cles"]),
        joined(&["ro", "und"]),
        joined(&["ro", "unds"]),
        joined(&["wa", "ve"]),
        joined(&["wa", "ves"]),
    ];
    let paths = [joined(&["/ho", "me/"]), joined(&[".super", "powers"])];
    let branch = joined(&["fix/", "guard"]);
    for (name, text) in new_text() {
        let lower = text.to_lowercase().replace('-', " ");
        for phrase in &banned_phrases {
            assert!(
                !lower.contains(phrase.as_str()),
                "{name} must not contain {phrase:?}"
            );
        }
        for p in &paths {
            assert!(
                !text.contains(p.as_str()),
                "{name} must not contain a local path: {p:?}"
            );
        }
        assert!(!text.contains(&branch), "{name} names a branch");
        for token in text
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .filter(|t| !t.is_empty())
        {
            let t = token.to_lowercase();
            assert!(
                !banned_words.contains(&t),
                "{name} must not contain the word {t:?}"
            );
            let b: Vec<char> = token.chars().collect();
            // A letter-digit identifier of a review, finding or task (one capital letter and one or two digits).
            assert!(
                !((b.len() == 2 || b.len() == 3)
                    && b[0].is_ascii_uppercase()
                    && b[1..].iter().all(char::is_ascii_digit)),
                "{name} must not contain the identifier {token:?}"
            );
            // A commit id: seven or more hex digits that include a digit and a letter.
            assert!(
                !(token.len() >= 7
                    && token
                        .chars()
                        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
                    && token.chars().any(|c| c.is_ascii_digit())
                    && token.chars().any(|c| c.is_ascii_alphabetic())),
                "{name} must not contain a commit id: {token:?}"
            );
        }
    }
}

#[test]
fn no_shipped_doc_carries_a_requirement_id() {
    for doc in [GUIDE, INSTALL, STATE, "CHANGELOG.md", "docs/DOC-TESTS.md"] {
        let raw = read_raw(doc);
        for t in raw.split(|c: char| !c.is_ascii_alphanumeric()) {
            let digits = t.strip_prefix("GR");
            assert!(
                !digits.is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())),
                "{doc} carries the requirement id {t:?}"
            );
        }
    }
}
