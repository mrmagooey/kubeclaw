//! Docs gate for nested result guards (docs/specs/2026-12-29-v2-nested-result-guards.md NR2, NR9, NR10, NR16, NR17 and NR19): the
//! three nested matrix rows, the residual gap row, recipe 8, the member list of 5n-1 compared with the schema, the 5n-4 items, the
//! INSTALL bullets and the counter row compared with the source, the `guard_hops_required` statements for both hooks, PROJECT-STATE
//! (status row, "Current numbers", risk 586 amended, risk 613), the changelog, the doc test list, the gate lists, the old sentences
//! gone and the words the public docs avoid. No cluster: string presence in the shipped docs, whitespace-normalised.
mod support_docs;
use support_docs::{
    assert_absent, assert_mentions, assert_table_row, highest_risk, normalise, read_norm, read_raw,
    repo_root, risk_exists,
};

const GUIDE: &str = "docs/capability-author-guide.md";
const INSTALL: &str = "docs/INSTALL.md";
const ADMIN: &str = "docs/ADMIN-API.md";
const STATE: &str = "docs/PROJECT-STATE.md";
const SPEC: &str = "docs/specs/2026-12-29-v2-nested-result-guards.md";
const SCHEMA: &str = "crates/proto/schemas/hook-on-tool-result-args.schema.json";
const METRICS: &str = "crates/coordinator/src/gateway/metrics.rs";
const ROW_TITLE: &str = "| **Nested result guards** |";
const BULLET: &str = "- **Nested result guards (";
const COUNTER: &str = "kubeclaw_gateway_nested_result_notices_dropped_total";
const NEW_RISK: &str = "613. **A result guard adds a hop, a failure mode and a copy of the result to every nested call (nested result guards).**";

/// The words are built from parts so that this file does not hold them as one literal.
fn joined(parts: &[&str]) -> String {
    parts.concat()
}

fn between<'a>(doc: &'a str, start: &str, end: &str) -> &'a str {
    let from = doc.find(start).unwrap_or_else(|| panic!("no {start:?}"));
    let rest = &doc[from + start.len()..];
    let to = rest.find(end).unwrap_or(rest.len());
    &rest[..to]
}

fn engine_section() -> String {
    let raw = read_raw(GUIDE);
    between(&raw, "\n## Guarding an agent engine\n", "\n## ").to_string()
}

fn cells(line: &str) -> Vec<String> {
    line.trim()
        .trim_start_matches('|')
        .trim_end_matches('|')
        .split('|')
        .map(|c| c.trim().to_string())
        .collect()
}

fn table_rows(text: &str) -> Vec<Vec<String>> {
    text.lines()
        .filter(|l| l.starts_with("| ") && !l.starts_with("| ---") && !l.starts_with("|---"))
        .map(cells)
        .collect()
}

fn literal_following(src: &str, marker: &str) -> String {
    let at = src.find(marker).unwrap_or_else(|| panic!("no {marker:?}"));
    let rest = &src[at + marker.len()..];
    let open = rest.find('"').expect("literal start") + 1;
    let mut out = String::new();
    let mut chars = rest[open..].chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return out,
            '\\' => out.push(chars.next().expect("escape")),
            c => out.push(c),
        }
    }
    panic!("unterminated literal after {marker:?}");
}

fn changelog_unreleased(log: &str) -> &str {
    let from = log.find("## [Unreleased]").expect("Unreleased");
    let rest = &log[from + 5..];
    let to = rest.find("\n## [").unwrap_or(rest.len());
    &log[from..from + 5 + to]
}

fn line_starting<'a>(raw: &'a str, prefix: &str) -> &'a str {
    raw.lines()
        .find(|l| l.starts_with(prefix))
        .unwrap_or_else(|| panic!("no line starting {prefix:?}"))
}

