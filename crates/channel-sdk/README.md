# kubeclaw-channel-sdk

SDK for KubeClaw channel adapters. `ChannelLink` is the adapter's connection to the coordinator's
`ChannelService.Session` stream: it reads the credential file on every connect attempt, sends `Register` as the first frame of
every session, forwards frames you queue through a `LinkSender` (they survive reconnects), calls your handler for every
`CoordinatorMsg`, and reconnects forever with a configurable `Backoff`.

```toml
kubeclaw-channel-sdk = { git = "https://github.com/mrmagooey/kubeclaw", tag = "v0.1.0" }
kubeclaw-proto = { git = "https://github.com/mrmagooey/kubeclaw", tag = "v0.1.0", default-features = false }
```

Use `rev = "<sha>"` until the v0.1.0 tag exists. Take `kubeclaw-proto` and `kubeclaw-channel-sdk` from the SAME tag, and use
`kubeclaw_proto::tonic` / `kubeclaw_proto::prost` instead of depending on `tonic` yourself: the SDK's API names tonic types, so the
tonic/prost versions are coupled to the proto crate's.

```rust,no_run
use kubeclaw_channel_sdk::{Backoff, ChannelLink, LinkConfig};
use kubeclaw_proto::channel::{coordinator_msg::Payload, Features, Inbound, Register};
use std::time::Duration;

# async fn demo() {
let register = Register {
    instance_id: "my-instance".into(),
    channel_type: "my-channel".into(),
    version: "0.1.0".into(),
    features: Some(Features { max_message_bytes: 65_536, ..Default::default() }),
};
let cfg = LinkConfig::new("http://coordinator:9000", "/run/secrets/channel-credential", register)
    .backoff(Backoff::new(Duration::from_secs(30)));
let (link, sender) = ChannelLink::new(cfg);
link.spawn(|msg| async move {
    if let Some(Payload::Registered(r)) = msg.payload {
        println!("registered as {}", r.instance_id);
    }
});
sender
    .send_inbound(Inbound { native_identity: "u1".into(), text: "hello".into(), ..Default::default() })
    .await
    .unwrap();
# }
```

`ChannelLink::run` and `spawn` never stop; `run_until(on_msg, shutdown)` and `spawn_until` return when the shutdown future completes (a
running handler finishes first). A panic in the handler is not caught. The reconnect wait starts over after a session that worked (the
coordinator sent a frame, or the session outlived the cap). The link holds the outbox until the coordinator's first frame, so a refused
session loses no queued frame, but a session that fails later can still lose the frames the transport had already taken: durable
delivery needs `Features.acks`.

Not included: acknowledgements and redelivery (`Features.acks`; follow `reference/channel-http` and the "Durable delivery"
section of the channel adapter guide), attach/resume, rate limiting, reconnect jitter and listener TLS.

One tag versions every published artifact; see the channel adapter guide, section 17, for the versioning policy.
