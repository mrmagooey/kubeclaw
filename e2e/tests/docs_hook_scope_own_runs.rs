//! Docs gate for the hook scope `own_runs` (docs/specs/2026-12-29-v2-hook-scope-own-runs.md OR1, OR2, OR9, OR11, OR12, OR15, OR16 and
//! OR18): the author guide's `own_runs` section, the `scope` table row compared with the manifest schema (enum and description) and the
//! validation source, the engine matrix note, recipe 9 and the nested exception, ADMIN-API, PROJECT-STATE (status row, "Current
//! numbers", risk 614 by its exact heading, the amended mandatory-scope notes), the changelog, the doc test list, the gate lists, the
//! stale sentences gone and the words the public docs avoid. No cluster: string presence in the shipped docs, whitespace-normalised.
mod support_docs;
use support_docs::{
    assert_absent, assert_heading, assert_mentions, assert_table_row, highest_risk, normalise,
    read_norm, read_raw, repo_root, risk_exists,
};

const GUIDE: &str = "docs/capability-author-guide.md";
const ADMIN: &str = "docs/ADMIN-API.md";
const STATE: &str = "docs/PROJECT-STATE.md";
const SPEC: &str = "docs/specs/2026-12-29-v2-hook-scope-own-runs.md";
const SCHEMA: &str = "crates/proto/schemas/manifest-capability.schema.json";
const VALIDATION: &str = "crates/coordinator/src/admin/validation.rs";
const HOOKS: &str = "crates/coordinator/src/turn/hooks.rs";
const STORE: &str = "crates/store/src/hook_config.rs";
const HEADING: &str = "### `own_runs`";
const RECIPE: &str = "#### 9. Verify the evidence of your own runs";
const ROW_TITLE: &str = "| **Hook scope `own_runs`** |";
const BULLET: &str = "- **Hook scope `own_runs` (";
const NEW_RISK: &str = "614. **An unreadable stored scope withholds every call and result of its guard phase, and an `own_runs` guard sees only its own runs (hook scope own_runs).**";
const REFUSAL: &str = "hook_config scope own_runs is only allowed on kubeclaw.on_tool_call and kubeclaw.on_tool_result, not {hook}";
const VALUE_REFUSAL: &str = "hook_config scope must be \"granted\", \"all\" or \"own_runs\"";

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

fn own_runs_section() -> String {
    let raw = read_raw(GUIDE);
    between(&raw, &format!("\n{HEADING}\n"), "\n## ").to_string()
}

fn line_starting<'a>(raw: &'a str, prefix: &str) -> &'a str {
    raw.lines()
        .find(|l| l.starts_with(prefix))
        .unwrap_or_else(|| panic!("no line starting {prefix:?}"))
}

fn cells(line: &str) -> Vec<String> {
    line.trim()
        .trim_start_matches('|')
        .trim_end_matches('|')
        .split('|')
        .map(|c| c.trim().to_string())
        .collect()
}

fn changelog_unreleased(log: &str) -> &str {
    let from = log.find("## [Unreleased]").expect("Unreleased");
    let rest = &log[from + 5..];
    let to = rest.find("\n## [").unwrap_or(rest.len());
    &log[from..from + 5 + to]
}

/// The `scope` property of the manifest schema's `hook_config` entries: its enum and its description.
fn schema_scope() -> (Vec<String>, String) {
    let schema: serde_json::Value =
        serde_json::from_str(&read_raw(SCHEMA)).expect("schema is JSON");
    let scope = schema
        .pointer("/properties/hook_config/additionalProperties/properties/scope")
        .unwrap_or_else(|| panic!("no hook_config scope property in {SCHEMA}"));
    let values = scope["enum"]
        .as_array()
        .expect("scope enum")
        .iter()
        .map(|v| v.as_str().expect("enum string").to_string())
        .collect();
    (
        values,
        scope["description"]
            .as_str()
            .expect("description")
            .to_string(),
    )
}

