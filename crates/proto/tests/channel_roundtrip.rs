use kubeclaw_proto::channel::{
    Approval, ApprovalRequest, ApprovalResolved, channel_msg, coordinator_msg, Ack, AttachmentRef, ChannelMsg, Control, ConversationKind,
    CoordinatorMsg, DeleteConversationRequest, DeleteConversationResponse, Error, Features, IdentityEvent,
    IdentityEventKind, Inbound, Link, ConversationRoster, MessageRetracted, OutboundEnd, OutboundOrigin, OutboundStart, Presence, Redact,
    SignedRequest, ToolFailure,
};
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
            control: 0,
            conversation_kind: 0,
            attested_fingerprint: String::new(),
            native_message_id: String::new(),
            approval_id: String::new(),
            arguments_sha256: String::new(),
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
            control: 0,
            conversation_kind: 0,
            attested_fingerprint: String::new(),
            native_message_id: String::new(),
            approval_id: String::new(),
            arguments_sha256: String::new(),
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
        control: 0,
        conversation_kind: 0,
        attested_fingerprint: String::new(),
        native_message_id: String::new(),
        approval_id: String::new(),
        arguments_sha256: String::new(),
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

/// G3: `OutboundEnd.consulted_links` (field 5) and `attachments` survive a
/// round trip with every member intact, in order.
#[test]
fn outbound_end_with_links_and_attachments_survives_a_roundtrip() {
    let msg = CoordinatorMsg {
        payload: Some(coordinator_msg::Payload::OutboundEnd(OutboundEnd {
            turn_id: "t1".into(),
            text: "done".into(),
            attachments: vec![AttachmentRef {
                uri: format!("blob:sha256:{}", "ab".repeat(32)),
                name: String::new(),
                mime: "image/png".into(),
                size: 70,
                sha256: "ab".repeat(32),
            }],
            error: None,
            consulted_links: vec![
                Link {
                    uri: "https://example.com/a".into(),
                    title: "A".into(),
                },
                Link {
                    uri: "http://example.org/b?x=1#f".into(),
                    title: String::new(),
                },
            ],
            conversation_ref: "conv-9".into(),
            inbound_consumed_secret: false,
            tool_failures: Vec::new(),
        })),
    };
    let back = CoordinatorMsg::decode(&msg.encode_to_vec()[..]).expect("decode");
    assert_eq!(msg, back);
}

/// #58: an `OutboundEnd` from a coordinator older than field 6 (hand-built bytes: turn_id="t", text="x") decodes with an
/// empty `conversation_ref`; and `Limits` from before fields 4-5 decode with both at 0 ("not stated").
#[test]
fn old_end_and_limits_decode_with_the_new_fields_empty() {
    let old_end: [u8; 6] = [0x0a, 0x01, b't', 0x12, 0x01, b'x'];
    let e = OutboundEnd::decode(&old_end[..]).expect("decode old End");
    assert_eq!((e.turn_id.as_str(), e.text.as_str()), ("t", "x"));
    assert!(e.conversation_ref.is_empty());
    let old_limits: [u8; 2] = [0x08, 0x05];
    let l = kubeclaw_proto::channel::Limits::decode(&old_limits[..]).expect("decode old Limits");
    assert_eq!(l.max_attachment_bytes, 5);
    assert_eq!(
        (l.max_inbound_text_bytes, l.max_conversation_ref_bytes),
        (0, 0)
    );
}

/// G3: an OLD adapter's `Features` (fields 1-5 only, no field 6) decodes with
/// `consulted_links == false` — "not declared". The bytes are hand-built so the
/// test cannot be satisfied by the new encoder: streaming=true (0x08 0x01),
/// attachments=true (0x10 0x01), max_message_bytes=65536 (0x28 0x80 0x80 0x04).
#[test]
fn features_from_an_old_adapter_decode_as_consulted_links_false() {
    let old: [u8; 8] = [0x08, 0x01, 0x10, 0x01, 0x28, 0x80, 0x80, 0x04];
    let f = Features::decode(&old[..]).expect("decode old-shape Features");
    assert!(f.streaming && f.attachments, "fields 1-2 still decode");
    assert_eq!(f.max_message_bytes, 65_536);
    assert!(
        !f.consulted_links,
        "an undeclared feature must read as false"
    );
    // Positive control: a new adapter that declares it round-trips as true.
    let new = Features {
        consulted_links: true,
        ..f
    };
    let back = Features::decode(&new.encode_to_vec()[..]).unwrap();
    assert!(back.consulted_links);
}

