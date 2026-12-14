//! Fix wave A of HA R9 (M1): a session is recorded in `channel_session` only after its post-attach credential re-check passes, so a
//! session that will self-revoke never receives a drained frame.
mod common;
#[path = "common/outbound_world.rs"]
mod outbound_world;

use std::time::Duration;

use kubeclaw_coordinator::channel::presence::attach_registered;
use kubeclaw_coordinator::turn::OutboundSink;
use kubeclaw_proto::channel::Features;
use outbound_world::{world, REF};
use tokio::sync::mpsc;

const LONG: Duration = Duration::from_secs(600);

fn streaming() -> Features {
    Features {
        streaming: true,
        ..Features::default()
    }
}

#[tokio::test]
async fn a_session_that_proves_a_stale_credential_never_gets_a_row_or_a_frame() {
    let w = world(1, LONG).await;
    let r = &w.replicas[0];
    // A frame is waiting for the instance's next session.
    r.sink.bind_turn("t1", "c1");
    r.sink.send_start("t1", REF).await.unwrap();
    let (tx, mut rx) = mpsc::channel(16);
    let stale = "0000000000000000000000000000000000000000000000000000000000000000";
    let out = attach_registered(&r.registry, &tx, "c1", streaming(), stale).await;
    assert!(out.is_none(), "refused before registering");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM channel_session")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0, "no presence row was ever written");
    assert!(r.registry.session_ids("c1").is_empty());
    assert_eq!(r.active.drain("c1").await.sent, 0);
    let err = rx
        .try_recv()
        .expect("an answer")
        .expect_err("unauthenticated");
    assert_eq!(err.code(), tonic::Code::Unauthenticated);
    assert!(rx.try_recv().is_err(), "no frame reached it");
    // A session with the stored credential registers and receives the waiting Start.
    let mut ok = r.attach("c1", streaming()).await;
    assert_eq!(r.active.drain("c1").await.sent, 1);
    assert_eq!(ok.received(), vec!["start:t1"]);
}