#[test]
fn the_three_nested_matrix_rows_show_result_guards_and_keep_the_rule_lever() {
    let section = engine_section();
    let table = between(&section, "### Hook coverage matrix", "\n### Known gaps");
    let rows = table_rows(table);
    for (label, approvals) in [
        ("A nested `/mcp` call, user mode", "yes"),
        ("A nested `/mcp` call, task mode", "no"),
        ("A nested `/mcp` call, service mode", "no"),
    ] {
        let row = rows
            .iter()
            .find(|r| r[0] == label)
            .unwrap_or_else(|| panic!("no row {label:?}"));
        assert_eq!(
            row[1..].to_vec(),
            ["yes", "yes", "lever", approvals, "n/a"],
            "{label}"
        );
    }
    let norm = normalise(&section);
    assert_mentions(
        "nested rows bullet",
        &norm,
        &[
            "- **Nested rows, `on_tool_result` `yes`.** Every `on_tool_result` guard in scope judges the result of a nested `/mcp` call after the callee answers and before you receive it, in all three modes, an `isError: true` answer included.",
            "the caller's own guard excepted, and the input carries `turn_kind: \"gateway\"` (5n-1)",
            "a replace returns `{content: [<replacement text>], isError: <original>}` with no `structuredContent` and no non-text block",
            "a deny returns the `isError` result `tool result withheld by <guard>` and a closed failure `tool result withheld: guard <guard> unavailable`, and the callee's original is not returned in those cases",
            "A result the gateway made itself (a refusal, `capability call failed`, a timeout) is not shown to a guard.",
            "A guard's notice is dropped and counted, because a nested result has no user turn to carry it.",
            "the nested output rules run again over a guard's replacement text",
            "its result is shown to the `on_tool_result` guards before it comes back to you",
        ],
    );
}

#[test]
fn the_gap_row_is_the_residual_with_its_lever_and_risk() {
    let section = engine_section();
    let table = between(&section, "### Known gaps and their levers", "\n### Recipes");
    let rows = table_rows(table);
    assert_eq!(rows.len() - 1, 11, "the gap count is unchanged");
    let row = rows
        .iter()
        .find(|r| r[0].starts_with("A nested `/mcp` result is guarded with limits"))
        .expect("the residual gap row");
    for needle in [
        "your own guard never judges it",
        "`KUBECLAW_GATEWAY_SERVICE_GUARDS=off` leaves service-mode results unguarded",
        "a guard's notice on it is dropped",
        "a closed guard that is down withholds it",
    ] {
        assert!(row[0].contains(needle), "gap lacks {needle:?}: {}", row[0]);
    }
    for needle in [
        "Use a separate guard capability",
        "leave the switch unset",
        COUNTER,
        "every nested result it would judge is withheld",
        "risk 586",
    ] {
        assert!(
            row[1].contains(needle),
            "lever lacks {needle:?}: {}",
            row[1]
        );
    }
}

#[test]
fn recipe_two_and_the_new_recipe_eight() {
    let section = engine_section();
    assert!(
        section.contains("\n#### 8. A guard for nested results\n"),
        "no recipe 8 heading"
    );
    assert!(
        section
            .find("#### 7. A task handle that was dropped")
            .expect("7")
            < section
                .find("#### 8. A guard for nested results")
                .expect("8")
            && section
                .find("#### 8. A guard for nested results")
                .expect("8")
                < section
                    .find("### Progress and activity today")
                    .expect("progress"),
        "recipe 8 sits after recipe 7 and before the progress subsection"
    );
    let recipe = normalise(between(
        &section,
        "#### 8. A guard for nested results",
        "\n### ",
    ));
    assert_mentions(
        "recipe 8",
        &recipe,
        &[
            "it must accept `turn_kind: \"gateway\"`",
            "`tool` (`<callee>__<tool>`), `source` `capability`, `is_error`, `capability` and `raw_tool`, `calling_capability` (absent when a tool Job made the call)",
            "`task_id` and `target_scope`; tool arguments are never sent",
            "Only a guard whose `hook_config` has `include_content: true` also receives `content` and `structured_content`",
            "A replace reaches the caller as `{content: [<your text>], isError: <original>}`",
            "`structuredContent` and non-text blocks are dropped",
            "A deny returns `tool result withheld by <your name>` and a closed failure `tool result withheld: guard <your name> unavailable`; the caller never receives the original.",
            "Two guards that both replace withhold the result.",
            &format!("is dropped and counted (`{COUNTER}`)"),
            "never shown to you (use a separate guard capability, risk 499)",
            "twice the longest guard budget",
            "refused `403 guard_hops_required`",
        ],
    );
    let norm = normalise(&section);
    assert_mentions(
        "recipes",
        &norm,
        &[
            "Nine recipes follow; the tenth, what is visible about progress and activity today, is the last subsection.",
            "Both reach a nested result: a rule when it was stored with `apply_to_nested`, a guard in scope always (recipe 8).",
        ],
    );
    assert_absent(
        "recipes",
        &norm,
        &[
            "Seven recipes follow",
            "Eight recipes follow",
            "Only a rule reaches a nested result.",
        ],
    );
}