#[test]
fn inbound_control_roundtrips_defaults_to_none_and_an_unknown_value_survives_as_the_raw_integer() {
    let cancel = Inbound {
        conversation_ref: "C1".into(),
        control: Control::Cancel as i32,
        ..Default::default()
    };
    let back = Inbound::decode(&cancel.encode_to_vec()[..]).expect("decode");
    assert_eq!(Control::try_from(back.control), Ok(Control::Cancel));
    assert_eq!(cancel, back);

    // Backward compatibility: an adapter that never sets the field sends 0 = None.
    assert_eq!(Inbound::default().control, Control::None as i32);
    let plain = Inbound {
        conversation_ref: "C1".into(),
        text: "hi".into(),
        ..Default::default()
    };
    let back = Inbound::decode(&plain.encode_to_vec()[..]).expect("decode");
    assert_eq!(Control::try_from(back.control), Ok(Control::None));

    // An unknown value is NOT mapped to None: it survives as the raw integer so the
    // coordinator can refuse it (fail closed).
    let unknown = Inbound {
        control: 7,
        ..Default::default()
    };
    let back = Inbound::decode(&unknown.encode_to_vec()[..]).expect("decode");
    assert_eq!(back.control, 7);
    assert!(Control::try_from(back.control).is_err());
}

#[test]
fn the_g7_fields_roundtrip_and_default_to_unspecified_and_empty() {
    let msg = Inbound {
        conversation_ref: "C1".into(),
        native_identity: "0b1c2d3e-0000-4000-8000-000000000001".into(),
        conversation_kind: ConversationKind::Direct as i32,
        attested_fingerprint: "ab:cd".into(),
        native_message_id: String::new(),
        ..Default::default()
    };
    let back = Inbound::decode(&msg.encode_to_vec()[..]).unwrap();
    assert_eq!(back, msg);
    assert_eq!(
        ConversationKind::try_from(back.conversation_kind),
        Ok(ConversationKind::Direct)
    );
    // Defaults: an adapter that never sets them sends UNSPECIFIED (0) and "" (the coordinator maps 0 to GROUP).
    assert_eq!(
        Inbound::default().conversation_kind,
        ConversationKind::Unspecified as i32
    );
    assert_eq!(Inbound::default().attested_fingerprint, "");
}

#[test]
fn an_unknown_conversation_kind_number_decodes_and_is_not_direct() {
    for raw in [3, -1, i32::MAX] {
        let m = Inbound {
            conversation_kind: raw,
            ..Default::default()
        };
        let back = Inbound::decode(&m.encode_to_vec()[..]).unwrap();
        assert_eq!(
            back.conversation_kind, raw,
            "kept as the raw integer so the coordinator can fail closed"
        );
        assert!(ConversationKind::try_from(raw).is_err());
    }
}

#[test]
fn an_unknown_identity_event_kind_number_is_surfaced_as_unknown() {
    let ev = IdentityEvent {
        native_identity: "n".into(),
        kind: 9,
        fingerprint: String::new(),
    };
    let back = IdentityEvent::decode(&ev.encode_to_vec()[..]).unwrap();
    assert_eq!(back.kind, 9);
    assert!(IdentityEventKind::try_from(back.kind).is_err());
    assert_eq!(
        IdentityEventKind::try_from(1),
        Ok(IdentityEventKind::KeyChanged)
    );
    assert_eq!(
        IdentityEventKind::try_from(0),
        Ok(IdentityEventKind::Unspecified)
    );
}