/// The quoted values of a text, in order of first appearance, deduplicated: `"granted"` or `` `granted` `` for the three values.
fn scope_values_in(text: &str) -> Vec<&'static str> {
    let mut found: Vec<(usize, &'static str)> = Vec::new();
    for v in ["granted", "all", "own_runs"] {
        for pattern in [format!("\"{v}\""), format!("`{v}`")] {
            if let Some(at) = text.find(&pattern) {
                found.push((at, v));
            }
        }
    }
    found.sort();
    let mut out: Vec<&'static str> = Vec::new();
    for (_, v) in found {
        if !out.contains(&v) {
            out.push(v);
        }
    }
    out
}

#[test]
fn the_guide_documents_the_own_runs_section() {
    let raw = read_raw(GUIDE);
    assert_heading(GUIDE, &raw, HEADING);
    let section = normalise(&own_runs_section());
    assert_mentions(
        "own_runs section",
        &section,
        &[
            "`scope: \"own_runs\"` is the third value of `hook_config.scope`.",
            "It is allowed only on `kubeclaw.on_tool_call` and `kubeclaw.on_tool_result`, in either spelling",
            "An `own_runs` guard is called only for the inner calls of runs your own capability started",
            "the call phase (`on_tool_call`) or the result phase (`on_tool_result`)",
            "`agent_started_via: \"capability:<your name>\"`",
            "matched against your own name exactly",
            "the sandbox calls (`kubeclaw/sandbox_exec`), the registry calls",
            "an in-line background tool inside the run",
            "`kubeclaw/agent_run_id`",
            "so no run starts below an own run",
            "an ordinary turn, a scheduled turn, a run the model started, a run another capability started, `POST /v1/tool-calls`, or a nested `/mcp` call (user, task or service mode, call phase or result phase)",
            "no request, no authorization row in `authz_audit` and no record",
            "the guarded principal must hold `invoke capability:<your name>` under the channel's ceiling",
            "`own_runs` never reaches further than `granted` does.",
            "`own_runs` needs no `admin:roles`; `admin:capabilities` is enough.",
            "It is not mandatory",
            "It does not stretch the deadline of a nested call",
            REFUSAL,
            VALUE_REFUSAL,
            "A scope that cannot be read fails closed.",
            "is never read as `granted`",
            "an unknown string, a value that is not a string, `own_runs` on `kubeclaw.on_turn_pre` or `kubeclaw.on_turn_reply`, a guard's `hook_config` entry that is not an object, and a whole `hook_config` that is not an object",
            "only a seeded or hand-edited row can hold one",
            "never called, whatever its `on_error` says",
            "`tool call refused: guard <cap> unavailable`",
            "`tool result withheld: guard <cap> unavailable`",
            "a turn is refused at `on_turn_pre`, and a reply is withheld at `on_turn_reply`",
            "one error line naming the capability and the hook, never the stored value",
            "shows the entry as `{\"scope\": \"\"}`",
            "needs `admin:roles`, as for an `all` guard, because it could have been one",
        ],
    );
}

#[test]
fn the_guide_sentences_that_point_at_the_section_are_in_place() {
    let guide = read_norm(GUIDE);
    assert_mentions(
        GUIDE,
        &guide,
        &[
            // 5n-1, 5n-3 and 5n-4 intro and "Who may set it".
            "A guard that should judge only the runs your own capability started sets `scope: \"own_runs\"` (5n-4, \"`own_runs`\"); `kubeclaw.on_tool_result` is one of the two hooks that accept it.",
            "With `scope: \"own_runs\"` it runs only for the inner calls of runs your own capability started (5n-4, \"`own_runs`\").",
            "the values are `\"granted\"`, the default, `\"all\"` and `\"own_runs\"`, the last only on `kubeclaw.on_tool_call` and `kubeclaw.on_tool_result`",
            "An `own_runs` hook needs only `admin:capabilities`: it is not mandatory, so it adds no warning and no `admin registry hook scope all set` line, and changing `all` to `own_runs` is a narrowing that is not logged as newly mandatory.",
            "Replacing or deleting a capability whose stored manifest has an `all` guard, or a guard whose stored scope cannot be read (see \"`own_runs`\" below), still needs `admin:roles`, whatever the new manifest says; changing `own_runs` to `all` is newly mandatory and needs it too.",
        ],
    );
    assert_absent(
        GUIDE,
        &guide,
        &[
            "reads as granted",
            "read as granted",
            "the values are `\"granted\"`, the default, and `\"all\"`).",
            "hook_config scope must be \"granted\" or \"all\"",
        ],
    );
}

