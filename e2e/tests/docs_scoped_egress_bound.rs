//! Docs gate for the scoped egress bound (docs/specs/2026-12-27-v2-scoped-egress-bound.md, SE1 to SE16, mainly SE2, SE3, SE7, SE9,
//! SE11, SE14 and SE15): INSTALL's variable row, the allow-list paragraph with its recipe, the scopes-section row, bullet and table,
//! the subagents sentence and the upgrade note, the capability author guide, the admin API sentence, the kustomization comment, the
//! task target scope spec's cross-reference, the changelog, PROJECT-STATE (status row, "Current numbers", risks 550, 561 and 598),
//! the doc test list and the gate list, the refusal texts and the startup warnings compared with the source, and the words the public
//! docs avoid. No cluster: string presence in the shipped docs, whitespace-normalised.
mod support_docs;
use support_docs::{
    assert_mentions, assert_table_row, highest_risk, normalise, read_norm, read_raw,
};

const INSTALL: &str = "docs/INSTALL.md";
const GUIDE: &str = "docs/capability-author-guide.md";
const ADMIN: &str = "docs/ADMIN-API.md";
const STATE: &str = "docs/PROJECT-STATE.md";
const KUSTOMIZATION: &str = "deploy/components/task-network-policies/kustomization.yaml";
const TS_SPEC: &str = "docs/specs/2026-12-24-v2-task-target-scope.md";
const VAR: &str = "KUBECLAW_TASK_NETWORK_POLICY_ALLOW_CIDRS";

const EXACT_NAME: &str = "In a run under a target scope a capability tool is offered only when the profile's `tools` names it exactly (`<capability>__<tool>`); `*` and `<capability>__*` do not select it.";
const START_TEXT: &str =
    "cidr target <net> is not inside a range the operator allows for task scopes";
const CALL_TEXT: &str = "The task's target scope no longer fits the operator's network rules; the tool was not started.";
const WARNING_TEXT: &str = "KUBECLAW_TASK_NETWORK_POLICIES is on and KUBECLAW_TASK_NETWORK_POLICY_ALLOW_CIDRS is empty: every cidr target of a task scope is refused until you list the ranges a scope may name";
const INSIDE_DENY_HEAD: &str = "lies inside the denied range";
const INSIDE_DENY_TAIL: &str = "a scope can never name it";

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

fn line_starting<'a>(raw: &'a str, prefix: &str) -> &'a str {
    raw.lines()
        .find(|l| l.starts_with(prefix))
        .unwrap_or_else(|| panic!("no line starting {prefix:?}"))
}

fn install_paragraph(raw: &str) -> &str {
    between(
        raw,
        "**The allow-list bounds what a scope may name.**",
        "\n**How a policy is applied.**",
    )
}

fn install_variable_row(raw: &str) -> &str {
    line_starting(raw, &format!("| `{VAR}` |"))
}

fn install_scopes_section(raw: &str) -> &str {
    between(
        raw,
        "\n## Task target scopes\n",
        "\n## Per-task network policies\n",
    )
}

fn install_policies_section(raw: &str) -> &str {
    between(
        raw,
        "\n## Per-task network policies\n",
        "\n## Operating subagents\n",
    )
}

fn install_subagents_profile_paragraph(raw: &str) -> &str {
    let at = raw
        .find("\n## Operating subagents\n")
        .expect("Operating subagents");
    let rest = &raw[at..];
    let from = rest
        .find("A tool is offered only when the user holds at least one `agent:<name>`")
        .expect("the profile paragraph");
    let rest = &rest[from..];
    &rest[..rest.find("\n\n").unwrap_or(rest.len())]
}

fn upgrade_note(raw: &str) -> &str {
    between(raw, "\n7b. **Scoped egress and scoped runs.**", "\n8. ")
}

fn guide_scope_paragraph(raw: &str) -> &str {
    between(
        raw,
        "**The target scope.** A scope confines",
        "\n### Read, wait",
    )
}

fn guide_ceiling_paragraph(raw: &str) -> &str {
    between(
        raw,
        "`uses.agents.profile` is the profile name;",
        "\n### Reach",
    )
}

fn guide_checklist_line(raw: &str) -> &str {
    line_starting(raw, "15. **Select your callee's tools by exact name.**")
}

fn guide_limits_bullet(raw: &str) -> &str {
    line_starting(raw, "- **Limits that matter to an engine.**")
}

fn admin_tools_line(raw: &str) -> &str {
    line_starting(raw, "below the profile's effective max output tokens")
}