/// Wire compatibility, both directions, against a hand-written "old" definition of the messages.
mod old {
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Inbound {
        #[prost(string, tag = "1")]
        pub conversation_ref: String,
        #[prost(string, tag = "2")]
        pub native_identity: String,
        #[prost(int32, tag = "10")]
        pub control: i32,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Ack {
        #[prost(string, tag = "1")]
        pub turn_id: String,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct ChannelMsg {
        #[prost(oneof = "channel_msg::Payload", tags = "2, 3")]
        pub payload: Option<channel_msg::Payload>,
    }
    pub mod channel_msg {
        #[derive(Clone, PartialEq, prost::Oneof)]
        pub enum Payload {
            #[prost(message, tag = "2")]
            Inbound(super::Inbound),
            #[prost(message, tag = "3")]
            Ack(super::Ack),
        }
    }
}

#[test]
fn an_old_shape_inbound_decodes_with_unspecified_kind_and_an_old_decoder_ignores_the_new_fields() {
    use prost::Message as _;
    // old adapter -> new coordinator
    let old_bytes = old::Inbound {
        conversation_ref: "C1".into(),
        native_identity: "n".into(),
        control: 0,
    }
    .encode_to_vec();
    let new = Inbound::decode(&old_bytes[..]).unwrap();
    assert_eq!(
        (new.conversation_kind, new.attested_fingerprint.as_str()),
        (0, "")
    );
    // new adapter -> old coordinator: unknown fields 11/12 are skipped
    let new_bytes = Inbound {
        conversation_ref: "C1".into(),
        native_identity: "n".into(),
        conversation_kind: 1,
        attested_fingerprint: "fp".into(),
        native_message_id: String::new(),
        ..Default::default()
    }
    .encode_to_vec();
    let seen = old::Inbound::decode(&new_bytes[..]).unwrap();
    assert_eq!(
        (
            seen.conversation_ref.as_str(),
            seen.native_identity.as_str()
        ),
        ("C1", "n")
    );
}

#[test]
fn a_channel_msg_with_identity_event_is_delivered_to_a_new_decoder_and_is_payloadless_to_an_old_one(
) {
    use prost::Message as _;
    let msg = ChannelMsg {
        payload: Some(channel_msg::Payload::IdentityEvent(IdentityEvent {
            native_identity: "aci".into(),
            kind: IdentityEventKind::KeyChanged as i32,
            fingerprint: "new-fp".into(),
        })),
    };
    let bytes = msg.encode_to_vec();
    match ChannelMsg::decode(&bytes[..]).unwrap().payload {
        Some(channel_msg::Payload::IdentityEvent(e)) => assert_eq!(e.native_identity, "aci"),
        other => panic!("new decoder must deliver the event, got {other:?}"),
    }
    // Positive control: a normal Inbound frame still decodes on the OLD definition.
    let inbound_frame = ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(Inbound {
            conversation_ref: "C".into(),
            ..Default::default()
        })),
    };
    assert!(matches!(
        old::ChannelMsg::decode(&inbound_frame.encode_to_vec()[..])
            .unwrap()
            .payload,
        Some(old::channel_msg::Payload::Inbound(_))
    ));
    // The old decoder sees tag 5 as an unknown field: payload None, no error.
    assert!(old::ChannelMsg::decode(&bytes[..])
        .unwrap()
        .payload
        .is_none());
}

#[test]
fn inbound_native_message_id_survives_a_roundtrip() {
    let msg = ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(Inbound {
            conversation_ref: "!room:example.org".into(),
            native_identity: "@alice:example.org".into(),
            text: "/secret acme sk-live".into(),
            idempotency_key: "idem-red".into(),
            native_message_id: "$evt-123".into(),
            ..Default::default()
        })),
    };
    let back = ChannelMsg::decode(&msg.encode_to_vec()[..]).expect("decode");
    assert_eq!(msg, back);
    let Some(channel_msg::Payload::Inbound(i)) = back.payload else {
        panic!("expected an Inbound");
    };
    assert_eq!(i.native_message_id, "$evt-123");
}

#[test]
fn features_redaction_defaults_to_false_and_survives_a_roundtrip() {
    assert!(!Features::default().redaction);
    let f = Features {
        redaction: true,
        ..Default::default()
    };
    let back = Features::decode(&f.encode_to_vec()[..]).expect("decode");
    assert!(back.redaction);
}

#[test]
fn redact_survives_a_roundtrip_inside_a_coordinator_msg() {
    let msg = CoordinatorMsg {
        payload: Some(coordinator_msg::Payload::Redact(Redact {
            conversation_ref: "!room:example.org".into(),
            native_message_id: "$evt-123".into(),
        })),
    };
    let back = CoordinatorMsg::decode(&msg.encode_to_vec()[..]).expect("decode");
    assert_eq!(msg, back);
}

/// Wire compatibility in both directions: an adapter built before `native_message_id` existed still decodes, and a new
/// message still decodes in an old adapter (unknown field 13 is skipped).
#[test]
fn native_message_id_is_wire_compatible_with_an_older_inbound() {
    #[derive(Clone, PartialEq, prost::Message)]
    struct InboundV1 {
        #[prost(string, tag = "1")]
        conversation_ref: String,
        #[prost(string, tag = "3")]
        text: String,
    }
    let old = InboundV1 {
        conversation_ref: "c".into(),
        text: "hi".into(),
    };
    let decoded_new = Inbound::decode(&old.encode_to_vec()[..]).expect("old bytes decode as new");
    assert_eq!(decoded_new.native_message_id, "");
    assert_eq!(decoded_new.text, "hi");

    let new = Inbound {
        conversation_ref: "c".into(),
        text: "hi".into(),
        native_message_id: "$x".into(),
        ..Default::default()
    };
    let decoded_old = InboundV1::decode(&new.encode_to_vec()[..]).expect("new bytes decode as old");
    assert_eq!(decoded_old.text, "hi");
}

