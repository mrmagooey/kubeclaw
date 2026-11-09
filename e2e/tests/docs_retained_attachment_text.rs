//! Docs gate for retained attachment text (docs/specs/2026-11-08-v2-retained-attachment-text.md section 11). No cluster: string presence in
//! the shipped docs and sources, whitespace-normalised.
use std::path::PathBuf;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().expect("e2e crate has a parent").to_path_buf()
}
fn read_norm(rel: &str) -> String {
    std::fs::read_to_string(root().join(rel))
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
fn the_author_guide_documents_the_retain_shape_the_opt_in_the_cap_and_the_read_back() {
    assert_mentions(
        "capability-author-guide.md",
        &read_norm("docs/capability-author-guide.md"),
        &[
            "`retain` (boolean, only for `on_attachment`; default false)",
            "hook_config retain is only allowed on kubeclaw.on_attachment, not {hook}",
            "**Retaining text for later turns.**",
            "Return `_meta[\"kubeclaw/retain\"]` as an array `[{\"index\": n, \"text\": \"...\"}]`",
            "without the opt-in the value is ignored",
            "At most 24000 characters are kept per attachment",
            "`\\n[… N chars not retained …]`",
            "each keeps its own part, in capability-name order",
            "A malformed value is ignored with a warning, never an error",
            "it counts against the 1 MiB response ceiling",
            "stops later reads of your text; it does not delete the stored text",
            "Text you return in `_meta[\"kubeclaw/retain\"]` is the exception: it is stored with the attachment.",
            "The hook results are not persisted with the conversation, except text you retain (see \"Retaining text for later turns\").",
            "Retaining works with consuming",
            "`{handle, text?}`",
            "`{status: \"retained_text\", original, retained_by, text}`",
            "`original` is `\"too_large\"`",
            "`\"unreadable\"`",
            "`\"available\"` (you passed `text: true`)",
            "`[retained by <capability>]`",
            "one of the same four reads per turn",
            "` — retained text available: call again with text: true`",
            "`retained_text_available: true`",
            "`no_retained_text: no text was retained for this attachment`",
            "each with `retained` (`true` when a capability retained text for it, otherwise `false`)",
            "Retaining is not coverage: for a document or audio file you must also inject non-blank text or return `kubeclaw/consumed: true`",
            "text a capability retained for its attachments is deleted with them",
        ],
    );
}

#[test]
fn the_server_and_channel_guides_carry_the_retain_member_and_the_exception() {
    assert_mentions(
        "capability-server-guide.md",
        &read_norm("docs/capability-server-guide.md"),
        &[
            "`_meta[\"kubeclaw/retain\"]` stores text with the attachment, only with `hook_config.retain`",
            "`retain` (boolean) is for `on_attachment` only",
            "text an `on_attachment` hook returns in `_meta[\"kubeclaw/retain\"]` is the exception, stored with the attachment",
            "`kubeclaw/read_attachment` results reach `on_tool_result` as a label, never the bytes; a `retained_text` result reaches it as the retained text",
        ],
    );
    assert_mentions(
        "channel-adapter-guide.md",
        &read_norm("docs/channel-adapter-guide.md"),
        &[
            "a capability that sets `hook_config.retain` can also have that text stored, so that a later turn reads it through `kubeclaw/read_attachment`",
            "later turns see just the `[attachment att_...: ...]` label",
        ],
    );
}

#[test]
fn install_admin_and_tool_docs_describe_the_opt_in_the_erase_lists_and_the_limits() {
    assert_mentions(
        "INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &[
            "### Retained attachment text",
            "`0065_retained_attachment_text.sql`",
            "which loses the retained text only",
            "`admin registry hook retain widened`",
            "At most 24000 characters are kept per attachment",
            "it also covers a fifth text read",
            "unless a capability retained text for it, in which case that text is returned",
            "the text capabilities retained for attachments",
            "**Retained attachment text** (`message_attachment.retained`",
            "hides its text from later reads and from `list_attachments` without deleting it",
            "text retained under an earlier send of the same file (retracting a later send leaves it)",
            "a read does not recheck the hook's `hook_scope` or the capability's invoke grant",
            "Group conversations share it as they share the bytes",
        ],
    );
    assert_mentions(
        "ADMIN-API.md",
        &read_norm("docs/ADMIN-API.md"),
        &[
            "`retain` (`on_attachment` only: store the text the hook returns",
            "`hook_config retain is only allowed on kubeclaw.on_attachment, not {hook}`",
            "`admin registry hook retain widened`",
        ],
    );
    assert_mentions(
        "tool-author-guide.md",
        &read_norm("docs/tool-author-guide.md"),
        &["`read_attachment` refuses items over 5 MiB (text a capability retained for the attachment is still returned)"],
    );
    assert_mentions(
        "scenario-gaps.md",
        &read_norm("docs/scenario-gaps.md"),
        &["Hook-derived text retained across turns ✔", "Closed (`docs/specs/2026-11-08-v2-retained-attachment-text.md`)"],
    );
    assert_mentions(
        "CHANGELOG.md",
        &read_norm("CHANGELOG.md"),
        &["Retained attachment text:", "migration `0065_retained_attachment_text.sql`", "register `retain` only after every coordinator runs this release"],
    );
    assert_mentions(
        "PROJECT-STATE.md",
        &read_norm("docs/PROJECT-STATE.md"),
        &[
            "### From retained attachment text",
            "A retraction of a resend does not remove text retained under an earlier send",
            "an `on_message_retracted` hook",
            "| Retained attachment text (`message_attachment.retained`",
        ],
    );
}