#[test]
fn the_texts_match_the_source() {
    let validation = read_raw(VALIDATION);
    assert!(
        validation.contains("\"hook_config scope own_runs is only allowed on {} and {}, not {}\""),
        "the refusal template"
    );
    assert!(
        validation.contains(&format!(
            "errs.push(\"{}\".to_string())",
            VALUE_REFUSAL.replace('"', "\\\"")
        )),
        "the value refusal"
    );
    // The two hook names the template is filled with are the two the guide names.
    let at = validation
        .find("\"hook_config scope own_runs is only allowed on {} and {}, not {}\"")
        .expect("template");
    let args = &validation[at..at + 220];
    assert!(
        args.contains("HookKind::OnToolCall.dotted()")
            && args.contains("HookKind::OnToolResult.dotted()"),
        "the template is filled with on_tool_call and on_tool_result, in that order"
    );
    let hooks = read_raw(HOOKS);
    for text in [
        "\"tool call refused: guard {capability} unavailable\"",
        "\"tool result withheld: guard {capability} unavailable\"",
        "\"reply withheld: guard {capability} unavailable\"",
    ] {
        assert!(hooks.contains(text), "{text}");
    }
    assert!(
        hooks.contains("guard hook scope cannot be read; the guard fails closed"),
        "the one error line the guide describes"
    );
    // The reader keeps the unreadable entry as an empty scope, the representation the docs show.
    let store = read_raw(STORE);
    assert!(
        store.contains("HookConfig { scope: Some(String::new()), ..HookConfig::default() }"),
        "the unreadable entry is {{\"scope\": \"\"}}"
    );
    assert!(
        !store.contains("every declared guard hook fails closed"),
        "the whole-config warning no longer claims a hook that may not be declared"
    );
}

#[test]
fn the_scope_table_row_matches_the_schema() {
    let (mut values, description) = schema_scope();
    // The empty string is what a read shows for a stored scope that cannot be read; a PUT refuses it, and it is no value to document.
    assert_eq!(
        values.pop().as_deref(),
        Some(""),
        "the schema enum ends with the read-only empty string"
    );
    assert_eq!(values, ["granted", "all", "own_runs"], "the schema enum");
    let raw = read_raw(GUIDE);
    assert_table_row(GUIDE, &raw, "| `scope` |");
    let row = raw
        .lines()
        .find(|l| l.starts_with("| `scope` | "))
        .expect("scope row");
    let cols = cells(row);
    assert_eq!(cols.len(), 5, "Member, Type, Allowed on, Default, Meaning");
    // The value list of the type column is the enum, set for set, and the description names the same three.
    let mut from_row = scope_values_in(&cols[1]);
    from_row.sort();
    let mut from_enum: Vec<&str> = values.iter().map(String::as_str).collect();
    from_enum.sort();
    assert_eq!(from_row, from_enum, "the type column lists the schema enum");
    let mut from_description = scope_values_in(&description);
    from_description.sort();
    assert_eq!(
        from_description, from_enum,
        "the description names the enum"
    );
    // The allowed-on column names the four guards, as the description does, and says which two take `own_runs`.
    for hook in [
        "on_turn_pre",
        "on_turn_reply",
        "on_tool_result",
        "on_tool_call",
    ] {
        assert!(cols[2].contains(&format!("`{hook}`")), "row: {hook}");
        assert!(description.contains(hook), "description: {hook}");
    }
    assert!(
        cols[2].contains("`own_runs` only on `on_tool_result` and `on_tool_call`"),
        "{}",
        cols[2]
    );
    assert!(
        description.contains("\"own_runs\" (on_tool_call and on_tool_result only)"),
        "{description}"
    );
    // Both say the same about the permission: `all` needs `admin:roles`, `own_runs` does not.
    assert!(
        cols[4].contains("`all` runs the guard for every principal and needs `admin:roles`"),
        "{}",
        cols[4]
    );
    assert!(
        cols[4].contains("`own_runs` runs it only for the inner calls of runs this capability started and needs no `admin:roles`"),
        "{}",
        cols[4]
    );
    assert!(
        description.contains("runs it like granted, only for the inner calls of runs this capability started, and needs no admin:roles"),
        "{description}"
    );
    assert!(
        description.contains("Setting, changing or removing an \"all\" hook (or replacing or deleting a capability that has one) needs admin:roles"),
        "{description}"
    );
    assert!(cols[3] == "`granted`", "default {}", cols[3]);
}

