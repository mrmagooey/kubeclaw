//! SDK for KubeClaw channel adapters: the coordinator link (connect, register, reconnect).
//!
//! A channel adapter connects OUT to the coordinator's `ChannelService.Session` stream, sends `Register` first, then
//! exchanges `ChannelMsg` (adapter to coordinator) and `CoordinatorMsg` (coordinator to adapter) frames. [`ChannelLink`]
//! owns that connection: it reads the credential file on every attempt, sends `Register` as the first frame of every
//! session, forwards frames queued through a [`LinkSender`] (they survive reconnects), calls your handler for every
//! `CoordinatorMsg`, and reconnects forever with a [`Backoff`].
//!
//! Not included: acknowledgements and redelivery (`Features.acks`), attach/resume, rate limiting, reconnect jitter and
//! listener TLS. An adapter that needs durable delivery follows `reference/channel-http` and the "Durable delivery"
//! section of the channel adapter guide.
//!
//! ```no_run
//! use kubeclaw_channel_sdk::{Backoff, ChannelLink, LinkConfig};
//! use kubeclaw_proto::channel::{coordinator_msg::Payload, Features, Inbound, Register};
//! use std::time::Duration;
//!
//! # async fn demo() {
//! let register = Register {
//!     instance_id: "my-instance".into(),
//!     channel_type: "my-channel".into(),
//!     version: "0.1.0".into(),
//!     features: Some(Features { max_message_bytes: 65_536, ..Default::default() }),
//! };
//! let cfg = LinkConfig::new("http://coordinator:9000", "/run/secrets/channel-credential", register)
//!     .backoff(Backoff::new(Duration::from_secs(30)));
//! let (link, sender) = ChannelLink::new(cfg);
//! link.spawn(|msg| async move {
//!     if let Some(Payload::Registered(r)) = msg.payload {
//!         println!("registered as {}", r.instance_id);
//!     }
//! });
//! sender
//!     .send_inbound(Inbound { native_identity: "u1".into(), text: "hello".into(), ..Default::default() })
//!     .await
//!     .unwrap();
//! # }
//! ```
//!
//! The wire types and the tonic/prost versions they were generated with come from `kubeclaw-proto`
//! (`default-features = false` is enough for an adapter).

pub mod frames;
mod link;

pub use link::{
    coordinator_endpoint, Backoff, ChannelLink, LinkConfig, LinkSender, LinkTuning, SendError,
    TrySendError, CREDENTIAL_HEADER, INSTANCE_HEADER, LINK_TUNING,
};
