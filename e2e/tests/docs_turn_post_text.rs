//! Docs gate for the `on_turn_post` arguments and `include_text` opt-in. No cluster: string presence in the shipped docs,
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

const NEW_ERROR: &str =
    "hook_config include_text is only allowed on kubeclaw.on_turn_pre, kubeclaw.on_turn_reply and kubeclaw.on_turn_post, not {hook}";

#[test]
fn guides_document_the_on_turn_post_arguments_and_the_new_error_text() {
    for file in ["docs/capability-server-guide.md", "docs/capability-author-guide.md"] {
        let doc = read_norm(file);
        assert_mentions(file, &doc, &["outcome", "reply", "\"completed\"", "\"cancelled\"", "include_text", NEW_ERROR]);
        assert!(!doc.contains("only allowed on kubeclaw.on_turn_pre, not"), "{file} still has the old error text");
    }
    let guide = read_norm("docs/capability-server-guide.md");
    assert_mentions(
        "capability-server-guide.md row",
        &guide,
        &[
            "| `kubeclaw.on_turn_post` | after the reply was sent | `{\"turn_kind\": ",
            "\"outcome\": \"completed\" or \"refused\" or \"failed\" or \"cancelled\"}",
        ],
    );
    assert!(!guide.contains("| after the reply was sent | `{}` |"), "the old `{{}}` on_turn_post row is still there");
    assert_mentions(
        "capability-server-guide.md",
        &guide,
        &["no tool calls or tool results are sent", "may quote or summarise tool output", "on_principal_erased"],
    );
    assert_mentions(
        "capability-author-guide.md",
        &read_norm("docs/capability-author-guide.md"),
        &["Learning from turns", "present only when `outcome` is `completed`", "may quote tool output"],
    );
}

#[test]
fn install_documents_what_capabilities_can_see() {
    assert_mentions(
        "INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &["What capabilities can see of a turn", "adds `text` and `reply`", "No tool calls or tool results are sent"],
    );
}

#[test]
fn changelog_records_the_feature_and_the_upgrade_note() {
    assert_mentions(
        "CHANGELOG.md",
        &read_norm("CHANGELOG.md"),
        &[
            "`kubeclaw/on_turn_post` arguments",
            "`reply`",
            "was called with `{}` and is now called with `turn_kind` and `outcome`",
            "fails the call (the hook fails open, with a WARN per turn)",
        ],
    );
}