/// #14: `OutboundStart`'s correlation fields (3-6) survive a roundtrip, and a Start without them (what an older
/// coordinator sends) decodes with the zero values: empty key, UNSPECIFIED origin, not queued.
#[test]
fn outbound_start_correlation_fields_survive_a_roundtrip_and_default_to_zero() {
    let full = CoordinatorMsg {
        payload: Some(coordinator_msg::Payload::OutboundStart(OutboundStart {
            turn_id: "t".into(),
            conversation_ref: "c".into(),
            idempotency_key: "k".into(),
            native_message_id: "$e".into(),
            origin: OutboundOrigin::OriginReply as i32,
            queued: true,
            inbound_consumed_secret: false,
        })),
    };
    assert_eq!(
        CoordinatorMsg::decode(&full.encode_to_vec()[..]).unwrap(),
        full
    );

    let old = CoordinatorMsg {
        payload: Some(coordinator_msg::Payload::OutboundStart(OutboundStart {
            turn_id: "t".into(),
            conversation_ref: "c".into(),
            ..Default::default()
        })),
    };
    match CoordinatorMsg::decode(&old.encode_to_vec()[..])
        .unwrap()
        .payload
    {
        Some(coordinator_msg::Payload::OutboundStart(s)) => {
            assert_eq!(s.origin, OutboundOrigin::OriginUnspecified as i32);
            assert!(s.idempotency_key.is_empty() && !s.queued);
        }
        other => panic!("expected a Start, got {other:?}"),
    }
}

#[test]
fn delete_conversation_request_survives_a_roundtrip_and_tolerates_unknown_fields() {
    let req = DeleteConversationRequest {
        conversation_ref: "C123/166.7".into(),
    };
    let back = DeleteConversationRequest::decode(&req.encode_to_vec()[..]).expect("decode");
    assert_eq!(req, back);
    // A future field (number 9, varint 1) must be ignored by this shape.
    let mut bytes = req.encode_to_vec();
    bytes.extend_from_slice(&[0x48, 0x01]);
    let tolerant = DeleteConversationRequest::decode(&bytes[..]).expect("unknown field tolerated");
    assert_eq!(tolerant.conversation_ref, "C123/166.7");
}

#[test]
fn delete_conversation_response_is_empty_on_the_wire() {
    assert!(DeleteConversationResponse::default()
        .encode_to_vec()
        .is_empty());
    DeleteConversationResponse::decode(&[0x48u8, 0x01][..]).expect("unknown field tolerated");
}

#[test]
fn presence_carries_turn_id_and_features_carry_presence_and_unknown_fields_are_tolerated() {
    let p = Presence {
        conversation_ref: "c".into(),
        typing: true,
        turn_id: "t-1".into(),
    };
    assert_eq!(Presence::decode(&p.encode_to_vec()[..]).unwrap(), p);
    let mut with_unknown = p.encode_to_vec();
    with_unknown.extend_from_slice(&[0x48, 0x01]); // field 9 varint
    assert_eq!(Presence::decode(&with_unknown[..]).unwrap().turn_id, "t-1");
    let f = Features {
        presence: true,
        ..Default::default()
    };
    assert!(Features::decode(&f.encode_to_vec()[..]).unwrap().presence);
    // an old peer's Features (no field 8) decodes with presence == false
    assert!(
        !Features::decode(
            &Features {
                redaction: true,
                ..Default::default()
            }
            .encode_to_vec()[..]
        )
        .unwrap()
        .presence
    );
    // an old peer's Presence (fields 1-2 only) decodes with an empty turn_id
    let old = [0x0a, 0x01, b'c', 0x10, 0x01];
    assert_eq!(Presence::decode(&old[..]).unwrap().turn_id, "");
}

