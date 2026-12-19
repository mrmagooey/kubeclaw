//! Outbox backlog gauges (runtime-visibility spec V7). A registered `outbox_sampler` loop asks each store outbox module for its
//! `backlog()` every interval and sets the gauges; a scrape only renders the stored values and never touches the database.
//!
//! * `kubeclaw_outbox_backlog{outbox}`: rows not delivered and not given up (a leased row counts).
//! * `kubeclaw_outbox_oldest_age_seconds{outbox}`: age of the oldest such row (0 when none).
//! * `kubeclaw_outbox_gave_up{outbox}`: rows in the terminal give-up state. Only `lifecycle`, `task_event` and `channel_outbound`
//!   have one; the `hook_notice`, `service_notice` and `approval_notice` series do not exist.
//!
//! * `kubeclaw_outbox_gave_up_total{outbox}`: a monotonic counter of rows that entered the give-up state (for `channel_outbound`: became
//!   `failed` or `expired`). Unlike the gauge it never falls when retention prunes old dead letters, so
//!   `increase(...[1h]) > 0` reliably alerts on a new dead letter. Incremented by the workers right after the row is marked.
//!
//! * `kubeclaw_channel_frames_waiting{kind}` and `kubeclaw_channel_frames_oldest_age_seconds{kind}`: the channel outbox's frames other
//!   than the final reply (`start`, `approval_request`, `approval_resolved`, `redact`) that are stored and not yet sent. The three
//!   series above see `end` rows only, so a stuck Start or approval prompt shows here.
//!
//! A failed query keeps that outbox's previous values and fails the pass.

use crate::supervise::{self, FailureEpisode, PassResult, Transition};
use std::collections::BTreeMap;
use kubeclaw_metrics::{CounterVec, GaugeVec};
use kubeclaw_store::Backlog;
use sqlx::PgPool;
use std::time::Duration;

/// The `outbox` label values, in sampling order.
pub const OUTBOXES: &[&str] = &[
    "channel_outbound",
    "lifecycle",
    "task_event",
    "hook_notice",
    "service_notice",
    "approval_notice",
];

/// The production sampling interval.
pub const SAMPLE_INTERVAL: Duration = Duration::from_secs(15);

static BACKLOG: GaugeVec = GaugeVec::new(
    "kubeclaw_outbox_backlog",
    "Outbox rows not yet delivered and not given up, leased rows included.",
    &["outbox"],
);
static OLDEST: GaugeVec = GaugeVec::new(
    "kubeclaw_outbox_oldest_age_seconds",
    "Age in seconds of the oldest undelivered row of an outbox (0 when empty).",
    &["outbox"],
);
static GAVE_UP: GaugeVec = GaugeVec::new(
    "kubeclaw_outbox_gave_up",
    "Outbox rows in the terminal give-up state (only outboxes that have one).",
    &["outbox"],
);

static GAVE_UP_TOTAL: CounterVec = CounterVec::new(
    "kubeclaw_outbox_gave_up_total",
    "Outbox rows that entered the terminal give-up state since start (channel_outbound: failed or expired). Monotonic, unlike kubeclaw_outbox_gave_up.",
    &["outbox"],
);

static FRAMES_WAITING: GaugeVec = GaugeVec::new(
    "kubeclaw_channel_frames_waiting",
    "Channel frames other than the final reply that are stored and not yet sent, by kind (0 when none).",
    &["kind"],
);
static FRAMES_OLDEST: GaugeVec = GaugeVec::new(
    "kubeclaw_channel_frames_oldest_age_seconds",
    "Age in seconds of the oldest stored, unsent channel frame of a kind other than the final reply (0 when none).",
    &["kind"],
);

/// The frame kinds the waiting gauges report (every kind except `end`).
const FRAME_KINDS: &[&str] = &["start", "approval_request", "approval_resolved", "redact"];

/// The outboxes that have a give-up state. `channel_frame` counts the frames other than the final reply that expired unsent.
const GAVE_UP_OUTBOXES: &[&str] = &["channel_outbound", "channel_frame", "lifecycle", "task_event"];

/// Counts `n` rows that just entered the give-up state of `outbox` (one of [`GAVE_UP_OUTBOXES`]).
pub fn note_gave_up(outbox: &'static str, n: u64) {
    debug_assert!(GAVE_UP_OUTBOXES.contains(&outbox));
    GAVE_UP_TOTAL.add(&[outbox], n);
}

/// The counter's current value (tests assert deltas: the static is process-global).
pub fn gave_up_total(outbox: &str) -> u64 {
    GAVE_UP_TOTAL.with(&[outbox]).get()
}

/// Creates the give-up series at 0 so the family is visible before the first give-up. Idempotent.
pub fn init_metrics() {
    for o in GAVE_UP_OUTBOXES {
        GAVE_UP_TOTAL.with(&[o]);
    }
}

