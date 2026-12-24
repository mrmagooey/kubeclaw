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
const WINDOW: Duration = Duration::from_secs(10);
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
    window: Duration,
    last: Option<Instant>,
    held: Option<String>,
}

impl Debounce {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            last: None,
            held: None,
        }
    }

    /// A new note at `now`: `Some(note)` when it is to be written now; otherwise it is held and the second value says whether it
    /// replaced a held one (that one is lost: `debounced`).
    pub fn offer(&mut self, now: Instant, note: String) -> (Option<String>, bool) {
        let due = self.last.is_none_or(|l| now >= l + self.window);
        if due && self.held.is_none() {
            self.last = Some(now);
            return (Some(note), false);
        }
        (None, self.held.replace(note).is_some())
    }

    /// When the held message may be written, if one is held.
    pub fn flush_at(&self) -> Option<Instant> {
        self.held.as_ref()?;
        self.last.map(|l| l + self.window)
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
}

impl ProgressRelay {
    pub fn new(sink: Arc<dyn ProgressSink>, task: Uuid, tool: &str) -> Self {
        Self {
            sink,
            task,
            tool: tool.to_string(),
            debounce: Debounce::new(WINDOW),
        }
    }

    /// One decoded message of the call's response; only progress is of interest here.
    pub(crate) async fn on_message(&mut self, msg: &SseMessage) {
        let SseMessage::Progress {
            progress,
            total,
            message,
        } = msg
        else {
            return;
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
            self.write(&note).await;
        }
    }

    /// When the held message is due, for the read loop's `select!`.
    pub fn flush_at(&self) -> Option<Instant> {
        self.debounce.flush_at()
    }

    /// Writes the held message if its window has ended.
    pub async fn flush(&mut self) {
        if let Some(note) = self.debounce.take_due(Instant::now()) {
            self.write(&note).await;
        }
    }

    async fn write(&self, note: &str) {
        let written = tokio::time::timeout(WRITE_TIMEOUT, self.sink.record(self.task, note))
            .await
            .unwrap_or(ProgressWrite::Failed);
        record_progress(match written {
            ProgressWrite::Recorded => ProgressOutcome::Recorded,
            ProgressWrite::RateLimited => ProgressOutcome::Debounced,
            ProgressWrite::NotRunning | ProgressWrite::Failed => ProgressOutcome::Dropped,
        });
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

    #[test]
    fn debounce_writes_first_then_once_per_window_last_wins() {
        let t0 = Instant::now();
        let mut d = Debounce::new(WINDOW);
        assert_eq!(d.offer(t0, "a".into()), (Some("a".into()), false));
        assert_eq!(d.offer(at(t0, 1), "b".into()), (None, false));
        assert_eq!(d.offer(at(t0, 2), "c".into()), (None, true), "c replaces b");
        assert_eq!(d.take_due(at(t0, 9)), None);
        assert_eq!(
            d.take_due(at(t0, 10)),
            Some("c".into()),
            "the last one wins"
        );
        assert_eq!(
            d.offer(at(t0, 11), "d".into()),
            (None, false),
            "a new window started at the flush"
        );
    }

    #[test]
    fn debounce_flushes_a_held_message_at_window_end() {
        let t0 = Instant::now();
        let mut d = Debounce::new(WINDOW);
        assert_eq!(d.flush_at(), None);
        d.offer(t0, "a".into());
        assert_eq!(d.flush_at(), None, "nothing held");
        d.offer(at(t0, 3), "b".into());
        assert_eq!(d.flush_at(), Some(at(t0, 10)));
        assert_eq!(d.take_due(at(t0, 10)), Some("b".into()));
        assert_eq!(d.flush_at(), None);
        assert_eq!(d.offer(at(t0, 25), "c".into()), (Some("c".into()), false));
    }

    #[test]
    fn debounce_drops_a_held_message_at_call_end() {
        let t0 = Instant::now();
        let mut d = Debounce::new(WINDOW);
        d.offer(t0, "a".into());
        d.offer(at(t0, 1), "b".into());
        assert!(d.finish(), "the held one is dropped");
        assert!(!d.finish());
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
}