#[test]
fn what_you_receive_lists_every_member_of_the_schema() {
    let schema: serde_json::Value = serde_json::from_str(&read_raw(SCHEMA)).expect("schema json");
    let members: Vec<String> = schema["properties"]
        .as_object()
        .expect("properties")
        .keys()
        .cloned()
        .collect();
    assert!(members.iter().any(|m| m == "structured_content"));
    assert_eq!(
        schema["properties"]["turn_kind"]["enum"],
        serde_json::json!([
            "inbound",
            "scheduled",
            "task_result",
            "agent_run",
            "gateway"
        ])
    );
    let guide = read_raw(GUIDE);
    let receive = normalise(between(
        &guide,
        "**What you receive.**",
        "**Several guards.**",
    ));
    for member in &members {
        assert!(
            receive.contains(&format!("`{member}`")) || receive.contains(&format!("\"{member}\"")),
            "5n-1 'What you receive' does not name the schema member {member:?}"
        );
    }
    assert_mentions(
        "What you receive",
        &receive,
        &[
            "\"turn_kind\": \"inbound\" | \"scheduled\" | \"task_result\" | \"agent_run\" | \"gateway\"",
            "The result of a nested `/mcp` call (a capability calling another through the gateway) has `turn_kind: \"gateway\"` and `source: \"capability\"`",
            "`calling_capability` (the capability that made the call; absent when the caller is a tool Job), `capability` and `raw_tool` (the callee and the tool as it lists it, together), `task_id` and `target_scope` (together, only under a task that has a target scope) and, with `include_content` only, `structured_content`",
            "A nested result has no `kubeclaw/tool_use_id`. A guard must therefore accept `turn_kind: \"gateway\"` on results.",
        ],
    );
    let norm = normalise(&guide);
    assert_mentions(
        GUIDE,
        &norm,
        &[
            "The workload gateway: a tool call a capability makes through `/mcp` (service mode included) is shown to the `on_tool_call` guards before the callee is dialled, and the callee's result, an `isError` result included, to the `on_tool_result` guards before the caller receives it, with `turn_kind: \"gateway\"`",
            "a result the gateway made itself, such as a refusal, `capability call failed` or a timeout, is not shown to a guard",
            "a `/mcp` result returned to you is judged by the `on_tool_result` guards in scope (your own guard excepted, a notice dropped)",
        ],
    );
}