/// Sets the waiting-frame gauges from the store's per-kind counts; a kind with no waiting row reads 0.
fn record_frames(waiting: &[kubeclaw_store::channel_outbound::WaitingKind]) {
    for kind in FRAME_KINDS {
        let row = waiting.iter().find(|w| w.kind == *kind);
        FRAMES_WAITING.set(&[kind], row.map_or(0, |w| w.waiting) as f64);
        FRAMES_OLDEST.set(&[kind], row.and_then(|w| w.oldest_age_secs).unwrap_or(0.0).max(0.0));
    }
}

fn record(outbox: &str, b: &Backlog) {
    BACKLOG.set(&[outbox], b.pending as f64);
    OLDEST.set(&[outbox], b.oldest_age_secs.unwrap_or(0.0).max(0.0));
    if let Some(n) = b.gave_up {
        GAVE_UP.set(&[outbox], n as f64);
    }
}

/// One pass: every outbox is sampled even when an earlier one fails. Returns the outboxes whose query failed with the error text
/// (their gauges keep the previous values). It logs nothing: [`spawn_sampler`] logs failure episodes.
pub async fn sample_once(pool: &PgPool) -> Vec<(&'static str, String)> {
    use kubeclaw_store as s;
    let results = [
        ("channel_outbound", s::channel_outbound::backlog(pool).await),
        ("lifecycle", s::lifecycle_outbox::backlog(pool).await),
        ("task_event", s::task_event_outbox::backlog(pool).await),
        ("hook_notice", s::hook_notice::backlog(pool).await),
        ("service_notice", s::service_notice::backlog(pool).await),
        ("approval_notice", s::approval_notice::backlog(pool).await),
    ];
    let mut failed = Vec::new();
    for (name, r) in results {
        match r {
            Ok(b) => record(name, &b),
            Err(e) => failed.push((name, e.to_string())),
        }
    }
    // The channel outbox's non-final frames ride the `channel_outbound` pass: their failure is that outbox's.
    match s::channel_outbound::waiting_frames(pool).await {
        Ok(w) => record_frames(&w),
        Err(e) => failed.push(("channel_outbound", e.to_string())),
    }
    // T13: the unfinished durable turn rows ride this sampler (a bounded count over the partial index).
    match s::turn::count_unfinished(pool).await {
        Ok(n) => crate::turn::metrics::set_rows_unfinished(n),
        Err(e) => failed.push(("turn_rows", e.to_string())),
    }
    failed
}

