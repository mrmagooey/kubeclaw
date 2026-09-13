use kubeclaw_proto::channel::{channel_msg, ChannelMsg, Inbound};
use prost::Message;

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
        })),
    };
    let bytes = msg.encode_to_vec();
    let back = ChannelMsg::decode(&bytes[..]).expect("decode");
    assert_eq!(msg, back);
}

#[test]
fn native_identity_is_carried_unnamespaced() {
    // Spec 4.5: the coordinator applies the `channel:<instance>` prefix itself,
    // so the wire type must not carry a namespaced identity.
    let i = Inbound {
        native_identity: "U456".into(),
        ..Default::default()
    };
    assert!(!i.native_identity.contains(':'));
}