#[test]
fn the_mandatory_items_and_the_hop_gate_name_both_hooks() {
    let guide = read_norm(GUIDE);
    let item_two = "2. On `/mcp`, `on_tool_call` runs before the callee is dialled and `on_tool_result` after it answers (both with `turn_kind: \"gateway\"`); `on_turn_pre` and `on_turn_reply` have no meaning without a model turn. A capability's own model calls through `/v1/messages` are outside guards.";
    let item_one = "and their results by `on_tool_result` guards. What stays open: a capability's own guard never guards its own calls or their results; a guard's `ask` is refused, because a service call has nobody to ask; a guard's notice on a nested result is dropped; no `/v1/messages` guard sees a service call; `KUBECLAW_GATEWAY_SERVICE_GUARDS=off` restores the old skip for both phases;";
    assert_mentions(
        GUIDE,
        &guide,
        &[
            item_one,
            item_two,
            "from a capability that declares `on_tool_call` or `on_tool_result` (any scope, a `granted` guard included)",
            "The callee's result is then shown to the `on_tool_result` guards (5n-1, \"What is guarded\").",
        ],
    );
    for doc in [INSTALL, ADMIN] {
        let norm = read_norm(doc);
        assert_mentions(doc, &norm, &[item_one]);
        assert_mentions(
            doc,
            &norm,
            &["`on_tool_call` runs before the callee is dialled and `on_tool_result` after it answers"],
        );
        assert_absent(
            doc,
            &norm,
            &[
                "On `/mcp` only `on_tool_call` runs",
                "Only `on_tool_call` runs on `/mcp`",
                "no `on_tool_result` or `/v1/messages` guard sees a service call",
            ],
        );
    }
    assert_mentions(
        INSTALL,
        &read_norm(INSTALL),
        &["applies to any capability that declares an `on_tool_call` or `on_tool_result` hook (a `granted` guard too)"],
    );
    assert_mentions(
        ADMIN,
        &read_norm(ADMIN),
        &["from a capability that declares an `on_tool_call` or `on_tool_result` hook of any scope, granted guards included"],
    );
    let spec = read_norm(SPEC);
    assert_mentions(
        SPEC,
        &spec,
        &[
            "**The `guard_hops_required` gate covers result guards (NR2, NR9).**",
            "The gate now covers a capability that declares either hook (`on_tool_call` or `on_tool_result`, either spelling, any scope)",
            "This is a behaviour change for an existing capability that declares `on_tool_result`",
        ],
    );
    let error = read_raw("crates/coordinator/src/gateway/error.rs");
    assert!(
        error.contains("whose caller declares an `on_tool_call` or `on_tool_result` guard"),
        "the reason's doc comment names both hooks"
    );
    let gateway = read_raw("crates/coordinator/src/gateway/mod.rs");
    assert!(
        gateway.contains("runs the `on_tool_call` and `on_tool_result`"),
        "the service switch's doc comment names both hooks"
    );
    assert!(
        error.contains("a capability that declares an on_tool_call or on_tool_result hook must call through the delegation it was handed"),
        "the refusal text names both hooks"
    );
}

#[test]
fn install_documents_the_guarding_the_levers_and_the_counter() {
    let install = read_norm(INSTALL);
    assert_mentions(
        INSTALL,
        &install,
        &[
            "A nested `/mcp` result is guarded too: every `on_tool_result` guard in scope judges the result of a call a capability makes through the gateway before that capability receives it, with `turn_kind: \"gateway\"`, so a guard must accept that value on results (the guard's notice on such a result is dropped and counted).",
            "a separate guard capability (a capability's own guard never judges its own `/mcp` calls or their results, and a nested result reaches every other `on_tool_result` guard in scope in user, task and service mode; risk 586)",
            "`apply_to_nested: true` on an output rule (a rule reaches a nested `/mcp` result only with the flag)",
            "`on` shows a service-mode `/mcp` tool call to the `on_tool_call` guards and its result to the `on_tool_result` guards",
        ],
    );
    assert_absent(
        INSTALL,
        &install,
        &["a nested `/mcp` result reaches no `on_tool_result` guard"],
    );
    let src = read_raw(METRICS);
    let name = literal_following(&src, "NESTED_RESULT_NOTICES_DROPPED: kubeclaw_metrics::Counter = kubeclaw_metrics::Counter::new(");
    assert_eq!(name, COUNTER, "the documented counter is the source's");
    let raw = read_raw(INSTALL);
    let row = raw
        .lines()
        .find(|l| l.starts_with(&format!("| `{name}` | counter |")))
        .expect("the INSTALL metric row");
    assert!(
        row.contains("no labels") && row.contains("nested `/mcp` results"),
        "the metric row says what it counts: {row}"
    );
}