/// Folds one pass's failures into the per-outbox episodes: the outboxes whose episode started or ended, with their error text (empty
/// on recovery). An outbox that keeps failing, or keeps working, is not listed.
fn transitions(
    episodes: &mut BTreeMap<&'static str, FailureEpisode>,
    failed: &[(&'static str, String)],
) -> Vec<(&'static str, Transition, String)> {
    let mut out = Vec::new();
    for outbox in OUTBOXES {
        let error = failed.iter().find(|(n, _)| n == outbox).map(|(_, e)| e.as_str());
        let t = episodes.entry(outbox).or_default().observe(error.is_some());
        if t != Transition::Unchanged {
            out.push((*outbox, t, error.unwrap_or("").to_string()));
        }
    }
    out
}

/// Starts the `outbox_sampler` loop: a first sample immediately, then one every `interval`.
pub fn spawn_sampler(pool: PgPool, interval: Duration) -> tokio::task::JoinHandle<()> {
    supervise::spawn_loop("outbox_sampler", |handle| async move {
        let mut tick = tokio::time::interval(interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut episodes: BTreeMap<&'static str, FailureEpisode> = BTreeMap::new();
        loop {
            tick.tick().await;
            let failed = sample_once(&pool).await;
            for (outbox, t, error) in transitions(&mut episodes, &failed) {
                match t {
                    Transition::Failed => tracing::warn!(outbox, error = %error, "outbox backlog sample failed; its gauges keep their last values"),
                    Transition::Recovered => tracing::info!(outbox, "outbox backlog sampling recovered"),
                    Transition::Unchanged => {}
                }
            }
            handle.pass(if failed.is_empty() {
                PassResult::Ok
            } else {
                PassResult::Failed
            });
        }
    })
}

/// Appends the three families.
pub fn render(out: &mut String) {
    BACKLOG.render(out);
    OLDEST.render(out);
    GAVE_UP.render(out);
    init_metrics();
    GAVE_UP_TOTAL.render(out);
    FRAMES_WAITING.render(out);
    FRAMES_OLDEST.render(out);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_lists_the_three_families_and_gave_up_only_where_it_exists() {
        record(
            "lifecycle",
            &Backlog {
                pending: 3,
                oldest_age_secs: Some(12.5),
                gave_up: Some(1),
            },
        );
        record(
            "hook_notice",
            &Backlog {
                pending: 0,
                oldest_age_secs: None,
                gave_up: None,
            },
        );
        let mut out = String::new();
        render(&mut out);
        for (n, k) in [
            ("kubeclaw_outbox_backlog", "gauge"),
            ("kubeclaw_outbox_oldest_age_seconds", "gauge"),
            ("kubeclaw_outbox_gave_up", "gauge"),
            ("kubeclaw_outbox_gave_up_total", "counter"),
        ] {
            assert!(out.contains(&format!("# HELP {n} ")), "{out}");
            assert!(out.contains(&format!("# TYPE {n} {k}\n")), "{out}");
        }
        assert!(
            out.contains("kubeclaw_outbox_backlog{outbox=\"lifecycle\"} 3\n"),
            "{out}"
        );
        assert!(
            out.contains("kubeclaw_outbox_oldest_age_seconds{outbox=\"lifecycle\"} 12.5\n"),
            "{out}"
        );
        assert!(
            out.contains("kubeclaw_outbox_gave_up{outbox=\"lifecycle\"} 1\n"),
            "{out}"
        );
        assert!(
            out.contains("kubeclaw_outbox_backlog{outbox=\"hook_notice\"} 0\n"),
            "{out}"
        );
        assert!(
            out.contains("kubeclaw_outbox_oldest_age_seconds{outbox=\"hook_notice\"} 0\n"),
            "{out}"
        );
        assert!(
            !out.contains("kubeclaw_outbox_gave_up{outbox=\"hook_notice\"}"),
            "{out}"
        );
    }

    /// The waiting-frame gauges report every non-end kind (0 for a kind with nothing waiting) and never touch the `end` series.
    #[test]
    fn waiting_frames_are_reported_per_kind_and_leave_the_end_series_alone() {
        use kubeclaw_store::channel_outbound::WaitingKind;
        record(
            "channel_outbound",
            &Backlog { pending: 2, oldest_age_secs: Some(4.0), gave_up: Some(1) },
        );
        record_frames(&[
            WaitingKind { kind: "start".into(), waiting: 3, oldest_age_secs: Some(9.5) },
            WaitingKind { kind: "redact".into(), waiting: 1, oldest_age_secs: None },
        ]);
        let mut out = String::new();
        render(&mut out);
        for (series, value) in [
            ("kubeclaw_channel_frames_waiting{kind=\"start\"}", "3"),
            ("kubeclaw_channel_frames_waiting{kind=\"approval_request\"}", "0"),
            ("kubeclaw_channel_frames_waiting{kind=\"approval_resolved\"}", "0"),
            ("kubeclaw_channel_frames_waiting{kind=\"redact\"}", "1"),
            ("kubeclaw_channel_frames_oldest_age_seconds{kind=\"start\"}", "9.5"),
            ("kubeclaw_channel_frames_oldest_age_seconds{kind=\"redact\"}", "0"),
            ("kubeclaw_outbox_backlog{outbox=\"channel_outbound\"}", "2"),
            ("kubeclaw_outbox_oldest_age_seconds{outbox=\"channel_outbound\"}", "4"),
            ("kubeclaw_outbox_gave_up{outbox=\"channel_outbound\"}", "1"),
        ] {
            assert!(out.contains(&format!("{series} {value}\n")), "{series}: {out}");
        }
        assert!(!out.contains("kind=\"end\""), "{out}");
    }

    #[test]
    fn gave_up_total_series_start_at_zero_and_count() {
        let mut out = String::new();
        render(&mut out);
        for o in ["channel_outbound", "channel_frame", "lifecycle", "task_event"] {
            assert!(out.contains(&format!("kubeclaw_outbox_gave_up_total{{outbox=\"{o}\"}} ")), "{out}");
        }
        assert!(!out.contains("kubeclaw_outbox_gave_up_total{outbox=\"hook_notice\"}"), "{out}");
        let before = gave_up_total("channel_outbound");
        note_gave_up("channel_outbound", 2);
        assert_eq!(gave_up_total("channel_outbound"), before + 2);
    }

    #[test]
    fn failures_log_per_outbox_on_transitions_only() {
        let mut ep = BTreeMap::new();
        let fail = |names: &[&'static str]| names.iter().map(|n| (*n, format!("{n} boom"))).collect::<Vec<_>>();
        assert!(transitions(&mut ep, &[]).is_empty());
        let t = transitions(&mut ep, &fail(&["lifecycle", "hook_notice"]));
        assert_eq!(
            t,
            [("lifecycle", Transition::Failed, "lifecycle boom".into()), ("hook_notice", Transition::Failed, "hook_notice boom".into())]
        );
        assert!(transitions(&mut ep, &fail(&["lifecycle", "hook_notice"])).is_empty(), "nothing while it persists");
        // One recovers, another starts failing.
        let t = transitions(&mut ep, &fail(&["hook_notice", "task_event"]));
        assert_eq!(
            t,
            [("lifecycle", Transition::Recovered, String::new()), ("task_event", Transition::Failed, "task_event boom".into())]
        );
        assert!(transitions(&mut ep, &[]).iter().all(|(_, t, _)| *t == Transition::Recovered));
    }

    #[test]
    fn the_label_list_is_the_six_outboxes() {
        assert_eq!(OUTBOXES.len(), 6);
    }
}
