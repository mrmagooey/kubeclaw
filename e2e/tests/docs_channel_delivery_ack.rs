//! Docs gate for durable channel delivery with acknowledgement (#155, #171). No cluster: string presence in the shipped
//! docs, whitespace-normalised.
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
fn guide_documents_both_modes_and_the_ack_contract() {
    assert_mentions(
        "adapter guide",
        &read_norm("docs/channel-adapter-guide.md"),
        &[
            "in-memory, best effort",
            "### Durable delivery (`Features.acks`)",
            "at-least-once delivery of every `OutboundEnd`",
            "the end was handed to the adapter's own delivery surface; durability after that is the adapter's",
            "`recipient_gone`",
            "`min(30 s << min(attempts, 7), 1 h)`",
            "A pending End that is still unacked after 7 days expires and is dropped",
            "Dedupe by `turn_id`",
            "must still ack it",
            "(true to false), its pending rows are marked expired",
            "unless an `acks` session of the instance is still live",
            "never be bound to an unrelated pending request",
            "`outbound_buffer_frames` limit (256) bounds only the in-memory Start queue",
            "`Features.acks` (field 9, echoed in `Registered.effective_features`)",
            "`Ack.error` (field 3)",
            "receives Starts but never the stored End",
            "an End can also occasionally arrive twice right after it was first sent",
        ],
    );
}

#[test]
fn guide_documents_the_inbound_side_and_the_inbox_caveat() {
    assert_mentions(
        "adapter guide",
        &read_norm("docs/channel-adapter-guide.md"),
        &[
            "recorded before the message's `OutboundStart` is sent",
            "A queued message's key is recorded when it is queued",
            "a message the user cancelled while queued keeps its key",
            "waits up to 10 s for your in-flight inbound messages",
            "Two crash windows are accepted and not fixed",
            "A recovered handler panic after a key is recorded also leaves the key recorded",
            "`GET /v1/conversations/{conversation_ref}/inbox`",
            "at most 32 per conversation",
            "It is unauthenticated and scoped by `conversation_ref` only",
            "A production adapter must authenticate the caller",
        ],
    );
}

#[test]
fn changelog_records_the_wire_fields_and_the_behaviour_change() {
    assert_mentions(
        "CHANGELOG",
        &read_norm("CHANGELOG.md"),
        &[
            "`Features.acks` (field 9)",
            "`Ack.error` (field 3)",
            "`0049_channel_delivery_ack.sql`",
            "Inbound dedupe key is recorded before the Start is sent",
            "Inbound dedupe key is recorded before the Start is sent (#171, all adapters)",
            "adapter guide section 3 \"Durable delivery\" (#155, #171)",
        ],
    );
}
