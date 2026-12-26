//! Progress a capability streams during a `tools/call` of a background run: turned into a short note, debounced, and written to
//! the run's own task (docs/specs/2026-12-24-v2-long-running-tools.md LT17, LT18). The note is never shown to the model and never
//! changes the call's timeout.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use kubeclaw_store::task::{self, RunProgress};
use sqlx::PgPool;
use tokio::time::Instant;
use uuid::Uuid;

use super::metrics::{record_progress, ProgressOutcome};
use super::sse::SseMessage;

/// At most one write per call in this window (the store enforces the same interval per task).
pub(crate) const WINDOW: Duration = Duration::from_secs(10);
/// Added to the window before a held message is written: the store measures its 10 s from its own, later, statement time, so a
/// write at exactly `window` after the previous one would often be refused as rate limited.
const MARGIN: Duration = Duration::from_millis(500);
/// A write that takes longer is abandoned and counted `dropped`.
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// What became of one write of a note.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressWrite {
    Recorded,
    RateLimited,
    NotRunning,
    Failed,
}

/// Where a call's progress notes go.
#[async_trait]
pub trait ProgressSink: Send + Sync {
    async fn record(&self, task: Uuid, note: &str) -> ProgressWrite;
}

/// Writes the note on the run's own task.
pub struct DbProgressSink {
    pub pool: PgPool,
}

#[async_trait]
impl ProgressSink for DbProgressSink {
    async fn record(&self, task: Uuid, note: &str) -> ProgressWrite {
        match task::set_run_progress_note(&self.pool, task, note).await {
            Ok(RunProgress::Recorded) => ProgressWrite::Recorded,
            Ok(RunProgress::RateLimited) => ProgressWrite::RateLimited,
            Ok(RunProgress::NotRunning) => ProgressWrite::NotRunning,
            Err(e) => {
                tracing::warn!(error = %e, "recording a capability progress note failed");
                ProgressWrite::Failed
            }
        }
    }
}

fn clean(s: &str) -> String {
    s.chars()
        .map(|c| {
            if task::is_forbidden_description_char(c) {
                ' '
            } else {
                c
            }
        })
        .collect()
}

/// The note for one progress notification: `<tool>: <message>`, else `<tool>: <progress> of <total>`, else
/// `<tool>: progress <progress>`. Every character the task description rule refuses (and NUL) becomes a space, then the text is
/// trimmed and cut to 200 characters (the last one `…` when cut), so it always passes `task::valid_description`. `None` when
/// nothing usable is left.
pub fn progress_note(
    tool: &str,
    progress: f64,
    total: Option<f64>,
    message: Option<&str>,
) -> Option<String> {
    let message = message
        .map(clean)
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty());
    let text = match (message, total) {
        (Some(m), _) => format!("{tool}: {m}"),
        (None, Some(t)) => format!("{tool}: {progress} of {t}"),
        (None, None) => format!("{tool}: progress {progress}"),
    };
    let text = clean(&text);
    let text = text.trim();
    let note = if text.chars().count() > task::MAX_DESCRIPTION_CHARS {
        let mut cut: String = text.chars().take(task::MAX_DESCRIPTION_CHARS - 1).collect();
        cut.push('…');
        cut
    } else {
        text.to_string()
    };
    task::valid_description(&note).then_some(note)
}

/// One write per window, the first at once, the latest held message at the window's end. Time is passed in.
pub struct Debounce {
    gap: Duration,
    last: Option<Instant>,
    held: Option<String>,
}

impl Debounce {
    /// A write is due `window + margin` after the previous one finished.
    pub fn new(window: Duration, margin: Duration) -> Self {
        Self {
            gap: window + margin,
            last: None,
            held: None,
        }
    }

    /// The previous write finished at `at` (the gap runs from here, not from when the write was offered).
    pub fn written(&mut self, at: Instant) {
        self.last = Some(at);
    }

    /// Keeps a message whose write was refused as rate limited, unless a newer one is held.
    pub fn hold_again(&mut self, note: String) {
        self.held.get_or_insert(note);
    }

    /// A new note at `now`: `Some(note)` when it is to be written now; otherwise it is held and the second value says whether it
    /// replaced a held one (that one is lost: `debounced`).
    pub fn offer(&mut self, now: Instant, note: String) -> (Option<String>, bool) {
        let due = self.last.is_none_or(|l| now >= l + self.gap);
        if due && self.held.is_none() {
            self.last = Some(now);
            return (Some(note), false);
        }
        (None, self.held.replace(note).is_some())
    }

    /// When the held message may be written, if one is held.
    pub fn flush_at(&self) -> Option<Instant> {
        self.held.as_ref()?;
        self.last.map(|l| l + self.gap)
    }