#[test]
fn s5_fields_roundtrip_and_old_peers_decode_them_as_empty_or_false() {
    let a = AttachmentRef { uri: "blob:sha256:ab".into(), mime: "image/png".into(), size: 3, sha256: "ab".into(), name: "photo.png".into() };
    assert_eq!(AttachmentRef::decode(&a.encode_to_vec()[..]).unwrap(), a);
    let s = OutboundStart { turn_id: "t".into(), inbound_consumed_secret: true, ..Default::default() };
    assert!(OutboundStart::decode(&s.encode_to_vec()[..]).unwrap().inbound_consumed_secret);
    let e = OutboundEnd { turn_id: "t".into(), inbound_consumed_secret: true, ..Default::default() };
    assert!(OutboundEnd::decode(&e.encode_to_vec()[..]).unwrap().inbound_consumed_secret);
    // an older peer's AttachmentRef (fields 1-4) decodes with an empty name
    let old = AttachmentRef { uri: "u".into(), mime: "m".into(), size: 1, sha256: "s".into(), ..Default::default() };
    let mut bytes = old.encode_to_vec();
    assert_eq!(AttachmentRef::decode(&bytes[..]).unwrap().name, "");
    // unknown trailing field is tolerated
    bytes.extend_from_slice(&[0x48, 0x01]);
    assert!(AttachmentRef::decode(&bytes[..]).is_ok());
}

#[test]
fn features_acks_defaults_to_false_and_survives_a_roundtrip() {
    assert!(!Features::default().acks);
    let f = Features {
        acks: true,
        ..Default::default()
    };
    let back = Features::decode(&f.encode_to_vec()[..]).expect("decode");
    assert!(back.acks);
    // An old adapter's Features (fields 1-2 only) reads as acks = false.
    let old: [u8; 4] = [0x08, 0x01, 0x10, 0x01];
    assert!(!Features::decode(&old[..]).unwrap().acks);
}

#[test]
fn ack_error_roundtrips_and_is_compatible_with_an_old_ack_in_both_directions() {
    let ack = Ack {
        turn_id: "t1".into(),
        native_message_id: "n1".into(),
        error: Some(Error {
            code: "too_long".into(),
            message: "message exceeded the platform limit".into(),
        }),
    };
    let msg = ChannelMsg {
        payload: Some(channel_msg::Payload::Ack(ack.clone())),
    };
    assert_eq!(msg, ChannelMsg::decode(&msg.encode_to_vec()[..]).unwrap());
    // new adapter -> old coordinator: unknown field 3 is skipped
    let as_old = old::Ack::decode(&ack.encode_to_vec()[..]).unwrap();
    assert_eq!(as_old.turn_id, "t1");
    // old adapter -> new coordinator: no error
    let from_old = Ack::decode(
        &old::Ack {
            turn_id: "t2".into(),
        }
        .encode_to_vec()[..],
    )
    .unwrap();
    assert_eq!(from_old.turn_id, "t2");
    assert!(from_old.error.is_none());
}

#[test]
fn features_with_acks_decode_in_an_old_adapter_shape_ignoring_field_9() {
    #[derive(Clone, PartialEq, prost::Message)]
    struct OldFeatures {
        #[prost(bool, tag = "1")]
        streaming: bool,
        #[prost(bool, tag = "2")]
        attachments: bool,
    }
    let new = Features {
        streaming: true,
        attachments: true,
        acks: true,
        ..Default::default()
    };
    let old = OldFeatures::decode(&new.encode_to_vec()[..]).unwrap();
    assert!(old.streaming && old.attachments);
}

#[test]
fn tool_failures_use_field_8_and_tool_events_field_10_and_old_peers_ignore_them() {
    let f = Features { tool_events: true, ..Default::default() };
    assert_eq!(f.encode_to_vec(), vec![0x50, 0x01], "field 10, varint");
    assert!(Features::decode(&f.encode_to_vec()[..]).unwrap().tool_events);
    assert!(!Features::default().tool_events, "an undeclared feature reads false");

    let only = OutboundEnd {
        tool_failures: vec![ToolFailure { tool: "t".into(), code: "c".into(), message: "m".into() }],
        ..Default::default()
    };
    assert_eq!(
        only.encode_to_vec(),
        vec![0x42, 0x09, 0x0a, 1, b't', 0x12, 1, b'c', 0x1a, 1, b'm'],
        "field 8, length-delimited, with ToolFailure fields 1, 2, 3"
    );
    let e = OutboundEnd {
        turn_id: "t".into(),
        text: "x".into(),
        tool_failures: vec![
            ToolFailure { tool: "mail__peek".into(), code: "capability_error".into(), message: "m".into() },
            ToolFailure { tool: String::new(), code: "more_failures".into(), message: "n".into() },
        ],
        ..Default::default()
    };
    assert_eq!(OutboundEnd::decode(&e.encode_to_vec()[..]).unwrap(), e);
    // an older peer (fields 1-2 only) ignores field 8
    #[derive(Clone, PartialEq, prost::Message)]
    struct OldEnd {
        #[prost(string, tag = "1")]
        turn_id: String,
        #[prost(string, tag = "2")]
        text: String,
    }
    let old = OldEnd::decode(&e.encode_to_vec()[..]).unwrap();
    assert_eq!((old.turn_id.as_str(), old.text.as_str()), ("t", "x"));
}

