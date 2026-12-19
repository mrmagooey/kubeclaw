//! Hook notices buffered during a turn (docs/specs/2026-10-30-v2-hook-notices.md 4.5). `TurnTrail` owns one [`NoticeBuffer`]; the
//! turn adds the notices its `on_tool_result` and `on_turn_post` hooks returned and enqueues the lot in ONE transaction right after
//! `run_turn_post_hooks` returns, so the turn's End has always been sent first. The buffer outlives a dropped turn body (it lives on
//! the trail), but a coordinator crash before Step 10 loses it (documented).
//!
//! Every notice carries the position it was produced at, so the outcome of a turn whose tool calls ran concurrently equals the
//! sequential outcome whatever order they finished in (docs/specs/2026-11-08-v2-parallel-tool-calls.md 9.2).
use std::collections::BTreeMap;
use std::sync::Mutex;

use kubeclaw_store::hook_notice::{self as store, NewNotice};

use super::hooks::Notice;
use super::{TurnContext, TurnDeps};

/// Where a notice was produced: `(batch, call)`, compared lexicographically. Tool batches are numbered from 1 (one per model reply that
/// made tool calls) and `call` is the call's index in that batch.
pub type NoticePos = (u32, u32);

/// The task-delivery path (`run_turn_body`, before the tool loop): below every batch position, so a delivery notice beats a batch notice
/// of the same key, as it did when the delivery path simply ran first.
pub const DELIVERY_POS: NoticePos = (0, 0);

/// `on_turn_post` and anything after the batches: above every batch position, so it loses to any batch notice of the same key.
pub const POST_POS: NoticePos = (u32::MAX, u32::MAX);

