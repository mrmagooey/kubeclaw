//! Docs gate for the tool result filtered flag (docs/specs/2026-12-30-v2-tool-result-filtered-flag.md): the author guide's
//! `What you receive` sentence and payload literal, the nested `Filtered results` paragraph and the `_meta` key compared with the
//! gateway source, the forwarding sentence, the 5e-1 paragraph, the C17 sample, the `filtered` member of the
//! `hook-on-tool-result-args` schema read from the JSON, the server guide row, the INSTALL and ADMIN-API sentences,
//! PROJECT-STATE (status row, "Current numbers", risk 617), the changelog, the doc test list, the gate lists and the words the
//! public docs avoid. No cluster: string presence in the shipped docs, whitespace-normalised.
mod support_docs;
use support_docs::{
    assert_absent, assert_mentions, assert_table_row, highest_risk, normalise, read_norm, read_raw,
    repo_root, risk_exists,
};

const GUIDE: &str = "docs/capability-author-guide.md";
const SERVER_GUIDE: &str = "docs/capability-server-guide.md";
const INSTALL: &str = "docs/INSTALL.md";
const ADMIN: &str = "docs/ADMIN-API.md";
const STATE: &str = "docs/PROJECT-STATE.md";
const SCHEMA: &str = "crates/proto/schemas/hook-on-tool-result-args.schema.json";
const NESTED: &str = "crates/coordinator/src/gateway/nested_rules.rs";
const ROW_TITLE: &str = "| **Tool result filtered flag** |";
const BULLET: &str = "- **Tool result filtered flag (";
const RISK_617_HEADING: &str = "617. **A guard parser of the previous schema refuses every result, and the flag is a status, not a guarantee (tool result filtered flag).**";

const SENTENCE: &str = r##"`filtered` is always present: `true` when the operator's output rules ([5e-1](#5e-1-output-rules-your-result-may-be-filtered)) redacted or withheld any part of the result you are shown, a scan that failed or ran out of budget included, and `false` otherwise; it never says which rule. On a nested result it reflects only the rules flagged `apply_to_nested`; on a background task's result it is what the rules did when the result (or, for a task its capability cancelled, the reason) was stored. Your own replacement never sets it."##;
const LITERAL: &str = r##""is_error": <bool>, "filtered": <bool>,"##;
const FILTERED_RESULTS: &str = r##"**Filtered results.** When the operator's output rules ([5e-1](#5e-1-output-rules-your-result-may-be-filtered), only rules flagged `apply_to_nested`) redacted or withheld any part of the result you receive, the result carries `"_meta": {"kubeclaw/filtered": true}`; otherwise it has no `_meta` (the callee's own `_meta` is never relayed). The flag describes the text you get: over a guard's replacement it reflects the rules' pass over that replacement, a result the rules withheld keeps it whatever the guards answered, and a guard's own withheld text (`tool result withheld by <guard>`) does not carry it. It never names a rule, and the model never sees it. The coordinator ignores the key in a result you return yourself."##;
const FORWARDING: &str = r##"A caller must therefore expect redacted or withheld text from a callee; `_meta["kubeclaw/filtered"]` tells it that a rule changed the result (section 5a, "Filtered results"), never which rule."##;
const OLD_FORWARDING: &str = "it cannot tell which rule fired";
const RULES_PARAGRAPH: &str = r##"You are told whether a rule acted, never which one: an `on_tool_result` guard receives `filtered` ([5n-1](#5n-1-guard-hooks-vetoing-a-message-and-filtering-tool-results)), and a capability calling another through `/mcp` gets `_meta["kubeclaw/filtered"]` on a result the rules changed ([5a](#5a-calling-other-capabilities-through-mcp)). No flag reaches the model."##;
const C17_SAMPLE: &str = "\"raw_tool\":...,\"filtered\":false,\"content\":[...]";
const SERVER_ROW: &str = r##"`{"tool","source","is_error","turn_kind","filtered"}`"##;
const INSTALL_SENTENCE: &str = r##"Capabilities see one bit and no more: the `kubeclaw.on_tool_result` arguments carry `filtered` (whether a rule redacted or withheld any part of the result the guard is shown), and a nested `/mcp` result the rules changed carries `_meta["kubeclaw/filtered"]: true`; neither names a rule, and no flag reaches the model."##;
const ADMIN_SENTENCE: &str = r##"Capabilities see a boolean only: `filtered` in the `kubeclaw.on_tool_result` arguments and `_meta["kubeclaw/filtered"]` on a nested `/mcp` result the rules changed (capability author guide 5n-1 and 5a). For a task its capability cancelled, `result_filtered` is what the rules did to the cancel reason."##;
const CHANGELOG_CHANGED: [&str; 3] = [
    "- Capability hooks: `kubeclaw.on_tool_result` arguments carry a required boolean `filtered`: `true` when the tool output rules redacted or withheld any part of the result the guard is shown, `false` otherwise; it never names a rule. A guard whose parser refuses unknown members must take the new schema.",
    "- Conformance (capability): the C17 `on_tool_result` sample carries `\"filtered\": false`.",
    "- Admin API: `result_filtered` of a task its capability cancelled is what the output rules did to the cancel reason (it read `none` before).",
];
const CHANGELOG_ADDED: [&str; 2] = [
    "- Gateway: a nested `/mcp tools/call` result whose text the output rules redacted or withheld carries `_meta[\"kubeclaw/filtered\"]: true` (absent otherwise); it never names a rule.",
    "- SDK (`kubeclaw-capability-sdk`): `OnToolResultArgs::filtered`.",
];

