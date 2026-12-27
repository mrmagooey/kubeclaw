//! The core-written line a completed turn's End carries when the turn created schedules. The text is built by the platform from the
//! stored row (an id, a trigger and a count), never from model text, and is appended once to the End; it is not stored, not shown to
//! a guard and not sent to the model.

use std::sync::Mutex;

/// The most note lines one End carries; the rest are counted in one closing line.
const MAX_LINES: usize = 8;

/// One schedule's note.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreNote {
    pub schedule: uuid::Uuid,
    pub text: String,
}

/// The notes of one turn, in creation order, one per schedule id.
#[derive(Default)]
pub struct CoreNoteBuffer {
    notes: Mutex<Vec<CoreNote>>,
}

impl CoreNoteBuffer {
    /// Adds a note; a second note for the same schedule is ignored.
    pub fn add(&self, n: CoreNote) {
        let mut notes = self.notes.lock().unwrap_or_else(|p| p.into_inner());
        if !notes.iter().any(|k| k.schedule == n.schedule) {
            notes.push(n);
        }
    }

    /// Empties the buffer and returns what it held.
    pub fn take(&self) -> Vec<CoreNote> {
        std::mem::take(&mut *self.notes.lock().unwrap_or_else(|p| p.into_inner()))
    }
}

/// The reply, then (when there are notes) a blank line and up to 8 lines, then `and <k> more schedules were created in this turn.`
/// for the remainder; an empty reply is replaced by the block alone; no notes: the reply unchanged.
pub fn render(reply: String, notes: Vec<CoreNote>) -> String {
    if notes.is_empty() {
        return reply;
    }
    let mut lines: Vec<String> = notes
        .iter()
        .take(MAX_LINES)
        .map(|n| n.text.clone())
        .collect();
    if notes.len() > MAX_LINES {
        lines.push(format!(
            "and {} more schedules were created in this turn.",
            notes.len() - MAX_LINES
        ));
    }
    let block = lines.join("\n");
    if reply.is_empty() {
        block
    } else {
        format!("{reply}\n\n{block}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(i: u128) -> CoreNote {
        CoreNote {
            schedule: uuid::Uuid::from_u128(i),
            text: format!("line {i}"),
        }
    }

    #[test]
    fn render_table() {
        assert_eq!(render("hi".into(), vec![]), "hi");
        assert_eq!(render(String::new(), vec![]), "");
        assert_eq!(render("hi".into(), vec![note(1)]), "hi\n\nline 1");
        assert_eq!(render(String::new(), vec![note(1)]), "line 1");
        let eight: Vec<_> = (1..=8).map(note).collect();
        let out = render("r".into(), eight);
        assert_eq!(out.lines().filter(|l| l.starts_with("line ")).count(), 8);
        assert!(!out.contains("more schedules"));
        let nine: Vec<_> = (1..=9).map(note).collect();
        let out = render("r".into(), nine);
        assert_eq!(out.lines().filter(|l| l.starts_with("line ")).count(), 8);
        assert!(!out.contains("line 9"));
        assert!(out.ends_with("and 1 more schedules were created in this turn."));
        let twelve: Vec<_> = (1..=12).map(note).collect();
        assert!(
            render("r".into(), twelve).ends_with("and 4 more schedules were created in this turn.")
        );
    }

    #[test]
    fn the_buffer_dedupes_by_schedule_and_keeps_creation_order() {
        let b = CoreNoteBuffer::default();
        b.add(note(2));
        b.add(note(1));
        b.add(CoreNote {
            schedule: uuid::Uuid::from_u128(2),
            text: "again".into(),
        });
        let got = b.take();
        assert_eq!(
            got.iter().map(|n| n.text.as_str()).collect::<Vec<_>>(),
            ["line 2", "line 1"]
        );
    }

    #[test]
    fn take_empties_the_buffer() {
        let b = CoreNoteBuffer::default();
        b.add(note(1));
        assert_eq!(b.take().len(), 1);
        assert!(b.take().is_empty());
    }
}