#[test]
fn project_state_has_the_row_the_bullet_and_the_risks() {
    let raw = read_raw(STATE);
    assert_table_row(STATE, &raw, ROW_TITLE);
    let row = normalise(line_starting(&raw, ROW_TITLE));
    for needle in [
        SPEC,
        "in user, task and service mode before the calling capability receives it",
        "a replace returns `{content: [<replacement text>], isError: <original>}` (no `structuredContent`, no non-text block)",
        "`tool result withheld by <guard>`",
        "`tool result withheld: guard <guard> unavailable`",
        "the caller's own guard excepted",
        "`turn_kind: \"gateway\"`",
        "`structured_content`",
        COUNTER,
        "The `guard_hops_required` check now also covers a capability that declares `on_tool_result`.",
        "No migration, environment variable, manifest member, RBAC rule, network rule or chart value.",
    ] {
        assert!(row.contains(&normalise(needle)), "the status row lacks {needle:?}");
    }
    let bullet = normalise(line_starting(&raw, BULLET));
    for needle in [
        SPEC,
        "no migration; no new environment variable, manifest member, `hook_config` key, RBAC rule, network rule or chart value",
        "one new metric",
        COUNTER,
        "one accepted risk added (613) and risk 586 amended",
        "highest accepted risk 613 (next is 614; risks 586 and 613)",
    ] {
        assert!(bullet.contains(&normalise(needle)), "the bullet lacks {needle:?}");
    }
    let r586 = normalise(line_starting(&raw, "586. **"));
    for needle in [
        "586. **Nested `/mcp` results are guarded with limits in user, task and service mode (guard coverage).**",
        "A capability's own guard never judges the result of its own call (risk 499; use a separate guard capability)",
        "`KUBECLAW_GATEWAY_SERVICE_GUARDS=off` leaves service-mode results unguarded",
        "a guard's notice on a nested result is dropped and counted",
        "a closed guard that is down withholds every nested result it would judge (risk 613)",
        "`apply_to_nested: true` (default false)",
        "the native loop",
    ] {
        assert!(r586.contains(&normalise(needle)), "risk 586 lacks {needle:?}");
    }
    assert!(
        raw.lines().any(|l| l.starts_with(NEW_RISK)),
        "risk 613 starts a line with its exact heading"
    );
    let r613 = normalise(line_starting(&raw, "613. **"));
    for needle in [
        "up to the longest `budget_secs`",
        "withholds every nested result it would judge",
        "a copy of the result",
        "`guard_hops_required`",
    ] {
        assert!(
            r613.contains(&normalise(needle)),
            "risk 613 lacks {needle:?}"
        );
    }
    assert!(risk_exists(&raw, 586) && risk_exists(&raw, 613));
    assert!(highest_risk(&raw) >= 613, "no accepted risk is removed");
}

#[test]
fn the_changelog_doc_tests_and_gate_list_the_work() {
    let log = read_raw("CHANGELOG.md");
    let unreleased = changelog_unreleased(&log);
    let added = normalise(between(unreleased, "\n### Added\n", "\n### "));
    assert_mentions(
        "Added",
        &added,
        &[
            "the `kubeclaw.on_tool_result` guard input gains the member `structured_content` and, for the result of a nested `/mcp` call, `calling_capability`, `capability`, `raw_tool`, `task_id` and `target_scope`; `turn_kind` gains the value `gateway`",
            &format!("The counter `{COUNTER}` counts the notices that guards attached to nested results, which are dropped."),
        ],
    );
    let changed = normalise(between(unreleased, "\n### Changed\n", "\n### "));
    assert_mentions(
        "Changed",
        &changed,
        &[
            "every `kubeclaw.on_tool_result` guard now judges the result of a nested `/mcp` call (user, task and service mode) before the calling capability receives it",
            "A guard registered before this change must accept `turn_kind: \"gateway\"` on results.",
            "Upgrade note (gateway): the `guard_hops_required` refusal now also applies to a capability that declares `kubeclaw.on_tool_result`.",
            "A capability outside this repository that declares `on_tool_result` and makes `/mcp` calls with its own service token (or a task delegation fetched with it) is refused `403 guard_hops_required`",
        ],
    );
    assert_mentions(
        "docs/DOC-TESTS.md",
        &read_norm("docs/DOC-TESTS.md"),
        &[
            "`docs_nested_result_guards.rs`",
            "the residual gap row, recipe 8",
        ],
    );
    assert!(
        read_raw("e2e/gate/no-cluster.txt")
            .lines()
            .any(|l| l.trim() == "docs_nested_result_guards"),
        "docs_nested_result_guards is a no-cluster file"
    );
    assert!(
        read_raw("e2e/gate/baseline-durations.txt")
            .lines()
            .any(|l| l.split_whitespace().nth(1) == Some("docs_nested_result_guards")),
        "the baseline durations list docs_nested_result_guards"
    );
}