#[test]
fn six_older_specs_carry_the_amendment_where_they_say_hook_text_is_not_kept() {
    for spec in [
        "docs/specs/2026-10-23-v2-document-followups.md",
        "docs/specs/2026-10-22-v2-inbound-documents.md",
        "docs/specs/2026-10-19-v2-attachment-hook-contract.md",
        "docs/specs/2026-10-28-v2-attachment-handles.md",
        "docs/specs/2026-10-29-v2-small-interface-items.md",
        "docs/specs/2026-10-30-v2-conversation-context.md",
    ] {
        assert_mentions(spec, &read_norm(spec), &["Amended 2026-11-08", "2026-11-08-v2-retained-attachment-text.md"]);
    }
}

#[test]
fn the_source_carries_the_new_error_text_the_constants_and_the_hook_validation_text() {
    assert_mentions(
        "turn/attachment_tools.rs",
        &read_norm("crates/coordinator/src/turn/attachment_tools.rs"),
        &[
            "pub const NO_RETAINED_TEXT: &str = \"no_retained_text: no text was retained for this attachment\";",
            "const TEXT_AVAILABLE_SUFFIX: &str = \" — retained text available: call again with text: true\";",
            "\"retained_text_available\"",
        ],
    );
    assert_mentions(
        "turn/hooks.rs",
        &read_norm("crates/coordinator/src/turn/hooks.rs"),
        &["pub const RETAIN_META_KEY: &str = \"kubeclaw/retain\";", "pub const RETAIN_MAX_CHARS: usize = 24_000;"],
    );
    assert_mentions(
        "admin/validation.rs",
        &read_norm("crates/coordinator/src/admin/validation.rs"),
        &["hook_config retain is only allowed on {}, not {}"],
    );
}

#[test]
fn the_changelog_entry_is_under_0_1_0_and_the_gate_files_list_the_new_stem() {
    let log = read_norm("CHANGELOG.md");
    let at_entry = log.find("Retained attachment text:").expect("entry");
    let at_released = log.find("## [0.1.0]").expect("[0.1.0]");
    let at_unreleased = log.find("## [Unreleased]").expect("[Unreleased]");
    assert!(at_unreleased < at_released && at_released < at_entry, "the entry is under [0.1.0], not [Unreleased]");
    let gate = root().join("e2e").join("gate");
    let no_cluster = std::fs::read_to_string(gate.join("no-cluster.txt")).unwrap();
    assert!(no_cluster.lines().any(|l| l.trim() == "docs_retained_attachment_text"));
    let baseline = std::fs::read_to_string(gate.join("baseline-durations.txt")).unwrap();
    assert!(baseline.lines().any(|l| l.split_whitespace().nth(1) == Some("docs_retained_attachment_text")), "has a baseline line");
}
