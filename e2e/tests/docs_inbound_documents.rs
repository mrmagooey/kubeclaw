//! Docs gate for inbound document attachments (G5a). No cluster: string presence in the shipped docs, whitespace-normalised,
//! plus the stale phrases that must be gone.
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

const REFUSAL: &str = "document attachments need a capability whose on_attachment mime filter covers them; none is enabled";
const EIGHT: [&str; 8] = [
    "application/pdf",
    "text/plain",
    "text/markdown",
    "text/csv",
    "application/json",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    "application/vnd.openxmlformats-officedocument.presentationml.presentation",
];

#[test]
fn the_channel_guide_documents_the_admitted_documents_and_the_refusal() {
    let doc = read_norm("docs/channel-adapter-guide.md");
    assert_mentions("channel-adapter-guide.md", &doc, &EIGHT);
    assert_mentions(
        "channel-adapter-guide.md",
        &doc,
        &[
            REFUSAL,
            "`text/html`, `image/svg+xml`, `application/zip`, `application/octet-stream`, `text/javascript`",
            "Documents are accepted",
            "a hook must treat the bytes as untrusted and possibly mis-labelled",
            "the done event",
            "the inbound upload rule (images, audio and the admitted document types)",
        ],
    );
    assert!(
        !doc.contains("Inbound documents are not supported"),
        "channel-adapter-guide.md still says inbound documents are unsupported"
    );
    assert!(
        !doc.contains("I can read images and audio, not PDFs"),
        "channel-adapter-guide.md still suggests refusing PDFs on the adapter side"
    );
    assert!(
        !doc.contains("the inbound upload rule (images and audio)"),
        "channel-adapter-guide.md still says the inbound rule covers only images and audio"
    );
}

#[test]
fn the_admin_api_names_the_document_types() {
    assert_mentions(
        "ADMIN-API.md",
        &read_norm("docs/ADMIN-API.md"),
        &["an allowed image, `audio/*` or document type"],
    );
}

#[test]
fn the_author_guide_documents_document_hooks() {
    let doc = read_norm("docs/capability-author-guide.md");
    assert_mentions("capability-author-guide.md", &doc, &EIGHT);
    assert_mentions(
        "capability-author-guide.md",
        &doc,
        &[
            "`document` for one of the eight admitted document MIME types",
            "An absent `mime` filter means every image and audio attachment; a document reaches you only through an explicit entry",
            "`application/*` receives pdf, json and the three Office Open XML types",
            "`text/*` receives plain, markdown and csv",
            "**Documents are opt-in.**",
            "at least one capability that was sent a document must return a text block with non-whitespace text",
            REFUSAL,
            "Coverage is per kind, not per item",
            "When audio and documents are both uncovered the audio error is the one the user sees",
            "The coordinator does not sniff document bytes",
            "treat them as untrusted and possibly mis-labelled",
            "a deployed hook whose `mime` filter is `text/*` or `application/*` starts receiving documents",
            "\"type\": \"document\"",
        ],
    );
    assert!(
        !doc.contains("Any other MIME is never sent to a hook"),
        "capability-author-guide.md still says only images and audio are sent to hooks"
    );
}

#[test]
fn the_server_guide_lists_the_document_type() {
    assert_mentions(
        "capability-server-guide.md",
        &read_norm("docs/capability-server-guide.md"),
        &[
            "\"type\": \"image\" or \"audio\" or \"document\"",
            "a document attachment needs a capability whose `mime` filter names it",
        ],
    );
}

#[test]
fn the_changelog_records_inbound_documents_and_the_upgrade_effect() {
    let log = read_norm("CHANGELOG.md");
    let top = &log[log.find("## [0.1.0]").expect("0.1.0 section")..];
    assert_mentions(
        "CHANGELOG.md [0.1.0]",
        top,
        &[
            "Inbound document attachments",
            "`type: \"document\"`",
            REFUSAL,
            "a deployed `on_attachment` hook whose `hook_config.mime` filter is `text/*` or `application/*` starts receiving documents",
            "an absent filter keeps meaning images and audio only",
        ],
    );
}
