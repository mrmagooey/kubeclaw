//! Docs gate for the inbound-document follow-ups (native delivery, per-document coverage, size errors). No cluster: string
//! presence in the shipped docs, whitespace-normalised, plus the stale phrases that must be gone.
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

const TOO_LARGE_FOR_MODEL: &str = "the documents in this message are too large for the model to read directly; send a smaller document, or ask the operator to enable a capability that extracts them";
const ATTACHMENTS_TOO_LARGE: &str = "the attachments in this message are too large to send to a capability together; send them in separate messages";

#[test]
fn the_author_guide_documents_native_delivery_per_document_coverage_and_the_size_errors() {
    let doc = read_norm("docs/capability-author-guide.md");
    assert_mentions(
        "capability-author-guide.md",
        &doc,
        &[
            "Coverage is per document",
            "One capability's non-blank text covers every document that capability was sent",
            "return empty or blank text for attachments you did not handle",
            "goes to the model in the provider's own format",
            "`application/pdf`, `text/plain`, `text/markdown`, `text/csv` and `application/json`",
            "the Office types are never sent natively",
            "A native document is sent for the current turn only",
            "a PDF or text document that no hook covers used to be refused and never reached the model provider; it is now sent to the provider",
            "`on_attachment` hook whose `mime` filter covers the type",
            "a quarter of the context window less 2048 tokens",
            "one token per 3 bytes",
            "50 tokens per KiB",
            "20 MiB of base64",
            "invalid UTF-8 bytes become replacement characters",
            "a PDF over 100 pages is rejected by the provider and the turn ends with the generic error",
            "drops it from the rest of that turn",
            TOO_LARGE_FOR_MODEL,
            ATTACHMENTS_TOO_LARGE,
        ],
    );
    for stale in [
        "Coverage is per kind, not per item",
        "The model never sees document bytes from the coordinator",
    ] {
        assert!(!doc.contains(stale), "capability-author-guide.md still says: {stale}");
    }
}

#[test]
fn the_server_guide_and_channel_guide_describe_native_delivery() {
    assert_mentions(
        "capability-server-guide.md",
        &read_norm("docs/capability-server-guide.md"),
        &[
            "a document no capability covers is sent to the model in the provider's own format when the provider can read its type",
            ATTACHMENTS_TOO_LARGE,
        ],
    );
    let channel = read_norm("docs/channel-adapter-guide.md");
    assert_mentions(
        "channel-adapter-guide.md",
        &channel,
        &[
            "A document no capability covers is sent to the model in the provider's own format when the provider can read its type",
            "used to meet that refusal and now reaches the model provider",
            "later turns see just the `[attachment att_...: ...]` label",
            "replacement characters",
            TOO_LARGE_FOR_MODEL,
            ATTACHMENTS_TOO_LARGE,
        ],
    );
    assert!(
        !channel.contains("but the coordinator never reads one"),
        "channel-adapter-guide.md still says documents only ever reach the model as hook text"
    );
}

#[test]
fn the_changelog_records_the_followups_and_the_behaviour_change() {
    let log = read_norm("CHANGELOG.md");
    let top = &log[log.find("## [0.1.0]").expect("0.1.0 section")..];
    assert_mentions(
        "CHANGELOG.md [0.1.0]",
        top,
        &[
            "Native document delivery",
            "a PDF or text document that no `on_attachment` hook covers is now sent to the model provider",
            "`supports_document`",
            "Document coverage is per document",
            ATTACHMENTS_TOO_LARGE,
            TOO_LARGE_FOR_MODEL,
        ],
    );
}
