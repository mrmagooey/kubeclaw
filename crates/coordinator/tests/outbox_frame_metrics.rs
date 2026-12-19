//! Fix wave A of HA R9 (M6): an expired stored frame is counted and logged as what it was (an End in the `channel_outbound` series, any
//! other kind in `channel_frame`), and the waiting gauges report the frames the End-only backlog gauges cannot see. Process-global state
//! (the metrics) is asserted as deltas under a guard.
mod common;
#[path = "common/outbound_world.rs"]
mod outbound_world;

use std::time::Duration;

use chrono::Utc;
use kubeclaw_coordinator::channel::outbox::sweep_active;
use kubeclaw_coordinator::channel::registry::RouteOutcome;
use kubeclaw_coordinator::outbox_metrics::{gave_up_total, sample_once};
use kubeclaw_coordinator::turn::{OutboundRich, OutboundSink};
use outbound_world::{world, REF};

const LONG: Duration = Duration::from_secs(600);

/// Process-global state (the metrics) is asserted as deltas under this guard.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Seeds one frame of each of two kinds, old enough to expire; the End counts in the End series, the Start in the frame series.
#[tokio::test]
async fn expiry_counts_ends_and_other_frames_in_their_own_series_and_the_gauges_see_waiting_frames()
{
    let _serial = SERIAL.lock().await;
    let w = world(1, LONG).await;
    let r = &w.replicas[0];
    r.sink.bind_turn("t1", "c1");
    r.sink.send_start("t1", REF).await.unwrap();
    let ended = r
        .sink
        .send_end("t1", "done", None, OutboundRich::default())
        .await
        .unwrap();
    assert_eq!(ended, RouteOutcome::Buffered);
    let samples = sample_once(&w.pool).await;
    assert!(samples.is_empty(), "{samples:?}");
    let mut out = String::new();
    kubeclaw_coordinator::outbox_metrics::render(&mut out);
    assert!(
        out.contains("kubeclaw_channel_frames_waiting{kind=\"start\"} 1\n"),
        "{out}"
    );
    assert!(
        out.contains("kubeclaw_outbox_backlog{outbox=\"channel_outbound\"} 1\n"),
        "{out}"
    );
    sqlx::query("UPDATE channel_outbound SET enqueued_at = now() - interval '8 days'")
        .execute(&w.pool)
        .await
        .unwrap();
    let (ends, frames) = (
        gave_up_total("channel_outbound"),
        gave_up_total("channel_frame"),
    );
    sweep_active(&w.pool, &r.active, &r.registry, Utc::now())
        .await
        .unwrap();
    assert_eq!(gave_up_total("channel_outbound"), ends + 1, "the End");
    assert_eq!(gave_up_total("channel_frame"), frames + 1, "the Start");
    sample_once(&w.pool).await;
    let mut out = String::new();
    kubeclaw_coordinator::outbox_metrics::render(&mut out);
    assert!(
        out.contains("kubeclaw_channel_frames_waiting{kind=\"start\"} 0\n"),
        "{out}"
    );
}