#[test]
fn message_retracted_survives_a_roundtrip_inside_a_channel_msg() {
    let msg = ChannelMsg {
        payload: Some(channel_msg::Payload::MessageRetracted(MessageRetracted {
            conversation_ref: "C123/166.7".into(),
            native_message_id: "1757000000.0001".into(),
        })),
    };
    assert_eq!(msg, ChannelMsg::decode(&msg.encode_to_vec()[..]).unwrap());
    // an empty retraction still round-trips: the coordinator, not the wire, decides to ignore it
    let empty = ChannelMsg {
        payload: Some(channel_msg::Payload::MessageRetracted(MessageRetracted::default())),
    };
    assert_eq!(empty, ChannelMsg::decode(&empty.encode_to_vec()[..]).unwrap());
}

#[test]
fn features_retractions_defaults_to_false_and_survives_a_roundtrip() {
    assert!(!Features::default().retractions, "an undeclared feature reads false");
    let f = Features { retractions: true, streaming: true, ..Default::default() };
    let back = Features::decode(&f.encode_to_vec()[..]).unwrap();
    assert!(back.retractions && back.streaming);
}

/// The wire numbers are the contract: ChannelMsg tag 6 and Features tag 11 (gap 2 holds tool_events = 10; tags 1-5 are taken).
#[test]
fn the_retraction_field_numbers_are_pinned_to_6_and_11() {
    let m = ChannelMsg {
        payload: Some(channel_msg::Payload::MessageRetracted(MessageRetracted {
            conversation_ref: "c".into(),
            native_message_id: "m".into(),
        })),
    };
    assert_eq!(
        m.encode_to_vec(),
        vec![0x32, 0x06, 0x0a, 1, b'c', 0x12, 1, b'm'],
        "ChannelMsg field 6 length-delimited; MessageRetracted fields 1 and 2"
    );
    assert_eq!(
        Features { retractions: true, ..Default::default() }.encode_to_vec(),
        vec![0x58, 0x01],
        "Features field 11, varint"
    );
}

#[test]
fn an_old_decoder_ignores_payload_6() {
    // The shape of a coordinator that predates the frame: it knows the payload fields it knew, nothing else.
    #[derive(Clone, PartialEq, prost::Message)]
    struct OldEnvelope {
        #[prost(message, optional, tag = "2")]
        inbound: Option<Inbound>,
    }
    let retraction = ChannelMsg {
        payload: Some(channel_msg::Payload::MessageRetracted(MessageRetracted {
            conversation_ref: "c".into(),
            native_message_id: "m".into(),
        })),
    };
    let old = OldEnvelope::decode(&retraction.encode_to_vec()[..]).unwrap();
    assert!(old.inbound.is_none(), "the unknown payload is skipped, never an error");
    // positive control: the same old shape still reads a payload it knows
    let inbound = ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(Inbound { text: "hi".into(), ..Default::default() })),
    };
    assert_eq!(OldEnvelope::decode(&inbound.encode_to_vec()[..]).unwrap().inbound.unwrap().text, "hi");
}

#[test]
fn features_approvals_round_trips() {
    assert!(!Features::default().approvals, "an undeclared feature reads false");
    let f = Features { approvals: true, ..Default::default() };
    let bytes = f.encode_to_vec();
    assert_eq!(bytes, vec![0x60, 0x01], "Features field 12, varint");
    assert!(Features::decode(&bytes[..]).unwrap().approvals);
}

fn sample_approval() -> Approval {
    Approval {
        id: "0b0c6a9e-0000-4000-8000-000000000001".into(),
        state: "pending".into(),
        resolution: String::new(),
        tool: "cap__send".into(),
        source_json: r#"{"kind":"capability","capability":"cap"}"#.into(),
        reasons_json: r#"[{"kind":"requires_approval"}]"#.into(),
        rewritten_by: "guard-a".into(),
        arguments_sha256: "ab".repeat(32),
        turn_id: "turn-1".into(),
        channel_instance: "inst".into(),
        conversation_ref: "conv".into(),
        created_at: "2026-11-20T10:00:00Z".into(),
        expires_at: "2026-11-20T10:05:00Z".into(),
        decided_at: String::new(),
        rationale: "the invoice needs sending".into(),
    }
}