#[test]
fn the_engine_section_has_the_note_the_recipe_and_the_nested_exception() {
    let section = engine_section();
    let norm = normalise(&section);
    assert_mentions(
        "engine section",
        &norm,
        &[
            "An `own_runs` guard judges only the inner calls of runs your own capability started",
            "it is a lever for checking the evidence of your own runs (recipe 9), not the defence for your nested calls, which it never sees",
            "- **`own_runs` guards.** A guard whose scope is `own_runs` is called for rows 5 to 7 only when its own capability started the run",
            "it is never called for another capability's run, for the model-started rows, for `POST /v1/tool-calls` or for a nested `/mcp` call in any mode and either phase",
            "So every `yes` of the nested rows holds except for a guard whose scope is `own_runs`: it is not in scope there, and it cannot be the defence for nested calls (use `granted` or `all`, in a guard capability that is not the caller).",
            "Nine recipes follow; the tenth, what is visible about progress and activity today, is the last subsection.",
            "and a guard whose scope is `own_runs` is not shown nested results at all (recipe 9)",
        ],
    );
    assert_absent("engine section", &norm, &["Eight recipes follow"]);
    assert!(
        section.contains(&format!("\n{RECIPE}\n")),
        "recipe 9 heading"
    );
    let recipe = normalise(between(&section, RECIPE, "\n### "));
    assert_mentions(
        "recipe 9",
        &recipe,
        &[
            "`hook_config` `{\"scope\": \"own_runs\", \"include_content\": true}`",
            "`kubeclaw.on_tool_result`",
            "not the same user's ordinary turns that use the same tools, not another capability's runs, not a nested `/mcp` call",
            "`turn_kind: \"agent_run\"`",
            "`agent_started_via: \"capability:<your name>\"`",
            "`content` (a result's `structuredContent` is not sent on this path",
            "`kubeclaw/agent_run_id` in the request `_meta` is the run's id",
            "Registering it needs `admin:capabilities` only.",
            "a guard that must judge every conversation or every nested call uses `granted` or `all`",
            "risk 499",
            "Risk 614",
        ],
    );
    // The matrix cells themselves are unchanged: the note carries the exception.
    let table = between(&section, "### Hook coverage matrix", "\n### Known gaps");
    let nested: Vec<Vec<String>> = table
        .lines()
        .filter(|l| l.starts_with("| A nested `/mcp` call"))
        .map(cells)
        .collect();
    assert_eq!(nested.len(), 3);
    for row in nested {
        assert_eq!(row[1], "yes");
        assert_eq!(row[2], "yes");
    }
}

#[test]
fn admin_api_names_the_value_the_refusals_and_the_roles_rule() {
    let admin = read_norm(ADMIN);
    assert_mentions(
        ADMIN,
        &admin,
        &[
            "`scope` is `\"granted\"` (the default), `\"all\"` or `\"own_runs\"`",
            "`own_runs` is allowed only on `kubeclaw.on_tool_call` and `kubeclaw.on_tool_result`, and on `kubeclaw.on_turn_pre` and `kubeclaw.on_turn_reply` it is refused: `hook_config scope own_runs is only allowed on kubeclaw.on_tool_call and kubeclaw.on_tool_result, not {hook}`",
            "any other value: `hook_config scope must be \"granted\", \"all\" or \"own_runs\"`",
            "An `own_runs` guard runs like a `granted` one, only for the inner calls of runs the capability itself started (never for an ordinary turn, a run the model or another capability started, `POST /v1/tool-calls` or a nested `/mcp` call), and needs `admin:capabilities` only: it is not mandatory, so it adds no warning and no log line.",
            "`DELETE` of one require `admin admin:roles` as well as `admin:capabilities`; so does replacing or deleting a capability whose stored guard has a scope that cannot be read",
            "which the registry shows as `{\"scope\": \"\"}` and the coordinator treats as a guard that fails closed",
            "`403` with code `escalation_refused`",
        ],
    );
    assert_absent(
        ADMIN,
        &admin,
        &[
            "hook_config scope must be \"granted\" or \"all\"",
            "`scope` is `\"granted\"` (the default) or `\"all\"`",
        ],
    );
}