fn changelog_entries(log: &str) -> (String, String, String) {
    let changed = between(log, "\n### Changed\n", "\n### Fixed\n");
    let security = between(log, "\n### Security\n", "\n## [0.1.0]");
    let policies = line_starting(
        changed,
        "- Operator change (behaviour, per-task network policies):",
    );
    let runs = line_starting(
        changed,
        "- Operator change (behaviour, all installs with scoped runs):",
    );
    let sec = line_starting(
        security,
        "- A task target scope's `cidr` targets are bounded by an operator allow-list",
    );
    (policies.to_string(), runs.to_string(), sec.to_string())
}

fn new_text() -> Vec<(&'static str, String)> {
    let install = read_raw(INSTALL);
    let guide = read_raw(GUIDE);
    let state = read_raw(STATE);
    let log = read_raw("CHANGELOG.md");
    let (policies, runs, sec) = changelog_entries(&log);
    let scopes = install_scopes_section(&install);
    let bullet = between(
        scopes,
        "- **Capability tools in a scoped run.**",
        "\n- A scope is set once",
    );
    let mut risks = String::new();
    for n in [550, 561, 598] {
        risks.push_str(&risk_line(&state, n));
        risks.push('\n');
    }
    vec![
        (
            "install variable row",
            install_variable_row(&install).to_string(),
        ),
        ("install paragraph", install_paragraph(&install).to_string()),
        ("install scopes bullet", bullet.to_string()),
        (
            "install subagents",
            install_subagents_profile_paragraph(&install).to_string(),
        ),
        ("install upgrade note", upgrade_note(&install).to_string()),
        ("guide scope", guide_scope_paragraph(&guide).to_string()),
        ("guide ceiling", guide_ceiling_paragraph(&guide).to_string()),
        ("guide checklist", guide_checklist_line(&guide).to_string()),
        ("guide limits", guide_limits_bullet(&guide).to_string()),
        ("admin api", admin_tools_line(&read_raw(ADMIN)).to_string()),
        (
            "status row",
            line_starting(
                &state,
                "| **Scoped egress bounded by an operator allow-list (scoped egress bound)** |",
            )
            .to_string(),
        ),
        (
            "numbers bullet",
            line_starting(
                &state,
                "- **Scoped egress bounded by an operator allow-list",
            )
            .to_string(),
        ),
        ("risks", risks),
        ("changelog", format!("{policies}\n{runs}\n{sec}")),
        ("kustomization", read_raw(KUSTOMIZATION)),
    ]
}

/// The text of the first double-quoted Rust string constant after `marker` in a source file (adjacent literals are not joined).
fn quoted_after(src: &str, marker: &str) -> String {
    let at = src.find(marker).unwrap_or_else(|| panic!("no {marker:?}"));
    let rest = &src[at..];
    let open = rest.find('"').expect("string start") + 1;
    let close = open + rest[open..].find('"').expect("string end");
    rest[open..close].to_string()
}

#[test]
fn the_variable_row_states_the_default_and_the_meaning() {
    let raw = read_raw(INSTALL);
    let row = normalise(install_variable_row(&raw));
    assert_table_row(INSTALL, &raw, &format!("| `{VAR}` | unset (empty) |"));
    assert_mentions(
        "install variable row",
        &row,
        &[
            "Comma-separated IPv4 or IPv6 CIDRs, at most 64, each a network address; anything else aborts startup, with the gate off too.",
            "With `KUBECLAW_TASK_NETWORK_POLICIES=true` a task scope's `cidr` target must equal or lie inside a listed range; empty (the default) refuses every `cidr` target.",
            "`host` targets are unaffected.",
            "The coordinator logs a warning at startup when the gate is on and the list is empty, and another for each listed range that lies inside a denied range",
            "See \"Per-task network policies\".",
        ],
    );
    let metric = normalise(line_starting(
        &raw,
        "| `kubeclaw_scoped_calls_refused_total{reason}` |",
    ));
    assert!(
        metric.contains("`target_denied` (a `cidr` target is inside the operator's deny ranges or outside its allow-list;"),
        "the metric row says target_denied also counts a target outside the allow-list"
    );
    let gate = line_starting(&raw, "| `KUBECLAW_TASK_NETWORK_POLICIES` |");
    assert!(
        normalise(gate).contains(&format!("`{VAR}` to accept any `cidr` target")),
        "the gate row names the allow-list"
    );
}