#[test]
fn the_old_sentences_are_gone() {
    let guide = read_norm(GUIDE);
    assert_absent(
        GUIDE,
        &guide,
        &[
            "Nested rows, `on_tool_result` `no`",
            "No `on_tool_result` guard sees a nested result",
            "A nested result is not shown to any `on_tool_result` guard",
            "Nested `/mcp` results reach no `on_tool_result` guard",
            "The workload gateway is guarded only by `on_tool_call`",
            "the result comes back to you and no `on_tool_result` guard sees it",
        ],
    );
    let state = read_norm(STATE);
    assert_absent(
        STATE,
        &state,
        &["586. **Nested `/mcp` results reach no `on_tool_result` guard"],
    );
}

#[test]
fn the_new_text_avoids_the_words_identifiers_and_paths_public_docs_avoid() {
    let state = read_raw(STATE);
    let log = read_raw("CHANGELOG.md");
    let unreleased = changelog_unreleased(&log);
    let guide = engine_section();
    let install = read_raw(INSTALL);
    let texts: Vec<(&str, String)> = vec![
        ("status row", line_starting(&state, ROW_TITLE).to_string()),
        ("bullet", line_starting(&state, BULLET).to_string()),
        ("risk 586", line_starting(&state, "586. **").to_string()),
        ("risk 613", line_starting(&state, "613. **").to_string()),
        (
            "changelog",
            unreleased
                .lines()
                .filter(|l| {
                    l.contains("on_tool_result")
                        && (l.contains("nested") || l.contains("guard_hops"))
                })
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        (
            "recipe 8",
            between(&guide, "#### 8. A guard for nested results", "\n### ").to_string(),
        ),
        (
            "nested rows bullet",
            between(
                &guide,
                "- **Nested rows, `on_tool_result` `yes`.**",
                "\n- **",
            )
            .to_string(),
        ),
        (
            "install guard bullet",
            between(&install, "A nested `/mcp` result is guarded too", "\n- **").to_string(),
        ),
    ];
    for (name, text) in &texts {
        assert!(!text.trim().is_empty(), "{name} is empty");
    }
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
    let paths = [
        joined(&["/ho", "me/"]),
        joined(&[".super", "powers"]),
        joined(&["/t", "mp/"]),
    ];
    for (name, text) in texts {
        let lower = text.to_lowercase().replace('-', " ");
        for phrase in &banned_phrases {
            assert!(!lower.contains(phrase.as_str()), "{name}: {phrase:?}");
        }
        for p in &paths {
            assert!(!text.contains(p.as_str()), "{name}: local path {p:?}");
        }
        for token in text
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .filter(|t| !t.is_empty())
        {
            let t = token.to_lowercase();
            assert!(!banned_words.contains(&t), "{name}: the word {t:?}");
            assert!(
                !is_requirement_id(token),
                "{name}: the identifier {token:?}"
            );
        }
    }
}

fn is_requirement_id(token: &str) -> bool {
    token
        .strip_prefix("NR")
        .is_some_and(|d| !d.is_empty() && d.len() <= 2 && d.bytes().all(|b| b.is_ascii_digit()))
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
                if let Some(id) = text
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .find(|t| is_requirement_id(t))
                {
                    out.push(format!("{}: {id}", path.display()));
                }
            }
        }
    }
}

#[test]
fn requirement_ids_appear_only_in_the_spec_and_this_file() {
    let root = repo_root();
    let skip = vec![
        root.join("docs/specs"),
        root.join("e2e/tests/docs_nested_result_guards.rs"),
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
        .find(|t| is_requirement_id(t))
    {
        found.push(format!("CHANGELOG.md: {id}"));
    }
    assert!(
        found.is_empty(),
        "requirement ids outside the spec and this file: {found:?}"
    );
    assert!(is_requirement_id("NR4") && !is_requirement_id("NRT") && !is_requirement_id("NR"));
    assert!(
        std::path::Path::new(&repo_root().join(SPEC)).exists(),
        "the spec exists"
    );
}