#[test]
fn approval_rationale_is_field_15_and_empty_means_none() {
    let a = sample_approval();
    let bytes = a.encode_to_vec();
    // Tag (15 << 3) | 2 = 0x7a, then the length-delimited string.
    let needle: Vec<u8> = [&[0x7au8, 25][..], b"the invoice needs sending"].concat();
    assert!(bytes.windows(needle.len()).any(|w| w == needle.as_slice()), "field 15 on the wire");
    assert_eq!(a, Approval::decode(&bytes[..]).unwrap());
    // An older adapter's frame (no field 15) decodes to the empty string, and empty is not encoded.
    let none = Approval { rationale: String::new(), ..sample_approval() };
    assert!(Approval::decode(&none.encode_to_vec()[..]).unwrap().rationale.is_empty());
}

#[test]
fn approval_request_and_resolved_round_trip() {
    let req = CoordinatorMsg {
        payload: Some(coordinator_msg::Payload::ApprovalRequest(ApprovalRequest {
            approval: Some(sample_approval()),
            arguments_json: r#"{"to":"x"}"#.into(),
            prompt_text: "Approve? /approve abc".into(),
        })),
    };
    assert_eq!(req, CoordinatorMsg::decode(&req.encode_to_vec()[..]).unwrap());
    let res = CoordinatorMsg {
        payload: Some(coordinator_msg::Payload::ApprovalResolved(ApprovalResolved {
            approval_id: "id".into(),
            state: "approved".into(),
            resolution: "channel".into(),
            conversation_ref: "conv".into(),
        })),
    };
    assert_eq!(res, CoordinatorMsg::decode(&res.encode_to_vec()[..]).unwrap());
    // Tags 7 and 8 of the payload oneof.
    assert_eq!(req.encode_to_vec()[0], 0x3a);
    assert_eq!(res.encode_to_vec()[0], 0x42);
}

#[test]
fn approve_and_deny_controls_have_values_2_and_3() {
    assert_eq!(Control::Approve as i32, 2);
    assert_eq!(Control::Deny as i32, 3);
    let i = Inbound { control: Control::Deny as i32, ..Default::default() };
    assert_eq!(Inbound::decode(&i.encode_to_vec()[..]).unwrap().control(), Control::Deny);
}

#[test]
fn inbound_approval_fields_round_trip() {
    let i = Inbound {
        control: Control::Approve as i32,
        approval_id: "id".into(),
        arguments_sha256: "cd".repeat(32),
        ..Default::default()
    };
    let back = Inbound::decode(&i.encode_to_vec()[..]).unwrap();
    assert_eq!(back.approval_id, "id");
    assert_eq!(back.arguments_sha256, "cd".repeat(32));
    let bare = Inbound::decode(&Inbound::default().encode_to_vec()[..]).unwrap();
    assert!(bare.approval_id.is_empty() && bare.arguments_sha256.is_empty());
}

#[test]
fn features_output_fields_default_to_unspecified_and_roundtrip() {
    use kubeclaw_proto::channel::{ReplyMode, ToolActivityLevel};
    let d = Features::default();
    assert_eq!((d.reply_mode, d.tool_activity), (0, 0));
    assert_eq!(ReplyMode::Unspecified as i32, 0);
    assert_eq!(ToolActivityLevel::ToolActivityUnspecified as i32, 0);
    // default Features encode to nothing for the new fields (byte-identical for non-declaring adapters)
    assert!(d.encode_to_vec().is_empty());
    let f = Features {
        reply_mode: ReplyMode::Summary as i32,
        tool_activity: ToolActivityLevel::ToolActivityDetail as i32,
        ..Default::default()
    };
    let back = Features::decode(&f.encode_to_vec()[..]).unwrap();
    assert_eq!((back.reply_mode, back.tool_activity), (3, 2));
    assert_eq!(ReplyMode::Narrated as i32, 1);
    assert_eq!(ReplyMode::Final as i32, 2);
    assert_eq!(ToolActivityLevel::ToolActivityStatus as i32, 1);
    // an unknown (newer) enum number survives decode as a raw i32
    let raw = [0x68u8, 0x63, 0x70, 0x63]; // field 13 = 99, field 14 = 99
    let f = Features::decode(&raw[..]).unwrap();
    assert_eq!((f.reply_mode, f.tool_activity), (99, 99));
    assert!(ReplyMode::try_from(99).is_err());
    // an old adapter's Features (fields 1-12 only) reads as unspecified
    let old: [u8; 4] = [0x08, 0x01, 0x10, 0x01];
    let f = Features::decode(&old[..]).unwrap();
    assert_eq!((f.reply_mode, f.tool_activity), (0, 0));
}