#[test]
fn project_state_has_the_row_the_bullet_the_risk_and_the_amended_notes() {
    let raw = read_raw(STATE);
    let row = normalise(line_starting(&raw, ROW_TITLE));
    assert_mentions(
        "status row",
        &row,
        &[
            "`docs/specs/2026-12-29-v2-hook-scope-own-runs.md`",
            REFUSAL,
            VALUE_REFUSAL,
            "only for the inner calls of runs its own capability started",
            "the grant and the channel ceiling still apply",
            "It needs no `admin:roles` and is not mandatory; replacing or deleting an `all` guard still needs `admin:roles`.",
            "no longer reads as `granted`",
            "the registry shows `{\"scope\": \"\"}`",
            "(5n-4 \"`own_runs`\", the matrix note, recipe 9)",
            "No migration, environment variable, metric, RBAC rule, network rule or chart value.",
        ],
    );
    let bullet = normalise(line_starting(&raw, BULLET));
    assert_mentions(
        "bullet",
        &bullet,
        &[
            "no migration; no new environment variable, metric, RBAC rule, network rule, chart value, wire message or hook argument",
            "one new `hook_config.scope` value (`own_runs`, on the two tool hooks)",
            "one accepted risk added (614)",
            "highest accepted risk 614 (next is 615)",
        ],
    );
    assert!(
        raw.lines().any(|l| l.starts_with(NEW_RISK)),
        "risk 614 starts a line with its exact heading"
    );
    let r614 = normalise(line_starting(&raw, "614. **"));
    assert_mentions(
        "risk 614",
        &r614,
        &[
            "is never called and fails closed whatever its `on_error` says",
            "every tool call of its phase is refused, every tool result withheld, every turn refused or every reply withheld",
            "a PUT cannot create one, so only a seeded or hand-edited row can",
            "needs `admin:roles`, because it may have been an `all` guard",
            "so it cannot be an engine's defence for nested `/mcp` calls",
            "(risk 499)",
        ],
    );
    let r585 = normalise(line_starting(&raw, "585. **"));
    assert_mentions(
        "risk 585",
        &r585,
        &["A guard with `scope: \"own_runs\"` is not mandatory and judges less than a `granted` one"],
    );
    let state = normalise(&raw);
    assert_mentions(
        "mandatory hook coverage notes",
        &state,
        &[
            "(later also `\"own_runs\"`, which is not mandatory and needs no `admin:roles`; see the hook scope `own_runs` status row and risk 614)",
            "no longer reads as `granted`: the guard is never called and its phase fails closed, one error line per phase evaluation names the capability and the hook, and replacing or deleting it needs `admin:roles` (risk 614)",
        ],
    );
    assert_absent(
        STATE,
        &state,
        &["is read as `granted` and logs a warning on every manifest load (not once); the hook silently stays non-mandatory"],
    );
    let install = normalise(&read_raw("docs/INSTALL.md"));
    assert_mentions(
        "INSTALL mandatory scope",
        &install,
        &["fails closed: the guard is never called, its phase refuses or withholds, the admin GET shows `{\"scope\": \"\"}`, and replacing or deleting it needs `admin:roles` (risk 614)"],
    );
    assert_absent(
        "INSTALL mandatory scope",
        &install,
        &["is read as `granted`, and the coordinator logs a warning each time the manifest is loaded"],
    );
    assert!(risk_exists(&raw, 613) && risk_exists(&raw, 614));
    assert!(highest_risk(&raw) >= 614, "no accepted risk is removed");
}