#[test]
fn the_per_task_policy_section_carries_the_paragraph_and_the_recipe() {
    let raw = read_raw(INSTALL);
    let para = normalise(install_paragraph(&raw));
    assert_mentions(
        "install paragraph",
        &para,
        &[
            &format!("`{VAR}` is a comma-separated list of IPv4 or IPv6 CIDRs, at most 64"),
            "the default, an empty list, accepts none",
            "a capability writes its own scope and the broker's floor for a `cidr` target is only a /8",
            "`host` targets are not checked",
            "The deny check keeps its meaning and runs first",
            START_TEXT,
            CALL_TEXT,
            "`target_denied`",
            "a scope with a `cidr` target is refused there even if the run would use only broker tools",
            "deletes, within one interval, the policy of a running engagement that the list no longer covers",
            "With the gate off nothing applies",
            WARNING_TEXT,
            "it is a warning, not an error",
            INSIDE_DENY_HEAD,
            INSIDE_DENY_TAIL,
            "roll the coordinators together",
            "PROJECT-STATE risk 598",
        ],
    );
    for line in [
        "KUBECLAW_TASK_NETWORK_POLICIES=true",
        "KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS=10.0.0.0/8,172.16.0.0/12,192.168.0.0/16   # your pod, service, node and API server ranges",
        "KUBECLAW_TASK_NETWORK_POLICY_ALLOW_CIDRS=198.51.100.0/24,203.0.113.0/24            # what an engagement may name",
    ] {
        assert!(
            install_paragraph(&raw).contains(line),
            "the recipe block lacks {line:?}"
        );
    }
    let section = normalise(install_policies_section(&raw));
    assert_mentions(
        "install per-task policies",
        &section,
        &[
            "Three variables control it",
            "The allow-list is checked before the ensure, on every build",
            "also when a warm pod is started; a warm pod that a later call reuses never re-runs the check, and the sweep stops its row when the list no longer covers the scope",
            "or no longer inside the allow-list, after stopping",
            "During a rolling restart with a changed deny list or allow-list",
            "a replica with a narrower allow-list deletes a policy another replica ensured",
            "and the allow-list with the ranges a scope may name",
        ],
    );
}

#[test]
fn the_scopes_section_and_the_subagents_section_state_the_exact_name_rule() {
    let raw = read_raw(INSTALL);
    let scopes = normalise(install_scopes_section(&raw));
    assert_mentions(
        "install scopes",
        &scopes,
        &[
            "With per-task network policies on, a `cidr` target outside the operator's allow-list is also refused",
            START_TEXT,
            "- **Capability tools in a scoped run.**",
            EXACT_NAME,
            "Registry tools selected by `*` stay",
            "A failed scope lookup refuses the admission of a nested run, and counts as scoped at a restart.",
            "| unscoped | `echo__echo`, `echo__fetch` |",
            "| scoped, `tools: [\"*\"]` or `[\"echo__*\"]` | none |",
            "| scoped, `tools: [\"echo__echo\"]` | `echo__echo` |",
            "| scoped, `tools: [\"echo__echo\"]`, manifest ceiling `[\"echo__*\"]` | `echo__echo` |",
            "| scoped, `tools: [\"echo__*\"]`, manifest ceiling `[\"echo__echo\"]` | none (the profile must name it) |",
            "a running run keeps its tools until it restarts",
        ],
    );
    let subagents = normalise(install_subagents_profile_paragraph(&raw));
    assert!(
        subagents.contains(EXACT_NAME),
        "the subagents paragraph lacks the sentence"
    );
}

#[test]
fn the_porting_references_point_at_the_warm_sandbox_item() {
    let guide = read_raw(GUIDE);
    assert!(
        line_starting(&guide, "14. **For an engine that runs shell commands")
            .contains("task-scoped warm sandbox"),
        "item 14 is the warm sandbox item"
    );
    let norm = normalise(&guide);
    assert_mentions(
        "guide references",
        &norm,
        &[
            "([porting checklist, item 14](#checklist))",
            "on a task volume; checklist item 14 above)",
        ],
    );
    let install = normalise(install_paragraph(&read_raw(INSTALL)));
    assert!(
        install.contains("(at a call and when a warm pod is started), at the run start, and by the sweep; a warm pod that a later call reuses is not re-checked, and the sweep covers it"),
        "the paragraph says started, not reused"
    );
}

#[test]
fn the_upgrade_note_says_to_list_the_ranges_first() {
    let raw = read_raw(INSTALL);
    let note = normalise(upgrade_note(&raw));
    assert_mentions(
        "install upgrade note",
        &note,
        &[
            &format!("Before enabling or upgrading with `KUBECLAW_TASK_NETWORK_POLICIES=true`, set `{VAR}` to the ranges your capabilities' scopes name; with it empty every `cidr` target is refused."),
            "An older coordinator ignores the variable, so it can be set first.",
            "After the upgrade, a profile used by scoped runs must name capability tools exactly (`<capability>__<tool>`).",
        ],
    );
}