/// The words are built from parts so that this file does not hold them as one literal.
fn joined(parts: &[&str]) -> String {
    parts.concat()
}

fn line_starting<'a>(raw: &'a str, prefix: &str) -> &'a str {
    raw.lines()
        .find(|l| l.starts_with(prefix))
        .unwrap_or_else(|| panic!("no line starting {prefix:?}"))
}

/// The text of one `### <name>` list of `## [Unreleased]`, whitespace-normalised per line.
fn changelog_list(log: &str, name: &str) -> Vec<String> {
    let from = log.find("## [Unreleased]").expect("Unreleased");
    let rest = &log[from + 5..];
    let to = rest.find("\n## [").unwrap_or(rest.len());
    let unreleased = &rest[..to];
    let head = format!("\n### {name}\n");
    let at = unreleased.find(&head).expect("list heading");
    let tail = &unreleased[at + 1..];
    let end = tail[4..].find("\n### ").map_or(tail.len(), |e| e + 4);
    tail[..end].lines().map(normalise).collect()
}

fn id_token(token: &str) -> bool {
    token
        .strip_prefix(joined(&["F", "F"]).as_str())
        .is_some_and(|d| !d.is_empty() && d.len() <= 2 && d.bytes().all(|b| b.is_ascii_digit()))
}

#[test]
fn the_flag_is_documented_and_matches_the_schema() {
    let guide = read_raw(GUIDE);
    let norm = normalise(&guide);
    let from = norm
        .find("**What you receive.** `on_tool_result` arguments")
        .expect("What you receive");
    let section = &norm[from..];
    let section = &section[..section.find("**Several guards.**").expect("Several guards")];
    assert_mentions("What you receive", section, &[SENTENCE, LITERAL]);

    assert_table_row(GUIDE, &guide, "| C17 |");
    let c17 = normalise(line_starting(&guide, "| C17 |"));
    assert_mentions("C17 row", &c17, &[C17_SAMPLE]);

    let server = read_raw(SERVER_GUIDE);
    assert_table_row(SERVER_GUIDE, &server, "| `kubeclaw.on_tool_result` |");
    let row = normalise(line_starting(&server, "| `kubeclaw.on_tool_result` |"));
    assert_mentions("server guide row", &row, &[SERVER_ROW]);

    // The schema, read as JSON: a required boolean that never names a rule.
    let schema: serde_json::Value =
        serde_json::from_str(&read_raw(SCHEMA)).expect("schema is JSON");
    assert_eq!(schema["properties"]["filtered"]["type"], "boolean");
    let required: Vec<&str> = schema["required"]
        .as_array()
        .expect("required")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(required.contains(&"filtered"), "{required:?}");
    let description = normalise(schema["description"].as_str().expect("description"));
    assert!(
        description.contains("it never names a rule"),
        "{description}"
    );
}

#[test]
fn the_nested_meta_key_is_documented_and_matches_the_source() {
    let guide = read_norm(GUIDE);
    assert_mentions(
        GUIDE,
        &guide,
        &[FILTERED_RESULTS, FORWARDING, RULES_PARAGRAPH],
    );
    assert_absent(GUIDE, &guide, &[OLD_FORWARDING]);
    let source = read_raw(NESTED);
    assert!(
        source.contains("FILTERED_META_KEY: &str = \"kubeclaw/filtered\""),
        "the key constant"
    );
}

