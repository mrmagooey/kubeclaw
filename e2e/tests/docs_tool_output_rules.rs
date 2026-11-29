//! Docs gate for the tool output defences (foreground log cap and output rules). No cluster: string presence in the shipped docs,
//! whitespace-normalised.
use std::path::PathBuf;

fn read_norm(rel: &str) -> String {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("e2e crate has a parent")
        .to_path_buf();
    std::fs::read_to_string(root.join(rel))
        .unwrap_or_else(|e| panic!("reading {rel}: {e}"))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
fn assert_mentions(name: &str, doc: &str, needles: &[&str]) {
    let missing: Vec<&&str> = needles.iter().filter(|n| !doc.contains(**n)).collect();
    assert!(missing.is_empty(), "{name} does not mention: {missing:?}");
}

#[test]
fn admin_api_documents_tool_output_rules() {
    let doc = read_norm("docs/ADMIN-API.md");
    assert_mentions(
        "ADMIN-API.md",
        &doc,
        &[
            "Tool output rules",
            "admin:tool_output_rules",
            "invalid_rule",
            "too_many_rules",
            "result_filtered",
            "tool output withheld",
            "warnings",
            "`filtered` (`none`, `redacted` or `withheld`)",
            "under the same lock as the write",
            "[A-Za-z0-9_]",
            "(?-u:\\w)",
            "DELETE always works",
        ],
    );
}

#[test]
fn install_documents_output_defences() {
    let doc = read_norm("docs/INSTALL.md");
    assert_mentions(
        "INSTALL.md",
        &doc,
        &[
            "Tool output defences",
            "KUBECLAW_TOOL_OUTPUT_MAX_BYTES",
            "KUBECLAW_TOOL_OUTPUT_SCAN_BUDGET_MS",
            "containerLogMaxSize",
            "rules first",
            "guards see redacted text",
            "foreground Job logs have their own cap",
            "Rules are applied by core and are not guards",
            "carries no rule names",
            "KUBECLAW_METRICS_BIND",
            "is unauthenticated",
            "kubeclaw_tool_output_rule_hits_total",
            "only the action",
            "`tool_output_rule:<name>`",
            "[A-Za-z0-9_]",
            "(?-u:\\w)",
            "progress_note",
        ],
    );
    assert!(
        !doc.contains("rule names appear in /metrics") && !doc.contains("metrics listener carries rule names"),
        "INSTALL.md must not say that /metrics carries rule names"
    );
}

#[test]
fn author_guides_mention_the_filter_and_cap() {
    for rel in ["docs/tool-author-guide.md", "docs/capability-author-guide.md"] {
        assert_mentions(
            rel,
            &read_norm(rel),
            &[
                "output rules",
                "may be filtered",
                "KUBECLAW_TOOL_OUTPUT_MAX_BYTES",
                "tool output too large",
                "tool output withheld",
            ],
        );
    }
}

#[test]
fn changelog_has_the_behaviour_change() {
    assert_mentions(
        "CHANGELOG.md",
        &read_norm("CHANGELOG.md"),
        &[
            "tool output too large",
            "KUBECLAW_TOOL_OUTPUT_MAX_BYTES",
            "Behaviour change",
            "containerLogMaxSize",
            "0088",
        ],
    );
}

#[test]
fn project_state_has_risks_398_to_404() {
    let doc = read_norm("docs/PROJECT-STATE.md");
    let risks: [&str; 7] = [
        "398. Files and binary content are not scanned. Text resource blocks (a `resource` with `text`) are scanned like text blocks, and so are a `resource_link`'s `uri`, `title` and `name`; images, audio, documents, blob (binary) resources, attachments and a task's spilled output file are never matched; `rich: drop` can remove a rule-matched result's non-text blocks but a result with only non-text blocks never matches. The spilled file itself and its attachment bytes are never scanned; only the up-to-16 000-character preview that delivery gives the model is filtered, so the model can still be given the rest of the file through a tool that reads it. A capability task whose row has no `origin_tool` is filtered only by `*` rules. A secret split across two text blocks is not matched.",
        "399. Rules are not retroactive. A rule applies to results produced after the snapshot refresh (at most 5 s after a write on another replica); stored results, conversation history, delivered task results and activity buffers keep what they held.",
        "400. Guards never see redacted spans, and matching is literal. `on_tool_result` guards see the result after the rules; a guard `replace` text is filtered again before it is applied, at `finish_call` and at delivery. A match never spans two text blocks, nothing is normalised or decoded, and a tool that encodes, splits or paraphrases a secret defeats a rule.",
        "401. Capability notices, service-mode `/mcp` calls, gateway downloads and model replies are unchanged. Rules apply to tool results that reach a model or a task row; they are not applied to capability-authored notices (including a capability's `progress_note` text, which is not filtered), to `/mcp` service-mode responses, to blobs downloaded through the gateway or to the model's own replies (use `on_turn_reply` guards).",
        "402. The foreground cap is a coordinator-side ceiling under the kubelet's. A cap above the kubelet `containerLogMaxSize` (default 10 MiB) cannot be enforced for logs the kubelet already rotated; the background path keeps its own fixed 8 MiB cap and does not follow `KUBECLAW_TOOL_OUTPUT_MAX_BYTES`; tools whose output legitimately exceeded the cap now fail.",
        "403. Matcher values are stored and shown in plaintext. A literal rule may be a secret; any reader of `admin:tool_output_rules` (and `admin:*`) and the database sees it. Audit rows carry rule names, never matcher values or matched text; metrics carry no rule names (the hit counter is labelled by action only, and per-rule hits are read through the authenticated admin API); logs carry no matcher values.",
        "404. Fail-closed means availability cost. A scan overrun, an expansion past the growth bound or an uncompilable stored rule withholds results; a slow rule set can withhold large results until fixed; replicas converge within 5 s of a write.",
    ];
    let plain = doc.replace("**", "");
    for r in risks {
        let n = r.split('.').next().unwrap();
        assert!(
            doc.contains(&format!("{n}. **")),
            "docs/PROJECT-STATE.md has no risk entry numbered {n}"
        );
        assert!(plain.contains(r), "docs/PROJECT-STATE.md lacks risk: {r}");
    }
}

#[test]
fn docs_never_say_metrics_carry_rule_names() {
    // Ruling P1: /metrics is unauthenticated, so no metric carries a rule name. The correct wording ("metrics carry no rule names")
    // has "no" between the words and does not match.
    for rel in ["docs/INSTALL.md", "docs/PROJECT-STATE.md", "docs/ADMIN-API.md"] {
        let doc = read_norm(rel).to_lowercase();
        for sentence in doc.split(['.', ';']) {
            assert!(
                !(sentence.contains("metrics carry rule names") || sentence.contains("metrics and logs carry rule names")),
                "{rel} says metrics carry rule names: {sentence}"
            );
        }
    }
}
