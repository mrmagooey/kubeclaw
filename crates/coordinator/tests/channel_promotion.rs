//! G8 (docs/specs/2026-10-05-v2-rich-results.md §8, §11.2): the real
//! `ConnectionRegistry` behind the real `RegistryOutboundSink`, in process.

mod common;

use common::next_outbound_end;
use kubeclaw_coordinator::turn::{OutboundRich, OutboundSink};
use kubeclaw_coordinator::{ConnectionRegistry, RegistryOutboundSink, RouteOutcome};
use kubeclaw_proto::channel::{AttachmentRef, CoordinatorMsg, Features};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

type Rx = mpsc::Receiver<Result<CoordinatorMsg, tonic::Status>>;

fn feats(attachments: bool) -> Features {
    Features {
        streaming: true,
        attachments,
        ..Default::default()
    }
}

fn attach(reg: &ConnectionRegistry, f: Features, hash: &str) -> (Arc<CancellationToken>, Rx) {
    let (tx, rx) = mpsc::channel(16);
    (
        reg.attach("chan-p".to_string(), f, tx, hash.to_string()),
        rx,
    )
}

fn rich() -> OutboundRich {
    OutboundRich {
        attachments: vec![AttachmentRef {
            uri: format!("blob:sha256:{}", "a".repeat(64)),
            name: String::new(),
            mime: "image/png".into(),
            size: 3,
            sha256: "a".repeat(64),
        }],
        consulted_links: vec![],
        ..Default::default()
    }
}

async fn send(sink: &RegistryOutboundSink, turn: &str) -> RouteOutcome {
    sink.bind_turn(turn, "chan-p");
    sink.send_end(turn, "body", None, rich()).await.unwrap()
}

#[tokio::test]
async fn a_reply_after_the_newest_session_disconnects_reaches_the_older_one_with_its_features() {
    let reg = Arc::new(ConnectionRegistry::new());
    let sink = RegistryOutboundSink::new(reg.clone());
    let (_a, mut ra) = attach(&reg, feats(false), "h"); // older, no attachments
    let (b, mut rb) = attach(&reg, feats(true), "h"); // newest, attachments

    // Control: while B is current the reply goes to B WITH the attachment.
    assert_eq!(send(&sink, "t1").await, RouteOutcome::Delivered);
    assert_eq!(
        next_outbound_end(&mut rb)
            .expect("B got t1")
            .attachments
            .len(),
        1
    );
    assert!(next_outbound_end(&mut ra).is_none());

    reg.disconnect("chan-p", &b);
    assert_eq!(
        send(&sink, "t2").await,
        RouteOutcome::Delivered,
        "G8: falls back to A"
    );
    let got = next_outbound_end(&mut ra).expect("A got t2");
    assert!(
        got.attachments.is_empty(),
        "A's own features (no attachments) now gate the reply"
    );
    assert!(
        got.text.contains("1 attachment(s) not shown"),
        "{}",
        got.text
    );
}

#[tokio::test]
async fn a_reply_buffered_while_the_current_stream_was_dead_is_flushed_on_promotion() {
    let reg = Arc::new(ConnectionRegistry::new());
    let sink = RegistryOutboundSink::new(reg.clone());
    let (_a, mut ra) = attach(&reg, feats(true), "h");
    let (b, rb) = attach(&reg, feats(true), "h");
    drop(rb); // B's transport died; the server has not noticed yet
    assert_eq!(send(&sink, "t1").await, RouteOutcome::Buffered);
    reg.disconnect("chan-p", &b);
    let got = next_outbound_end(&mut ra).expect("t1 flushed to the promoted A");
    assert_eq!(got.turn_id, "t1");
    assert_eq!(
        got.attachments.len(),
        1,
        "the AttachmentRef built at send time is delivered as built"
    );
}

#[tokio::test]
async fn rotation_promotes_the_surviving_new_hash_session_and_not_the_old_one() {
    let reg = Arc::new(ConnectionRegistry::new());
    let sink = RegistryOutboundSink::new(reg.clone());
    let (a, mut ra) = attach(&reg, feats(true), "new"); // older, already on the new credential
    let (b, mut rb) = attach(&reg, feats(true), "old"); // newest and current, stale
    assert!(reg.revoke("chan-p", Some("new"), "rotation"));
    assert!(b.is_cancelled() && !a.is_cancelled());
    assert_eq!(
        send(&sink, "t1").await,
        RouteOutcome::Delivered,
        "A (new hash) was promoted"
    );
    assert!(next_outbound_end(&mut ra).is_some());
    assert!(
        next_outbound_end(&mut rb).is_none(),
        "the old-hash session receives nothing"
    );
}

#[tokio::test]
async fn a_revoked_session_is_never_promoted_and_delete_clears_everything() {
    let reg = Arc::new(ConnectionRegistry::new());
    let sink = RegistryOutboundSink::new(reg.clone());
    let (a, mut ra) = attach(&reg, feats(true), "old");
    let (b, mut rb) = attach(&reg, feats(true), "old");
    assert!(reg.revoke("chan-p", Some("new"), "rotation"));
    assert!(a.is_cancelled() && b.is_cancelled());
    assert_eq!(send(&sink, "t1").await, RouteOutcome::Buffered);
    assert!(
        next_outbound_end(&mut ra).is_none() && next_outbound_end(&mut rb).is_none(),
        "nothing reached a revoked session"
    );
    // Positive control: a session proving the NEW hash receives the buffered reply.
    let (_c, mut rc) = attach(&reg, feats(true), "new");
    assert!(next_outbound_end(&mut rc).is_some());

    // Instance delete: every session cancelled, none promoted, routing buffers.
    let (d, _rd) = attach(&reg, feats(true), "new");
    let (e, _re) = attach(&reg, feats(true), "new");
    assert!(reg.revoke("chan-p", None, "delete"));
    assert!(d.is_cancelled() && e.is_cancelled());
    assert_eq!(reg.live_session_count("chan-p"), 0);
    assert_eq!(send(&sink, "t2").await, RouteOutcome::Buffered);
}