    /// The held message when its window has ended at `now`.
    pub fn take_due(&mut self, now: Instant) -> Option<String> {
        if self.flush_at().is_some_and(|at| now >= at) {
            self.last = Some(now);
            return self.held.take();
        }
        None
    }

    /// The call ended: a held message is dropped; true when there was one.
    pub fn finish(&mut self) -> bool {
        self.held.take().is_some()
    }
}

/// The relay of one `tools/call`: turns its progress messages into notes and writes them to the run's task.
pub struct ProgressRelay {
    sink: Arc<dyn ProgressSink>,
    task: Uuid,
    tool: String,
    debounce: Debounce,
    /// The held message was already refused once as rate limited and put back.
    retried: bool,
}

impl ProgressRelay {
    pub fn new(sink: Arc<dyn ProgressSink>, task: Uuid, tool: &str, window: Duration) -> Self {
        Self {
            sink,
            task,
            tool: tool.to_string(),
            debounce: Debounce::new(window, MARGIN),
            retried: false,
        }
    }

    /// One decoded message of the call's response; only progress is of interest here.
    pub(crate) async fn on_message(&mut self, msg: &SseMessage) {
        let (progress, total, message) = match msg {
            SseMessage::Progress {
                progress,
                total,
                message,
                ..
            } => (progress, total, message),
            SseMessage::IgnoredProgress { .. } => {
                record_progress(ProgressOutcome::Dropped);
                return;
            }
            SseMessage::Answer(_) => return,
        };
        let Some(note) = progress_note(&self.tool, *progress, *total, message.as_deref()) else {
            record_progress(ProgressOutcome::Dropped);
            return;
        };
        let (now, replaced) = self.debounce.offer(Instant::now(), note);
        if replaced {
            record_progress(ProgressOutcome::Debounced);
        }
        if let Some(note) = now {
            self.write(note, false).await;
        }
    }

    /// When the held message is due, for the read loop's `select!`.
    pub fn flush_at(&self) -> Option<Instant> {
        self.debounce.flush_at()
    }

    /// Writes the held message if its window has ended.
    pub async fn flush(&mut self) {
        if let Some(note) = self.debounce.take_due(Instant::now()) {
            self.write(note, true).await;
        }
    }

    /// Writes `note` (under `WRITE_TIMEOUT`) and starts the next gap when the write returns. A flushed message the store refuses as
    /// rate limited is put back once (the store's clock is a little behind ours); every other refusal is final.
    async fn write(&mut self, note: String, flush: bool) {
        let written = match tokio::time::timeout(WRITE_TIMEOUT, self.sink.record(self.task, &note))
            .await
        {
            Ok(w) => w,
            Err(_) => {
                tracing::warn!(task = %self.task, "writing a capability progress note took over {WRITE_TIMEOUT:?}; dropped");
                ProgressWrite::Failed
            }
        };
        self.debounce.written(Instant::now());
        let outcome = match written {
            ProgressWrite::Recorded => {
                self.retried = false;
                ProgressOutcome::Recorded
            }
            ProgressWrite::RateLimited if flush && !self.retried => {
                self.retried = true;
                self.debounce.hold_again(note);
                return;
            }
            // A refusal that is final also ends the retry: the next held message gets its own.
            ProgressWrite::RateLimited => {
                self.retried = false;
                ProgressOutcome::Debounced
            }
            ProgressWrite::NotRunning | ProgressWrite::Failed => {
                self.retried = false;
                ProgressOutcome::Dropped
            }
        };
        record_progress(outcome);
    }
}