#[test]
fn the_author_guide_and_the_admin_api_say_the_same() {
    let guide = read_raw(GUIDE);
    let scope = normalise(guide_scope_paragraph(&guide));
    assert_mentions(
        "guide 5q",
        &scope,
        &[
            &format!("`{VAR}`, empty by default, which refuses every `cidr` target"),
            "`400 target_scope_invalid: cidr target <net> is not inside a range the operator allows for task scopes`",
            EXACT_NAME,
            "the `tools` ceiling of your `uses.agents` entry alone does not select it",
        ],
    );
    let ceiling = normalise(guide_ceiling_paragraph(&guide));
    assert_mentions(
        "guide ceiling",
        &ceiling,
        &["in a run under a target scope the profile's own `tools` must name a capability tool exactly"],
    );
    let line = normalise(guide_checklist_line(&guide));
    assert_mentions(
        "guide checklist",
        &line,
        &[EXACT_NAME, "`echo__fetch`, not `echo__*`"],
    );
    let limits = normalise(guide_limits_bullet(&guide));
    assert_mentions(
        "guide limits",
        &limits,
        &[
            "a `cidr` target must lie inside the operator's allow-list",
            "a capability tool is offered to a scoped run only when the profile names it exactly",
        ],
    );
    let admin = normalise(admin_tools_line(&read_raw(ADMIN)));
    assert!(
        admin.contains(EXACT_NAME),
        "the admin API lacks the sentence"
    );
}

#[test]
fn the_kustomization_comment_and_the_spec_cross_reference() {
    let uncommented: String = read_raw(KUSTOMIZATION)
        .lines()
        .map(|l| l.trim_start_matches('#'))
        .collect::<Vec<_>>()
        .join("\n");
    let comment = normalise(&uncommented);
    assert_mentions(
        KUSTOMIZATION,
        &comment,
        &[
            &format!("KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS and {VAR} on the coordinator"),
            "An empty allow list refuses every `cidr` target of a task scope",
        ],
    );
    let spec = read_norm(TS_SPEC);
    assert_mentions(
        TS_SPEC,
        &spec,
        &[
            &format!("Amended by `docs/specs/2026-12-27-v2-scoped-egress-bound.md` (TS33, TS34: a `cidr` target must also lie inside `{VAR}`; the scope can narrow at layer 3 too)."),
            "- `docs/specs/2026-12-27-v2-scoped-egress-bound.md` (TS33, TS34): with the gate on a `cidr` target must also lie inside the operator's allow-list",
        ],
    );
}

#[test]
fn the_changelog_has_the_security_and_the_changed_entries() {
    let log = read_raw("CHANGELOG.md");
    let (policies, runs, sec) = changelog_entries(&log);
    assert_mentions(
        "changelog changed",
        &normalise(&policies),
        &[
            &format!("`{VAR}` (comma-separated CIDRs, at most 64, default empty)"),
            "with the default empty list every `cidr` target is refused",
            "`400 target_scope_invalid: cidr target <net> is not inside a range the operator allows for task scopes` at the start, `target_denied` at a call",
            "the sweep deletes the policy of a running engagement that the list no longer covers",
            "logs a startup warning when the gate is on and the list is empty",
            "`host` targets are unaffected",
            "list the ranges before upgrading",
        ],
    );
    assert_mentions(
        "changelog changed",
        &normalise(&runs),
        &[
            "in a run under a target scope a capability tool is offered only when the profile's `tools` list names it exactly (`<capability>__<tool>`)",
            "Unscoped runs are unchanged. A running run keeps its tools until it restarts.",
        ],
    );
    assert_mentions(
        "changelog security",
        &normalise(&sec),
        &[
            "bounded by an operator allow-list when per-task network policies are on",
            "(PROJECT-STATE risk 561 reworded, risk 598)",
            "`*` and `<capability>__*` handed the run's model every tool of the capability",
            "(risk 550 reworded)",
        ],
    );
}

