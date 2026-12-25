//! The text of a covered turn's tool-iteration assistant rows, held back until the reply verdict (hook-extensions spec 4.4).

use kubeclaw_store::conversation::{LoadedContext, StoredMessage};
use serde_json::Value;

/// `(row id, full content)` of every assistant row a covered turn persisted WITHOUT its text block. Lives only in the turn.
#[derive(Debug, Default, Clone)]
pub struct HeldRows(Vec<(i64, Value)>);

impl HeldRows {
    pub fn push(&mut self, id: i64, full: Value) {
        self.0.push((id, full));
    }
    pub fn rows(&self) -> &[(i64, Value)] {
        &self.0
    }
    fn get(&self, id: i64) -> Option<&Value> {
        self.0.iter().find(|(i, _)| *i == id).map(|(_, v)| v)
    }
}

/// `content` with only its `tool_use` blocks and thinking blocks (the text block omitted; thinking is never delivered but the loop
/// needs it to continue); `[]` when `content` is not a block array.
pub fn tool_use_only(content: &Value) -> Value {
    Value::Array(
        content
            .as_array()
            .map(|b| {
                b.iter()
                    .filter(|x| x["type"] == "tool_use" || super::context::is_thinking_block(x))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default(),
    )
}

/// A copy of `messages` in which every held row has only its `tool_use` blocks.
pub fn strip_held(messages: &[StoredMessage], held: &HeldRows) -> Vec<StoredMessage> {
    messages
        .iter()
        .map(|m| {
            let mut m = m.clone();
            if held.get(m.id).is_some() {
                m.content = tool_use_only(&m.content);
            }
            m
        })
        .collect()
}

/// Puts each held row's full content back into `messages` (after a reload from the database). An id that is no longer present
/// (folded into a summary) is skipped: nothing is invented.
pub fn restore_held(messages: &mut [StoredMessage], held: &HeldRows) {
    for m in messages {
        if let Some(full) = held.get(m.id) {
            m.content = full.clone();
        }
    }
}

/// The ONLY context `compact` is ever given in a covered turn: the summary plus a held-text-stripped copy of the messages, so
/// unvetted text can never enter a persisted summary (spec 4.4). `compact` itself has no `HeldRows` parameter.
pub fn summary_source(ctxw: &LoadedContext, held: &HeldRows) -> LoadedContext {
    LoadedContext {
        summary: ctxw.summary.clone(),
        messages: strip_held(&ctxw.messages, held),
        retraction_epoch: ctxw.retraction_epoch,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubeclaw_store::conversation::{LoadedContext, Role, StoredMessage, Summary};
    use serde_json::json;

    fn row(id: i64, role: Role, content: Value) -> StoredMessage {
        StoredMessage {
            id,
            role,
            content,
            prompt_tokens: Some(3),
            sender_principal_id: None,
            sender_username: None,
            sender_native_identity: None,
        }
    }
    fn full(text: &str) -> Value {
        json!([{"type": "text", "text": text}, {"type": "tool_use", "id": "c1", "name": "t", "input": {}}])
    }
    fn held_with(id: i64, text: &str) -> HeldRows {
        let mut h = HeldRows::default();
        h.push(id, full(text));
        h
    }

    #[test]
    fn tool_use_only_keeps_the_tool_use_blocks_in_order_and_nothing_else() {
        let c = json!([{"type": "text", "text": "x"}, {"type": "tool_use", "id": "a", "name": "t", "input": {}},
                       {"type": "other"}, {"type": "tool_use", "id": "b", "name": "t", "input": {}}]);
        assert_eq!(
            tool_use_only(&c),
            json!([{"type": "tool_use", "id": "a", "name": "t", "input": {}}, {"type": "tool_use", "id": "b", "name": "t", "input": {}}])
        );
        assert_eq!(tool_use_only(&json!("not an array")), json!([]));
        assert_eq!(
            tool_use_only(&json!([{"type": "text", "text": "only text"}])),
            json!([])
        );
    }

    #[test]
    fn tool_use_only_keeps_thinking_blocks_with_the_tool_use_blocks() {
        let c = json!([{"type": "thinking", "thinking": "t", "signature": "S"}, {"type": "redacted_thinking", "data": "D"},
                       {"type": "text", "text": "x"}, {"type": "tool_use", "id": "a", "name": "t", "input": {}}]);
        assert_eq!(
            tool_use_only(&c),
            json!([{"type": "thinking", "thinking": "t", "signature": "S"}, {"type": "redacted_thinking", "data": "D"},
                   {"type": "tool_use", "id": "a", "name": "t", "input": {}}])
        );
    }

    #[test]
    fn strip_held_touches_only_held_ids() {
        let messages = vec![
            row(1, Role::User, json!("hi")),
            row(2, Role::Assistant, full("HELD")),
            row(
                3,
                Role::Tool,
                json!([{"type": "tool_result", "tool_use_id": "c1", "content": "r"}]),
            ),
            row(4, Role::Assistant, full("NOT HELD (an earlier turn)")),
        ];
        let stripped = strip_held(&messages, &held_with(2, "HELD"));
        assert_eq!(stripped[1].content, tool_use_only(&full("HELD")));
        assert_eq!(stripped[0], messages[0]);
        assert_eq!(stripped[2], messages[2]);
        assert_eq!(
            stripped[3], messages[3],
            "an unheld assistant row keeps its text"
        );
        assert_eq!(stripped[1].prompt_tokens, Some(3));
        assert_eq!(
            messages[1].content,
            full("HELD"),
            "the input is not mutated"
        );
    }

    #[test]
    fn restore_held_puts_the_full_content_back_and_skips_an_id_that_is_no_longer_there() {
        let db_view = vec![row(2, Role::Assistant, tool_use_only(&full("HELD")))];
        let mut m = db_view.clone();
        restore_held(&mut m, &held_with(2, "HELD"));
        assert_eq!(m[0].content, full("HELD"));
        // a held row already folded into a summary is not in ctxw: nothing to restore, nothing invented
        let mut other = vec![row(9, Role::Assistant, json!([]))];
        restore_held(&mut other, &held_with(2, "HELD"));
        assert_eq!(other, vec![row(9, Role::Assistant, json!([]))]);
    }

    #[test]
    fn summary_source_strips_every_held_row_and_keeps_the_summary() {
        let summary = Summary {
            content: "S".into(),
            covers_through: 1,
            inserted_after: 1,
            retained_message_ids: vec![],
        };
        let ctxw = LoadedContext {
            summary: Some(summary.clone()),
            messages: vec![
                row(2, Role::Assistant, full("HELD-A")),
                row(5, Role::Assistant, full("HELD-B")),
            ],
            retraction_epoch: 0,
        };
        let mut h = held_with(2, "HELD-A");
        h.push(5, full("HELD-B"));
        let src = summary_source(&ctxw, &h);
        assert_eq!(src.summary, Some(summary));
        let wire = format!("{:?}", src.messages);
        assert!(
            !wire.contains("HELD-A") && !wire.contains("HELD-B"),
            "{wire}"
        );
        assert!(wire.contains("tool_use"));
        assert!(
            format!("{:?}", ctxw.messages).contains("HELD-A"),
            "the in-memory context keeps the full rows"
        );
    }

    #[test]
    fn summary_source_keeps_the_epoch() {
        let ctxw = LoadedContext { summary: None, messages: vec![], retraction_epoch: 7 };
        assert_eq!(
            summary_source(&ctxw, &HeldRows::default()).retraction_epoch,
            7,
            "dropping the epoch would make every covered-turn compaction look stale (discarded) or accept a stale one"
        );
    }
}
