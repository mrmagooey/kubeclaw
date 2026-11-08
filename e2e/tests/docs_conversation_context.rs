//! Docs gate for conversation context (docs/specs/2026-10-30-v2-conversation-context.md section 15). No cluster: string presence in
//! the shipped docs, whitespace-normalised.
use std::path::PathBuf;

fn read_norm(rel: &str) -> String {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().expect("e2e crate has a parent").to_path_buf();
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
fn author_guide_documents_the_claim_and_the_retraction_limit() {
    let doc = read_norm("docs/capability-author-guide.md");
    assert_mentions(
        "capability-author-guide.md",
        &doc,
        &[
            "`conversation_kind`: boolean.",
            "| `conversation_kind` | string | Present only if you declared it",
            "and `conversation_kind: Option<String>`",
            "### Direct or group: `conversation_kind`",
            "Treat any value other than `\"direct\"` as `\"group\"`",
            "never goes back to direct",
            "A lying adapter can make a group read `\"direct\"`",
            "`kubeclaw.on_task_complete` always reads `\"group\"`",
            "**A retraction is not propagated to you.**",
            "there is no retraction hook",
        ],
    );
    // the new subsection sits inside 5c, before "How far to trust a group", and 5j comes after 5c
    let at_kind = doc.find("### Direct or group: `conversation_kind`").expect("kind subsection");
    let at_trust = doc.find("### How far to trust a group").expect("trust subsection");
    let at_5j = doc.find("## 5j. What KubeClaw does not do for you").expect("5j");
    assert!(at_kind < at_trust && at_trust < at_5j, "subsection order");
}

#[test]
fn adapter_guide_documents_the_frame_the_feature_and_the_limits() {
    let doc = read_norm("docs/channel-adapter-guide.md");
    assert_mentions(
        "channel-adapter-guide.md",
        &doc,
        &[
            "| `retractions` | send `MessageRetracted`",
            "### Retracting a message (`MessageRetracted`)",
            "sends nothing back",
            "remembers the retraction for 24 hours",
            "`retraction_ignored`",
            "an id over 256 bytes",
            "so do not reuse ids",
            "`retraction_is_well_formed`",
            "**`conversation_kind` also reaches capabilities.**",
            "reads `\"group\"` for good",
            "**Retraction versus `Redact`.**",
            "### Retracted messages",
            "Say so to users who ask for Signal-grade deletion",
            "- **Retractions: read section 3.**",
        ],
    );
    let at_ret = doc.find("### Retracting a message (`MessageRetracted`)").expect("section 3 subsection");
    let at_4 = doc.find("## 4. Inbound attachments").expect("section 4");
    assert!(at_ret < at_4, "the frame is documented in section 3");
    let at_retracted = doc.find("### Retracted messages").expect("section 15 subsection");
    let at_del = doc.find("### Deleting a conversation").expect("deleting");
    assert!(at_retracted < at_del, "retracted messages precede deletion in section 15");
}

#[test]
fn install_scenario_gaps_state_and_changelog_record_the_change() {
    assert_mentions("INSTALL.md", &read_norm("docs/INSTALL.md"), &["also what a capability's `conversation_kind` claim reports"]);
    assert_mentions(
        "scenario-gaps.md",
        &read_norm("docs/scenario-gaps.md"),
        &[
            "delivered: conversation context",
            "Retraction delivered (`MessageRetracted`, best effort)",
            "(delivered) `conversation_kind` identity claim",
        ],
    );
    assert_mentions(
        "PROJECT-STATE.md",
        &read_norm("docs/PROJECT-STATE.md"),
        &[
            "### From conversation context,",
            "`on_message_retracted` notification hook",
            "A retraction arriving more than 24 h before its message is stored is lost",
        ],
    );
    assert_mentions(
        "CHANGELOG.md",
        &read_norm("CHANGELOG.md"),
        &["Conversation context: `conversation_kind`", "`ChannelMsg.message_retracted` (field 6)", "`Features.retractions` (field 11)"],
    );
}