type Buffered = BTreeMap<(&'static str, String), (NoticePos, String)>;

/// At most one notice per (hook, capability); the LOWEST position wins, the first added on a tie. Ordered by (hook, capability) so a drain
/// is deterministic.
#[derive(Default)]
pub struct NoticeBuffer {
    by_key: Mutex<Buffered>,
}

impl NoticeBuffer {
    fn lock(&self) -> std::sync::MutexGuard<'_, Buffered> {
        self.by_key.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Buffers `n` produced at `pos`; replaces the key's current notice only when `pos` is strictly lower.
    pub fn add_at(&self, n: Notice, pos: NoticePos) {
        use std::collections::btree_map::Entry;
        match self.lock().entry((n.hook, n.capability)) {
            Entry::Vacant(v) => {
                v.insert((pos, n.text));
            }
            Entry::Occupied(mut o) => {
                if pos < o.get().0 {
                    o.insert((pos, n.text));
                }
            }
        }
    }

    /// Drops the notices of batch `batch` produced by a call after index `call`: the calls of a failed batch whose results were
    /// replaced by a synthetic text. Earlier batches, the delivery path and `on_turn_post` are untouched.
    pub fn drop_after(&self, batch: u32, call: u32) {
        self.lock().retain(|_, (pos, _)| !(pos.0 == batch && pos.1 > call));
    }

    pub fn drain(&self) -> Vec<Notice> {
        std::mem::take(&mut *self.lock())
            .into_iter()
            .map(|((hook, capability), (_, text))| Notice { capability, hook, text })
            .collect()
    }
}

/// The rows for one turn's buffered notices: one dedupe key per (turn, hook, capability), `turn_ref` the turn id as the
/// coordinator knows it (the store writes the `turn_id` column only when it is a UUID and audits the raw string).
pub fn to_new_notices(
    principal: uuid::Uuid,
    channel_instance: &str,
    conversation_ref: &str,
    turn_id: &str,
    notices: Vec<Notice>,
) -> Vec<NewNotice> {
    notices
        .into_iter()
        .map(|n| {
            let dedupe_key = store::turn_dedupe_key(turn_id, n.hook, &n.capability);
            NewNotice {
                principal,
                capability: n.capability,
                hook: n.hook.to_string(),
                channel_instance: channel_instance.to_string(),
                conversation_ref: conversation_ref.to_string(),
                turn_ref: Some(turn_id.to_string()),
                text: n.text,
                dedupe_key,
            }
        })
        .collect()
}

/// Inserts the buffer's notices in ONE transaction (dedupe, rate limit and audit are the store's). A store failure is logged with
/// ids and reason only, never the text, and loses this batch; it never changes the turn's outcome.
pub async fn enqueue_buffered(deps: &TurnDeps, ctx: &TurnContext, buf: &NoticeBuffer) {
    let batch = to_new_notices(ctx.principal.0, &ctx.channel_instance, &ctx.conversation_ref, &ctx.turn_id.0, buf.drain());
    // The system API channel has no adapter to show a notice (docs/specs/2026-12-02-v2-agent-run-api.md 10.3).
    if batch.is_empty() || ctx.channel_instance == kubeclaw_store::registry::API_CHANNEL_INSTANCE {
        return;
    }
    // W28: owner admission before the enqueue; a fenced turn queues nothing (its successor's own notices are the ones to show).
    if super::durable::admit(deps, ctx).is_err() {
        tracing::info!(turn_id = %ctx.turn_id.0, notices = batch.len(), "hook notices dropped: the turn is fenced");
        return;
    }
    if let Err(e) = store::enqueue(&deps.pool, &batch).await {
        tracing::error!(error = ?e, turn_id = %ctx.turn_id.0, notices = batch.len(), "queueing hook notices failed; they are lost");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(cap: &str, hook: &'static str, text: &str) -> super::super::hooks::Notice {
        super::super::hooks::Notice { capability: cap.into(), hook, text: text.into() }
    }

    const RES: &str = "kubeclaw/on_tool_result";
    const POST: &str = "kubeclaw/on_turn_post";

    fn texts(b: &NoticeBuffer) -> Vec<(String, String)> {
        b.drain().into_iter().map(|x| (x.capability, x.text)).collect()
    }

    #[test]
    fn the_first_notice_per_hook_and_capability_wins_on_an_equal_position() {
        let b = NoticeBuffer::default();
        b.add_at(n("echo", RES, "first"), (1, 0));
        b.add_at(n("echo", RES, "second"), (1, 0));
        let got = b.drain();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].text, "first");
    }

    #[test]
    fn an_equal_position_keeps_the_first() {
        let b = NoticeBuffer::default();
        b.add_at(n("echo", RES, "a"), (2, 3));
        b.add_at(n("echo", RES, "b"), (2, 3));
        b.add_at(n("echo", RES, "c"), (2, 3));
        assert_eq!(texts(&b), vec![("echo".to_string(), "a".to_string())]);
    }

    #[test]
    fn the_lowest_position_wins_whatever_the_order_added() {
        for order in [[(1, 2), (1, 1)], [(1, 1), (1, 2)]] {
            let b = NoticeBuffer::default();
            for pos in order {
                b.add_at(n("echo", RES, &format!("at-{}-{}", pos.0, pos.1)), pos);
            }
            assert_eq!(texts(&b), vec![("echo".to_string(), "at-1-1".to_string())], "added as {order:?}");
        }
    }

    #[test]
    fn an_earlier_batch_beats_a_later_batch() {
        // (1, 3) is a later CALL but an earlier BATCH than (2, 0): batches compare first.
        for order in [[(1, 3), (2, 0)], [(2, 0), (1, 3)]] {
            let b = NoticeBuffer::default();
            for pos in order {
                b.add_at(n("echo", RES, &format!("at-{}-{}", pos.0, pos.1)), pos);
            }
            assert_eq!(texts(&b)[0].1, "at-1-3", "added as {order:?}");
        }
    }

    #[test]
    fn a_delivery_notice_beats_a_batch_notice_with_the_same_key() {
        for order in [[DELIVERY_POS, (1, 0)], [(1, 0), DELIVERY_POS]] {
            let b = NoticeBuffer::default();
            for pos in order {
                b.add_at(n("echo", RES, if pos == DELIVERY_POS { "delivery" } else { "batch" }), pos);
            }
            b.drop_after(1, 0);
            assert_eq!(texts(&b), vec![("echo".to_string(), "delivery".to_string())], "added as {order:?}; drop_after(1, 0) leaves it");
        }
    }

    #[test]
    fn an_on_turn_post_notice_loses_to_any_batch_notice() {
        for order in [[POST_POS, (1, 0)], [(1, 0), POST_POS]] {
            let b = NoticeBuffer::default();
            for pos in order {
                b.add_at(n("echo", POST, if pos == POST_POS { "post" } else { "batch" }), pos);
            }
            assert_eq!(texts(&b)[0].1, "batch", "added as {order:?}");
        }
        // positive control: a batch notice of ANOTHER key is untouched by the post notice
        let b = NoticeBuffer::default();
        b.add_at(n("echo", POST, "post"), POST_POS);
        b.add_at(n("zeta", POST, "other"), (1, 0));
        assert_eq!(texts(&b), vec![("echo".to_string(), "post".to_string()), ("zeta".to_string(), "other".to_string())]);
    }

    #[test]
    fn drop_after_touches_only_the_failing_batch() {
        let b = NoticeBuffer::default();
        b.add_at(n("early", RES, "batch1"), (1, 3));
        b.add_at(n("delivery", RES, "delivery"), DELIVERY_POS);
        b.add_at(n("post", POST, "post"), POST_POS);
        b.add_at(n("stays", RES, "at-2-0"), (2, 0));
        b.add_at(n("removed", RES, "at-2-1"), (2, 1));
        b.drop_after(2, 0);
        let got: Vec<String> = b.drain().into_iter().map(|x| x.capability).collect();
        assert_eq!(
            got,
            vec!["delivery", "early", "stays", "post"],
            "(2,1) is gone; (2,0), an earlier batch, (0,0) and (MAX,MAX) stay (drained in key order: the tool_result hook, then on_turn_post)"
        );
    }

    #[test]
    fn distinct_hooks_and_capabilities_coexist_in_a_stable_order() {
        let b = NoticeBuffer::default();
        b.add_at(n("zeta", "kubeclaw/on_turn_post", "z-post"), POST_POS);
        b.add_at(n("echo", "kubeclaw/on_turn_post", "e-post"), POST_POS);
        b.add_at(n("echo", "kubeclaw/on_tool_result", "e-res"), (1, 0));
        let got: Vec<(String, &str, String)> = b.drain().into_iter().map(|x| (x.capability, x.hook, x.text)).collect();
        assert_eq!(
            got,
            vec![
                ("echo".to_string(), "kubeclaw/on_tool_result", "e-res".to_string()),
                ("echo".to_string(), "kubeclaw/on_turn_post", "e-post".to_string()),
                ("zeta".to_string(), "kubeclaw/on_turn_post", "z-post".to_string()),
            ]
        );
    }

    #[test]
    fn drain_empties_the_buffer_and_a_later_notice_starts_fresh() {
        let b = NoticeBuffer::default();
        b.add_at(n("echo", "kubeclaw/on_turn_post", "a"), POST_POS);
        assert_eq!(b.drain().len(), 1);
        assert!(b.drain().is_empty(), "drained");
        b.add_at(n("echo", "kubeclaw/on_turn_post", "b"), POST_POS);
        assert_eq!(b.drain()[0].text, "b");
    }

    #[test]
    fn to_new_notices_builds_the_documented_rows_and_keys() {
        let principal = uuid::Uuid::new_v4();
        let got = to_new_notices(
            principal,
            "chan-1",
            "room",
            "turn-7",
            vec![n("echo", "kubeclaw/on_tool_result", "seen"), n("echo", "kubeclaw/on_turn_post", "done")],
        );
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].dedupe_key, "turn:turn-7:kubeclaw/on_tool_result:echo");
        assert_eq!(got[1].dedupe_key, "turn:turn-7:kubeclaw/on_turn_post:echo");
        assert_ne!(got[0].dedupe_key, got[1].dedupe_key, "on_tool_result and on_turn_post of one capability are distinct keys");
        for g in &got {
            assert_eq!((g.principal, g.channel_instance.as_str(), g.conversation_ref.as_str()), (principal, "chan-1", "room"));
            assert_eq!(g.turn_ref.as_deref(), Some("turn-7"));
            assert_eq!(g.capability, "echo");
        }
        assert_eq!((got[0].hook.as_str(), got[0].text.as_str()), ("kubeclaw/on_tool_result", "seen"));
    }
}