#[test]
fn project_state_has_the_row_the_bullet_and_the_risks() {
    let raw = read_raw(STATE);
    for n in [550, 561] {
        let line = risk_line(&raw, n);
        assert!(line.contains("risk 598"), "risk {n} names risk 598: {line}");
    }
    assert!(
        normalise(&risk_line(&raw, 561)).contains(&format!("`{VAR}` (default: nothing)")),
        "risk 561 names the variable"
    );
    let r598 = normalise(&risk_line(&raw, 598));
    assert_mentions(
        "risk 598",
        &r598,
        &[
            "(scoped egress bound)",
            "Naming a capability tool exactly in a scoped profile, and listing a range in the allow-list, are the operator's acceptances",
            &format!("A range in `{VAR}` lets any capability whose `uses.agents` lists a profile tool start runs"),
            "outside the run's scope",
            "list the narrowest ranges, name only the capability tools an engagement needs",
            "`target_denied` and `target_scope_invalid`",
        ],
    );
    assert!(
        highest_risk(&raw) >= 598,
        "the highest accepted risk is at least 598"
    );
    assert_table_row(
        STATE,
        &raw,
        "| **Scoped egress bounded by an operator allow-list (scoped egress bound)** |",
    );
    let state = read_norm(STATE);
    assert_mentions(
        STATE,
        &state,
        &[
            "docs/specs/2026-12-27-v2-scoped-egress-bound.md",
            "no migration; one new environment variable (`KUBECLAW_TASK_NETWORK_POLICY_ALLOW_CIDRS`, default empty); one startup warning",
            "no metric (the `target_denied` reason is reused), no RBAC rule, no manifest member and no chart value",
            "highest accepted risk 598 (next is 599)",
            "a failed scope lookup refuses the admission of a nested run and counts as scoped only at a restart, which only narrows",
            "a scoped warm pod that a later call reuses never re-runs the deny, allow-list and ensure checks",
        ],
    );
}

#[test]
fn doc_tests_and_the_gate_list_name_the_file() {
    let doc_tests = read_norm("docs/DOC-TESTS.md");
    assert_mentions(
        "docs/DOC-TESTS.md",
        &doc_tests,
        &["`docs_scoped_egress_bound.rs`", "risk 598"],
    );
    let gate = read_raw("e2e/gate/no-cluster.txt");
    assert!(
        gate.lines().any(|l| l.trim() == "docs_scoped_egress_bound"),
        "docs_scoped_egress_bound is a no-cluster file"
    );
}

#[test]
fn the_texts_in_the_docs_are_the_ones_the_source_has() {
    let runs = read_raw("crates/coordinator/src/gateway/agent_runs.rs");
    let start = quoted_after(&runs, "const TARGET_NOT_ALLOWED_TEXT");
    assert_eq!(start.replace("{}", "<net>"), START_TEXT);
    let scope = read_raw("crates/coordinator/src/turn/scope.rs");
    let call = quoted_after(&scope, "SCOPE_TARGET_DENIED_REFUSAL");
    assert_eq!(call, CALL_TEXT);
    let config = read_raw("crates/coordinator/src/config.rs");
    let warning = quoted_after(&config, "pub const ALLOW_LIST_EMPTY_WARNING");
    assert_eq!(warning, WARNING_TEXT);
    // The second warning is a format string; the fixed parts are compared.
    assert!(
        config.contains(&format!(
            "{VAR} entry {{a}} {INSIDE_DENY_HEAD} {{d}}: {INSIDE_DENY_TAIL}"
        )),
        "the inside-a-deny-range warning text changed"
    );
    for doc in [INSTALL, STATE, "CHANGELOG.md", GUIDE] {
        let norm = read_norm(doc);
        assert!(
            norm.contains(&start.replace("{}", "<net>")),
            "{doc} lacks the start refusal text"
        );
    }
    for doc in [INSTALL, GUIDE] {
        assert!(
            read_norm(doc).contains(&call),
            "{doc} lacks the call-time refusal text"
        );
    }
    assert!(
        read_norm(INSTALL).contains(&warning),
        "INSTALL lacks the startup warning"
    );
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
    let branch = joined(&["fix/", "scoped"]);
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
            // The requirement ids of the spec stay in the spec and this file.
            let digits = token.strip_prefix("SE");
            assert!(
                !digits.is_some_and(|d| !d.is_empty() && d.bytes().all(|x| x.is_ascii_digit())),
                "{name} carries the requirement id {token:?}"
            );
        }
    }
}

#[test]
fn no_shipped_doc_carries_a_requirement_id() {
    for doc in [
        INSTALL,
        GUIDE,
        ADMIN,
        STATE,
        "CHANGELOG.md",
        "docs/DOC-TESTS.md",
        KUSTOMIZATION,
    ] {
        let raw = read_raw(doc);
        for t in raw.split(|c: char| !c.is_ascii_alphanumeric()) {
            let digits = t.strip_prefix("SE");
            assert!(
                !digits.is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())),
                "{doc} carries the requirement id {t:?}"
            );
        }
    }
}