#[test]
fn tool_activity_event_roundtrips_as_coordinator_msg_field_9() {
    use kubeclaw_proto::channel::{ToolActivityEvent, ToolActivityPhase};
    let ev = ToolActivityEvent {
        turn_id: "t1".into(),
        conversation_ref: "c1".into(),
        call_index: 3,
        tool: "web_search".into(),
        phase: ToolActivityPhase::Finished as i32,
        ok: false,
        code: "tool_failed".into(),
        arguments_json: "{\"q\":\"x\"}".into(),
        result_text: "r".into(),
        result_truncated: true,
        arguments_truncated: true,
        egress_denied_reasons: vec!["not_admitted".into(), "other".into()],
    };
    let msg = CoordinatorMsg { payload: Some(coordinator_msg::Payload::ToolActivityEvent(ev.clone())) };
    let bytes = msg.encode_to_vec();
    assert_eq!(bytes[0], (9 << 3) | 2, "oneof field 9, length-delimited");
    let back = CoordinatorMsg::decode(&bytes[..]).unwrap();
    assert_eq!(back, msg);
    assert_eq!(ToolActivityPhase::Started as i32, 1);
    assert_eq!(ToolActivityPhase::Finished as i32, 2);
    // an unset event has zero-valued fields
    assert_eq!(ToolActivityEvent::default().phase, ToolActivityPhase::Unspecified as i32);
}

#[test]
fn thinking_feature_and_delta_roundtrip() {
    use kubeclaw_proto::channel::{ThinkingDelta, ThinkingLevel};
    assert_eq!(ThinkingLevel::ThinkingUnspecified as i32, 0);
    assert_eq!(ThinkingLevel::ThinkingStream as i32, 1);
    assert_eq!(Features::default().thinking, 0);
    assert!(Features::default().encode_to_vec().is_empty());
    let f = Features { thinking: ThinkingLevel::ThinkingStream as i32, ..Default::default() };
    assert_eq!(f.encode_to_vec()[0], (15 << 3), "Features field 15, varint");
    assert_eq!(Features::decode(&f.encode_to_vec()[..]).unwrap().thinking, 1);
    // an unknown number survives decode as a raw i32 and is not a known level
    let raw = [0x78u8, 0x63];
    let f = Features::decode(&raw[..]).unwrap();
    assert_eq!(f.thinking, 99);
    assert!(ThinkingLevel::try_from(99).is_err());
    let ev = ThinkingDelta { turn_id: "t1".into(), conversation_ref: "c1".into(), model_call: 2, text_delta: "hm".into(), redacted: true };
    let msg = CoordinatorMsg { payload: Some(coordinator_msg::Payload::ThinkingDelta(ev)) };
    let bytes = msg.encode_to_vec();
    assert_eq!(bytes[0], (10 << 3) | 2, "oneof field 10, length-delimited");
    assert_eq!(CoordinatorMsg::decode(&bytes[..]).unwrap(), msg);
}

#[test]
fn conversation_roster_roundtrip_and_field_numbers() {
    let msg = ChannelMsg {
        payload: Some(channel_msg::Payload::ConversationRoster(ConversationRoster {
            conversation_ref: "grp-1".into(),
            native_identities: vec!["u1".into(), "u2".into()],
        })),
    };
    let bytes = msg.encode_to_vec();
    // field 7, length-delimited
    assert_eq!(bytes[0], 0x3a);
    assert_eq!(ChannelMsg::decode(&bytes[..]).unwrap(), msg);
    // hand-built frame: field 7 { ref = "g" (field 1), identities = "a" (field 2) }
    let frame = [0x3a, 0x06, 0x0a, 0x01, b'g', 0x12, 0x01, b'a'];
    let Some(channel_msg::Payload::ConversationRoster(r)) = ChannelMsg::decode(&frame[..]).unwrap().payload else {
        panic!("not a roster")
    };
    assert_eq!(r.conversation_ref, "g");
    assert_eq!(r.native_identities, vec!["a".to_string()]);
}

#[test]
fn features_roster_defaults_false_and_is_field_16() {
    assert!(!Features::default().roster);
    let bytes = Features { roster: true, ..Default::default() }.encode_to_vec();
    assert_eq!(bytes, vec![0x80, 0x01, 0x01]);
}
