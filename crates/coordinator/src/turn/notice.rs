//! Hook notices buffered during a turn (docs/specs/2026-10-30-v2-hook-notices.md 4.5). `TurnTrail` owns one [`NoticeBuffer`]; the
//! turn adds the notices its `on_tool_result` and `on_turn_post` hooks returned and enqueues the lot in ONE transaction right after
//! `run_turn_post_hooks` returns, so the turn's End has always been sent first. The buffer outlives a dropped turn body (it lives on
//! the trail), but a coordinator crash before Step 10 loses it (documented).
use std::collections::BTreeMap;
use std::sync::Mutex;

use kubeclaw_store::hook_notice::{self as store, NewNotice};

use super::hooks::Notice;
use super::{TurnContext, TurnDeps};

/// At most one notice per (hook, capability); the first wins. Ordered by (hook, capability) so a drain is deterministic.
#[derive(Default)]
pub struct NoticeBuffer {
    by_key: Mutex<BTreeMap<(&'static str, String), String>>,
}

impl NoticeBuffer {
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<(&'static str, String), String>> {
        self.by_key.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn add(&self, n: Notice) {
        self.lock().entry((n.hook, n.capability)).or_insert(n.text);
    }

    pub fn drain(&self) -> Vec<Notice> {
        std::mem::take(&mut *self.lock())
            .into_iter()
            .map(|((hook, capability), text)| Notice { capability, hook, text })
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
    if batch.is_empty() {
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

    #[test]
    fn the_first_notice_per_hook_and_capability_wins() {
        let b = NoticeBuffer::default();
        b.add(n("echo", "kubeclaw/on_tool_result", "first"));
        b.add(n("echo", "kubeclaw/on_tool_result", "second"));
        let got = b.drain();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].text, "first");
    }

    #[test]
    fn distinct_hooks_and_capabilities_coexist_in_a_stable_order() {
        let b = NoticeBuffer::default();
        b.add(n("zeta", "kubeclaw/on_turn_post", "z-post"));
        b.add(n("echo", "kubeclaw/on_turn_post", "e-post"));
        b.add(n("echo", "kubeclaw/on_tool_result", "e-res"));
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
        b.add(n("echo", "kubeclaw/on_turn_post", "a"));
        assert_eq!(b.drain().len(), 1);
        assert!(b.drain().is_empty(), "drained");
        b.add(n("echo", "kubeclaw/on_turn_post", "b"));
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
