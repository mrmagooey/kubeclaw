//! Docs gate for the small interface items (docs/specs/2026-10-29-v2-small-interface-items.md section 9). No cluster: string presence in
//! the shipped docs, whitespace-normalised.
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().expect("e2e crate has a parent").to_path_buf()
}
fn read_norm(rel: &str) -> String {
    std::fs::read_to_string(repo_root().join(rel))
        .unwrap_or_else(|e| panic!("reading {rel}: {e}"))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
fn assert_mentions(name: &str, doc: &str, needles: &[&str]) {
    let missing: Vec<&&str> = needles.iter().filter(|n| !doc.contains(**n)).collect();
    assert!(missing.is_empty(), "{name} does not mention: {missing:?}");
}
const GUIDE: &str = "docs/capability-author-guide.md";

#[test]
fn the_author_guide_documents_citations_consume_and_large_attachments() {
    let guide = read_norm(GUIDE);
    assert_mentions("author guide", &guide, &[
        // A: citations
        "except on a `resource_link` block returned by `kubeclaw.on_turn_pre` or `kubeclaw.on_attachment`",
        "hook links come first",
        "not as citations",
        // C: hook_config, the call table, the paragraph
        "`by_handle` (boolean, only for `on_attachment`; default false)",
        "hook_config by_handle is only allowed on kubeclaw.on_attachment, not {hook}",
        "admin registry hook by_handle widened",
        "exactly one of `data` and `handle` is present",
        "`att_` plus 12 lowercase hex characters",
        "**Large attachments.**",
        "`KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES`",
        "a hook that did not set `by_handle` never receives it",
        "You can fetch during your own `on_attachment` call",
        "no message id or send time exists yet",
        "the stored one is served",
        "This file is too large to process here.",
        "`attachment_too_large_to_read`",
        "A tool workspace cannot hold a large attachment",
        "or up to 64 MiB when the operator enables the large tier",
        "up to 64 MiB",
        // B: reply hooks see the marker
        "already appended to `reply`",
        // D: consume
        "**Handling an attachment without describing it.**",
        "`{\"content\": [], \"isError\": false, \"_meta\": {\"kubeclaw/consumed\": true}}`",
        "Only the JSON `true` counts",
        "it covers every item you received",
        "consuming an image suppresses that",
        "the model sees only the label",
        "A record that failed (`isError`, timeout, transport error) consumes nothing.",
    ]);
}

#[test]
fn the_other_guides_and_install_document_the_same_contract() {
    assert_mentions("server guide", &read_norm("docs/capability-server-guide.md"), &[
        "except on a `resource_link` block returned by `kubeclaw.on_turn_pre` or `kubeclaw.on_attachment`",
        "`_meta[\"kubeclaw/consumed\"]: true`",
        "never inlined",
        "during the hook call itself",
    ]);
    assert_mentions("adapter guide", &read_norm("docs/channel-adapter-guide.md"), &[
        "Links may come from tools and from hooks",
        "at most 2 large uploads run at once",
        "(`too many concurrent large uploads`); retry with backoff",
        "even then an upload above 5 MiB can still be refused with a `413`",
        "attachment exceeds the <n>-byte ceiling",
        "`too many concurrent large uploads`",
        "`too many concurrent large downloads`",
        "not a chunked or resumable upload",
        "ends with `[reply cut off: output limit reached]`",
    ]);
    let install = read_norm("docs/INSTALL.md");
    assert_mentions("INSTALL", &install, &[
        "`KUBECLAW_MAX_OUTPUT_TOKENS`",
        "`KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES`",
        "### Large attachments",
        "`0059_blob_size_large.sql`",
        "the per-turn pending-attachment registry are in memory",
        "16 x 5 MiB + 2 x 64 MiB",
        "about 2-3x its body at worst",
        "about 4.5 Mbit/s",
        "a slow client can hold one of the 2 large-upload permits for the whole timeout",
        "`5242880` and `67108864`",
        "WHERE hooks && ARRAY['kubeclaw.on_attachment','kubeclaw/on_attachment']",
        "-> 'by_handle' = 'true'::jsonb",
        "not a chunked or resumable protocol",
        "`503 too many concurrent large downloads`",
        "at most 4 large reads run at once",
        "must not exceed the configured model's own maximum output tokens",
        "takes a brief lock on `blob`",
        "0059 cannot be rolled back",
        "ingress and proxy body limits are yours to raise",
        "no upload quota exists (project risk 84)",
        "can still fail at turn time for a given user",
        "`attachment_too_large_to_read`",
        "**Output limit.**",
        "ends with `[reply cut off: output limit reached]`",
        "the marker is stored in the conversation history",
    ]);
    assert_mentions("ADMIN-API", &read_norm("docs/ADMIN-API.md"), &[
        "`by_handle`",
        "hook_config by_handle is only allowed on kubeclaw.on_attachment, not {hook}",
        "admin registry hook by_handle widened",
    ]);
    assert_mentions("tool author guide", &read_norm("docs/tool-author-guide.md"), &["is never placed in the workspace"]);
}

#[test]
fn production_wiring_shares_one_large_read_semaphore_between_the_blob_and_gateway_states() {
    let main = std::fs::read_to_string(repo_root().join("crates/coordinator/src/bin/kubeclaw-coordinator.rs")).unwrap();
    let main: String = main.split_whitespace().collect::<Vec<_>>().join(" ");
    assert_eq!(main.matches("MAX_LARGE_READS").count(), 1, "exactly one large-read semaphore is created");
    assert_eq!(main.matches(".with_large_reads(large_reads.clone())").count(), 2, "both the gateway and the blob state get a clone");
}

#[test]
fn the_changelog_and_project_state_record_the_cycle_and_the_stale_spec_fix_holds() {
    assert_mentions("CHANGELOG", &read_norm("CHANGELOG.md"), &[
        "**Hook citations.**",
        "`KUBECLAW_MAX_OUTPUT_TOKENS`",
        "**Large attachments (opt-in).**",
        "`0059_blob_size_large.sql`",
        "**Consume flag.**",
        "[reply cut off: output limit reached]",
    ]);
    let state = read_norm("docs/PROJECT-STATE.md");
    assert_mentions("PROJECT-STATE", &state, &[
        "### From the small interface items, `docs/specs/2026-10-29-v2-small-interface-items.md`",
        "Output limit and truncation",
        "Large attachments (upload tier, `by_handle`, pending registry, consume flag)",
        "about 2-3x its body at worst",
    ]);
    // The cycle-2 spec's gateway reason is spelled `not_declared` (commit ca455578): pin it so the drift cannot return.
    let handles = read_norm("docs/specs/2026-10-28-v2-attachment-handles.md");
    assert!(handles.matches("not_declared").count() >= 4, "cycle-2 spec lost `not_declared`");
}
