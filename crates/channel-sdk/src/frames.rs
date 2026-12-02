//! Constructors for the `ChannelMsg` frames every adapter sends.

use kubeclaw_proto::channel::{channel_msg, ChannelMsg, Inbound, Register};

/// The `Register` frame: the FIRST message of every session ([`crate::ChannelLink`] sends it for you).
pub fn register(register: Register) -> ChannelMsg {
    ChannelMsg {
        payload: Some(channel_msg::Payload::Register(register)),
    }
}

/// An `Inbound` frame (a user message, or a signed webhook request, to the coordinator).
pub fn inbound(inbound: Inbound) -> ChannelMsg {
    ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(inbound)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constructors_wrap_the_matching_payload() {
        let r = register(Register {
            instance_id: "i".into(),
            ..Default::default()
        });
        assert!(
            matches!(r.payload, Some(channel_msg::Payload::Register(ref r)) if r.instance_id == "i")
        );
        let i = inbound(Inbound {
            text: "hi".into(),
            ..Default::default()
        });
        assert!(matches!(i.payload, Some(channel_msg::Payload::Inbound(ref i)) if i.text == "hi"));
    }
}