#[test]
fn install_admin_api_state_and_changelog() {
    assert_mentions(INSTALL, &read_norm(INSTALL), &[INSTALL_SENTENCE]);
    assert_mentions(ADMIN, &read_norm(ADMIN), &[ADMIN_SENTENCE]);

    let raw = read_raw(STATE);
    let row = normalise(line_starting(&raw, ROW_TITLE));
    assert_mentions(
        "status row",
        &row,
        &[
            "`docs/specs/2026-12-30-v2-tool-result-filtered-flag.md`",
            "`_meta[\"kubeclaw/filtered\"]: true`",
            "`crates/coordinator/src/gateway/nested_rules.rs`",
            "`e2e/tests/docs_tool_result_filtered_flag.rs`",
            "Unit and integration binaries pass; the cluster case is compile-checked.",
        ],
    );
    let bullet = normalise(line_starting(&raw, BULLET));
    assert_mentions(
        "bullet",
        &bullet,
        &[
            "no migration; no new environment variable, metric, RBAC rule, network rule, chart value, route or error code; one required hook argument member (`filtered`) and one result `_meta` key (`kubeclaw/filtered`); one accepted risk (617); highest accepted risk 617 (next is 618).",
        ],
    );
    assert_eq!(
        line_starting(&raw, "617. **")
            .split(".** ")
            .next()
            .map(|h| format!("{h}.**")),
        Some(RISK_617_HEADING.to_string())
    );
    assert!(risk_exists(&raw, 616) && risk_exists(&raw, 617));
    assert!(highest_risk(&raw) >= 617, "no accepted risk is removed");

    let log = read_raw("CHANGELOG.md");
    let changed = changelog_list(&log, "Changed");
    for line in CHANGELOG_CHANGED {
        assert!(changed.iter().any(|l| l == line), "Changed lacks {line}");
    }
    let added = changelog_list(&log, "Added");
    for line in CHANGELOG_ADDED {
        assert!(added.iter().any(|l| l == line), "Added lacks {line}");
    }
    assert_mentions(
        "docs/DOC-TESTS.md",
        &read_norm("docs/DOC-TESTS.md"),
        &[
            "`docs_tool_result_filtered_flag.rs` pins the tool result filtered flag docs",
            "risk 617 by its exact heading",
        ],
    );
    assert!(
        read_raw("e2e/gate/no-cluster.txt")
            .lines()
            .any(|l| l.trim() == "docs_tool_result_filtered_flag"),
        "a no-cluster file"
    );
    assert!(
        read_raw("e2e/gate/baseline-durations.txt")
            .lines()
            .any(|l| l.split_whitespace().nth(1) == Some("docs_tool_result_filtered_flag")),
        "the baseline durations list this file"
    );
}

#[test]
fn no_avoided_words_in_the_new_text() {
    let state = read_raw(STATE);
    let texts: Vec<(&str, String)> = vec![
        ("status row", line_starting(&state, ROW_TITLE).to_string()),
        ("bullet", line_starting(&state, BULLET).to_string()),
        ("risk 617", line_starting(&state, "617. **").to_string()),
        (
            "guide",
            [SENTENCE, FILTERED_RESULTS, FORWARDING, RULES_PARAGRAPH].join("\n"),
        ),
        (
            "install and admin",
            [INSTALL_SENTENCE, ADMIN_SENTENCE].join("\n"),
        ),
        (
            "changelog",
            [CHANGELOG_CHANGED.join("\n"), CHANGELOG_ADDED.join("\n")].join("\n"),
        ),
    ];
    let banned_words = [
        joined(&["pro", "gramme"]),
        joined(&["cy", "cle"]),
        joined(&["cy", "cles"]),
        joined(&["wa", "ve"]),
        joined(&["wa", "ves"]),
    ];
    let paths = [
        joined(&["/ho", "me/"]),
        joined(&[".super", "powers"]),
        joined(&["/t", "mp/"]),
        joined(&["feat", "/"]),
        joined(&["kc-", "filtered"]),
    ];
    for (name, text) in texts {
        assert!(!text.trim().is_empty(), "{name} is empty");
        for p in &paths {
            assert!(!text.contains(p.as_str()), "{name}: {p:?}");
        }
        for token in text
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .filter(|t| !t.is_empty())
        {
            let t = token.to_lowercase();
            assert!(!banned_words.contains(&t), "{name}: the word {t:?}");
            assert!(!id_token(token), "{name}: the identifier {token:?}");
        }
    }
}

fn scan(dir: &std::path::Path, skip: &[std::path::PathBuf], out: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).expect("read_dir").flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if name == "target" || name == "node_modules" || name == ".git" {
            continue;
        }
        if skip.iter().any(|s| path.starts_with(s)) {
            continue;
        }
        if path.is_dir() {
            scan(&path, skip, out);
        } else if matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("rs" | "md" | "json" | "yaml" | "toml" | "txt" | "sh")
        ) {
            if let Ok(text) = std::fs::read_to_string(&path) {
                // A unicode escape such as `\u{FF02}` is a character, not an id.
                let text = text.replace("\\u{FF", "");
                if let Some(id) = text
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .find(|t| id_token(t))
                {
                    out.push(format!("{}: {id}", path.display()));
                }
            }
        }
    }
}

#[test]
fn requirement_ids_appear_only_in_the_spec() {
    let root = repo_root();
    let skip = vec![
        root.join("docs/specs"),
        root.join("e2e/tests/docs_tool_result_filtered_flag.rs"),
        root.join("e2e/target"),
    ];
    let mut found = Vec::new();
    for dir in [
        "docs",
        "crates",
        "reference",
        "e2e/tests",
        "e2e/gate",
        "scripts",
    ] {
        scan(&root.join(dir), &skip, &mut found);
    }
    if let Some(id) = read_raw("CHANGELOG.md")
        .split(|c: char| !c.is_ascii_alphanumeric())
        .find(|t| id_token(t))
    {
        found.push(format!("CHANGELOG.md: {id}"));
    }
    assert!(
        found.is_empty(),
        "requirement ids outside the spec: {found:?}"
    );
    assert!(id_token(&joined(&["F", "F", "7"])) && !id_token("FFT") && !id_token("FF"));
}
