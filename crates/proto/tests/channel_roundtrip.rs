use kubeclaw_proto::channel::{channel_msg, ChannelMsg, Inbound, SignedRequest};
use prost::Message;
use std::collections::HashMap;

#[test]
fn inbound_survives_a_roundtrip() {
    let msg = ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(Inbound {
            conversation_ref: "C123/166.7".into(),
            native_identity: "U456".into(),
            text: "hello".into(),
            attachments: vec![],
            reply_to: String::new(),
            idempotency_key: "idem-1".into(),
            ts: 1_757_000_000,
            signed_payload: vec![],
            signed_request: None,
        })),
    };
    let bytes = msg.encode_to_vec();
    let back = ChannelMsg::decode(&bytes[..]).expect("decode");
    assert_eq!(msg, back);
}

/// V3: `Inbound.signed_request` (field 9, additive) must survive the same
/// encode/decode round trip as every other field, including its `body`
/// bytes and lower-cased header map -- a `signed_webhook` adapter relays
/// the raw request, so a lossy round trip here would break the HMAC the
/// coordinator later recomputes over this exact `body`.
#[test]
fn inbound_with_a_signed_request_survives_a_roundtrip() {
    let mut headers = HashMap::new();
    headers.insert("x-slack-signature".to_string(), "v0=deadbeef".to_string());
    headers.insert(
        "x-slack-request-timestamp".to_string(),
        "1757000000".to_string(),
    );

    let msg = ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(Inbound {
            conversation_ref: "C123".into(),
            native_identity: "U456".into(),
            text: String::new(),
            attachments: vec![],
            reply_to: String::new(),
            idempotency_key: "idem-2".into(),
            ts: 1_757_000_000,
            signed_payload: vec![],
            signed_request: Some(SignedRequest {
                body: br#"{"team_id":"T1","event":{"user":"U456","text":"hi"}}"#.to_vec(),
                headers,
            }),
        })),
    };
    let bytes = msg.encode_to_vec();
    let back = ChannelMsg::decode(&bytes[..]).expect("decode");
    assert_eq!(msg, back);
}

/// Positive control / backward-compatibility check for the field addition:
/// an `Inbound` with `signed_request: None` (every existing adapter, which
/// never sets it) must still decode to exactly the value that was encoded
/// -- proto3 field addition must not perturb messages that don't use the
/// new field.
#[test]
fn inbound_without_a_signed_request_still_roundtrips_to_none() {
    let msg = Inbound {
        conversation_ref: "C1".into(),
        native_identity: "U1".into(),
        text: "hi".into(),
        attachments: vec![],
        reply_to: String::new(),
        idempotency_key: "idem-3".into(),
        ts: 1,
        signed_payload: vec![],
        signed_request: None,
    };
    let bytes = msg.encode_to_vec();
    let back = Inbound::decode(&bytes[..]).expect("decode");
    assert_eq!(back.signed_request, None);
    assert_eq!(msg, back);
}

// Fix E (final review round): `native_identity_is_carried_unnamespaced` used
// to live here, asserting that a literal the test itself wrote
// (`Inbound { native_identity: "U456".into(), .. }`) contains no ':'. It
// called no production function and no encode/decode round trip -- deleting
// the real `channel:`-prefixing logic would not have failed it, so it was a
// tautology, not a test.
//
// The real prefixing logic (Spec 4.5: the coordinator applies the
// `channel:<instance>` prefix itself; the wire type must not carry a
// namespaced identity) lives in `channel::mod::handle_inbound_body`
// (`crates/coordinator/src/channel/mod.rs`, `format!("channel:{instance_id}")`
// feeding `resolve_principal`) -- `kubeclaw-proto` has no dependency on
// `kubeclaw-coordinator` or `kubeclaw-store` (see this crate's Cargo.toml),
// so no test in this crate can call that function or observe its effect.
// There is nothing to replace this tautology WITH at this crate boundary;
// the only honest fix here is deletion. The real behaviour already has real
// coverage where it is actually reachable:
// `crates/coordinator/tests/channel_service.rs` builds its fixtures with the
// real `channel:{channel_instance_id}` prefix and drives an unnamespaced
// `native_identity` through the actual gRPC `handle_inbound` path (e.g.
// `an_inbound_message_from_an_unlinked_identity_is_denied_not_silently_dropped`),
// so a regression in the prefixing logic itself is caught there, not here.
