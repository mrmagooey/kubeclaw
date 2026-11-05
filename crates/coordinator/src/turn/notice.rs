//! Hook notices buffered during a turn (docs/specs/2026-10-30-v2-hook-notices.md 4.5). `TurnTrail` owns one [`NoticeBuffer`]; the
//! turn adds the notices its `on_tool_result` and `on_turn_post` hooks returned and enqueues the lot in ONE transaction right after
//! `run_turn_post_hooks` returns, so the turn's End has always been sent first. The buffer outlives a dropped turn body (it lives on
//! the trail), but a coordinator crash before Step 10 loses it (documented).
use std::collections::BTreeMap;
use std::sync::Mutex;

use super::hooks::Notice;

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
}