impl Drop for ProgressRelay {
    /// The call ended (answer, error, or the future was dropped): a held message is dropped and counted.
    fn drop(&mut self) {
        if self.debounce.finish() {
            record_progress(ProgressOutcome::Debounced);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(base: Instant, secs: u64) -> Instant {
        base + Duration::from_secs(secs)
    }

    const MARGIN_T: Duration = Duration::from_millis(500);

    fn deb() -> Debounce {
        Debounce::new(WINDOW, MARGIN_T)
    }

    #[test]
    fn debounce_writes_first_then_once_per_window_last_wins() {
        let t0 = Instant::now();
        let mut d = deb();
        assert_eq!(d.offer(t0, "a".into()), (Some("a".into()), false));
        d.written(t0);
        assert_eq!(d.offer(at(t0, 1), "b".into()), (None, false));
        assert_eq!(d.offer(at(t0, 2), "c".into()), (None, true), "c replaces b");
        assert_eq!(d.take_due(at(t0, 10)), None, "the margin has not passed");
        assert_eq!(
            d.take_due(t0 + WINDOW + MARGIN_T),
            Some("c".into()),
            "the last one wins, not the first"
        );
    }

    #[test]
    fn debounce_flushes_the_latest_held_message_after_window_and_margin() {
        let t0 = Instant::now();
        let mut d = deb();
        assert_eq!(d.flush_at(), None);
        d.offer(t0, "a".into());
        d.written(t0);
        assert_eq!(d.flush_at(), None, "nothing held");
        d.offer(at(t0, 3), "b".into());
        d.offer(at(t0, 4), "c".into());
        assert_eq!(d.flush_at(), Some(t0 + WINDOW + MARGIN_T));
        assert_eq!(d.take_due(t0 + WINDOW + MARGIN_T), Some("c".into()));
        assert_eq!(d.flush_at(), None);
        // The gap runs from when the write returned, not from when it was offered.
        d.written(at(t0, 12));
        assert_eq!(d.offer(at(t0, 22), "d".into()), (None, false));
        assert_eq!(d.flush_at(), Some(at(t0, 12) + WINDOW + MARGIN_T));
        d.take_due(at(t0, 23));
        assert_eq!(d.offer(at(t0, 40), "e".into()), (Some("e".into()), false));
    }

    #[test]
    fn debounce_drops_a_held_message_at_call_end() {
        let t0 = Instant::now();
        let mut d = deb();
        d.offer(t0, "a".into());
        d.offer(at(t0, 1), "b".into());
        assert!(d.finish(), "the held one is dropped");
        assert!(!d.finish());
    }

    #[test]
    fn a_refused_flush_is_put_back_unless_a_newer_one_is_held() {
        let t0 = Instant::now();
        let mut d = deb();
        d.offer(t0, "a".into());
        d.hold_again("a".into());
        assert_eq!(d.take_due(at(t0, 11)), Some("a".into()));
        d.hold_again("x".into());
        d.hold_again("y".into());
        assert_eq!(d.take_due(at(t0, 30)), Some("x".into()));
    }

    #[test]
    fn note_text_table() {
        let n = progress_note;
        assert_eq!(
            n("scan", 3.0, Some(10.0), Some("half way")).as_deref(),
            Some("scan: half way")
        );
        assert_eq!(
            n("scan", 3.0, Some(10.0), None).as_deref(),
            Some("scan: 3 of 10")
        );
        assert_eq!(
            n("scan", 3.0, None, None).as_deref(),
            Some("scan: progress 3")
        );
        assert_eq!(
            n("scan", 0.5, None, Some("   ")).as_deref(),
            Some("scan: progress 0.5")
        );
        assert_eq!(
            n("scan", 1.0, None, Some("a\nb\u{0}c\u{85}d\u{2028}e\u{7f}f")).as_deref(),
            Some("scan: a b c d e f")
        );
        assert_eq!(
            n("scan", 1.0, None, Some("  padded  ")).as_deref(),
            Some("scan: padded")
        );
        let long = "x".repeat(300);
        let cut = n("scan", 1.0, None, Some(&long)).unwrap();
        assert_eq!(cut.chars().count(), 200);
        assert!(cut.ends_with('…'));
        assert!(cut.starts_with("scan: xxx"));
        let exact = "y".repeat(200 - "scan: ".len());
        let kept = n("scan", 1.0, None, Some(&exact)).unwrap();
        assert_eq!(kept.chars().count(), 200);
        assert!(
            !kept.ends_with('…'),
            "a note of exactly 200 characters is not cut"
        );
    }

    #[test]
    fn a_note_failing_valid_description_is_refused_by_the_caller() {
        // Every character the store refuses, in the tool name and the message: the note still passes the rule.
        let hostile: String = (0u32..0xa0)
            .filter_map(char::from_u32)
            .chain(['\u{2028}', '\u{2029}'])
            .collect();
        let note = progress_note(&hostile, 1.0, Some(2.0), Some(&hostile)).expect("a usable note");
        assert!(task::valid_description(&note), "{note:?}");
        let fallback = progress_note(&hostile, 1.0, Some(2.0), None).expect("a usable note");
        assert!(task::valid_description(&fallback), "{fallback:?}");
    }

    /// A sink that answers every write `RateLimited`.
    struct Refusing;
    #[async_trait]
    impl ProgressSink for Refusing {
        async fn record(&self, _task: Uuid, _note: &str) -> ProgressWrite {
            ProgressWrite::RateLimited
        }
    }

    #[tokio::test]
    async fn a_final_refusal_resets_the_retry_so_the_next_held_note_gets_its_own() {
        let mut relay = ProgressRelay::new(Arc::new(Refusing), Uuid::nil(), "scan", WINDOW);
        let later = Instant::now() + Duration::from_secs(3600);
        relay.write("a".into(), true).await;
        assert!(relay.flush_at().is_some(), "the first refusal is put back");
        assert_eq!(relay.debounce.take_due(later).as_deref(), Some("a"));
        relay.write("a".into(), true).await;
        assert!(relay.flush_at().is_none(), "the second refusal is final");
        relay.write("b".into(), true).await;
        assert!(
            relay.flush_at().is_some(),
            "a later note is retried once again"
        );
    }
}