#[test]
fn the_changelog_the_doc_tests_and_the_gate_list_the_change() {
    let log = read_raw("CHANGELOG.md");
    let unreleased = changelog_unreleased(&log);
    let added = normalise(between(unreleased, "\n### Added\n", "\n### "));
    assert_mentions(
        "Added",
        &added,
        &[
            "`hook_config.scope` accepts a third value, `own_runs`, on `kubeclaw.on_tool_call` and `kubeclaw.on_tool_result` only (either spelling)",
            "only for the inner calls of runs its own capability started (`agent_started_via` is `capability:<its name>`)",
            "It is never called for an ordinary, scheduled, model-started or other capability's run, for `POST /v1/tool-calls` or for a nested `/mcp` call, and the grant and the channel ceiling still apply.",
            "`own_runs` needs no `admin:roles` and is not mandatory",
            REFUSAL,
            "No migration, environment variable or metric.",
        ],
    );
    let changed = normalise(between(unreleased, "\n### Changed\n", "\n### "));
    assert_mentions(
        "Changed",
        &changed,
        &[
            "a stored guard `scope` that is not understood",
            "no longer reads as `granted`",
            "The guard is never called and its phase fails closed (the tool call is refused, the result withheld, the turn refused or the reply withheld), whatever its `on_error` says",
            "The registry shows the entry as `{\"scope\": \"\"}`, and replacing or deleting it needs `admin:roles`.",
            VALUE_REFUSAL,
        ],
    );
    assert_mentions(
        "docs/DOC-TESTS.md",
        &read_norm("docs/DOC-TESTS.md"),
        &[
            "`docs_hook_scope_own_runs.rs`",
            "recipe 9, the matrix note and the nested exception",
            "risk 614 by its exact heading",
        ],
    );
    assert!(
        read_raw("e2e/gate/no-cluster.txt")
            .lines()
            .any(|l| l.trim() == "docs_hook_scope_own_runs"),
        "docs_hook_scope_own_runs is a no-cluster file"
    );
    assert!(
        read_raw("e2e/gate/baseline-durations.txt")
            .lines()
            .any(|l| l.split_whitespace().nth(1) == Some("docs_hook_scope_own_runs")),
        "the baseline durations list docs_hook_scope_own_runs"
    );
}

#[test]
fn the_spec_states_the_unreadable_entry_and_the_malformed_entry_rule() {
    let spec = read_norm(SPEC);
    assert_mentions(
        SPEC,
        &spec,
        &[
            "A stored guard `hook_config` entry that is not an object reads the same way",
            "`{\"scope\": \"\"}` with every other member absent (the unreadable entry)",
            "A whole stored `hook_config` that is not an object reads as one unreadable entry for every guard hook the capability declares",
            "is shown as `{\"scope\": \"\"}`",
        ],
    );
}

#[test]
fn the_new_text_avoids_the_words_identifiers_and_paths_public_docs_avoid() {
    let state = read_raw(STATE);
    let log = read_raw("CHANGELOG.md");
    let unreleased = changelog_unreleased(&log);
    let admin = read_raw(ADMIN);
    let (_, description) = schema_scope();
    let texts: Vec<(&str, String)> = vec![
        ("status row", line_starting(&state, ROW_TITLE).to_string()),
        ("bullet", line_starting(&state, BULLET).to_string()),
        ("risk 614", line_starting(&state, "614. **").to_string()),
        ("risk 585", line_starting(&state, "585. **").to_string()),
        ("own_runs section", own_runs_section()),
        (
            "recipe 9",
            between(&engine_section(), RECIPE, "\n### ").to_string(),
        ),
        (
            "engine notes",
            engine_section()
                .lines()
                .filter(|l| l.contains("own_runs"))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        (
            "admin api",
            admin
                .lines()
                .filter(|l| l.contains("own_runs"))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        (
            "changelog",
            unreleased
                .lines()
                .filter(|l| l.contains("own_runs") || l.contains("scope"))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        ("schema description", description),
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
        joined(&["bo", "ard"]),
    ];
    let paths = [
        joined(&["/ho", "me/"]),
        joined(&[".super", "powers"]),
        joined(&["/t", "mp/"]),
        joined(&["feat", "/hook-scope"]),
    ];
    for (name, text) in texts {
        let lower = text.to_lowercase().replace('-', " ");
        for phrase in &banned_phrases {
            assert!(!lower.contains(phrase.as_str()), "{name}: {phrase:?}");
        }
        for p in &paths {
            assert!(!text.contains(p.as_str()), "{name}: {p:?}");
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
        .strip_prefix("OR")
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
        root.join("e2e/tests/docs_hook_scope_own_runs.rs"),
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
    assert!(is_requirement_id("OR4") && !is_requirement_id("ORT") && !is_requirement_id("OR"));
    assert!(
        std::path::Path::new(&repo_root().join(SPEC)).exists(),
        "the spec exists"
    );
}
