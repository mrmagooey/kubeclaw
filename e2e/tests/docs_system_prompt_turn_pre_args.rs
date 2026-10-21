//! Docs gate for the operator system prompt and the `on_turn_pre` arguments. No cluster: string presence in the shipped docs,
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
fn install_documents_the_system_prompt() {
    assert_mentions(
        "INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &[
            "KUBECLAW_DEFAULT_SYSTEM_PROMPT",
            "at most `32768` bytes",
            "stops the coordinator at startup",
            "a `PUT` without `system_prompt` clears it",
            "instance prompt, else the deployment default, else none",
            "operator configuration, not a secret",
            "Never put credentials in it",
        ],
    );
}

#[test]
fn guides_document_the_on_turn_pre_arguments_and_include_text() {
    for file in ["docs/capability-server-guide.md", "docs/capability-author-guide.md"] {
        assert_mentions(
            file,
            &read_norm(file),
            &[
                "turn_kind",
                "\"inbound\"",
                "\"scheduled\"",
                "\"task_result\"",
                "first_turn",
                "include_text",
                "hook_config include_text is only allowed on",
            ],
        );
    }
    assert_mentions(
        "capability-author-guide.md",
        &read_norm("docs/capability-author-guide.md"),
        &["Retrieval before the model", "not stored"],
    );
}

#[test]
fn changelog_records_the_feature_and_the_upgrade_notes() {
    assert_mentions(
        "CHANGELOG.md",
        &read_norm("CHANGELOG.md"),
        &[
            "`KUBECLAW_DEFAULT_SYSTEM_PROMPT`",
            "`include_text`",
            "a channel-instance `PUT` without `system_prompt` clears it",
        ],
    );
}
