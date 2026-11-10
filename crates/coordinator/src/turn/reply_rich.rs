//! The reply guard's view of a turn's rich output (docs/specs/2026-11-10-v2-reply-guard-rich.md sections 4 and 5).
//!
//! A [`RichReview`] is built once per covered turn from the turn's [`TurnRichState`] and renders, for each `on_turn_reply` row that opted
//! in with `include_rich`, the `rich` member of that row's arguments under THAT row's byte budget, so the row's payload can never exceed
//! the inline ceiling. It is pure apart from [`load_bound_bytes`], the one database read: the bytes of a finished background task's output
//! file, which the turn holds only by reference.

use std::borrow::Cow;

use base64::Engine;
use serde_json::{Map, Value};

use super::hooks::MAX_INLINE_CONTENT_BYTES;
use super::rich::TurnRichState;

/// The most raw attachment bytes one row's `rich` may inline, before the room left under the inline ceiling is considered.
pub const REPLY_RICH_RAW_BUDGET_BYTES: usize = 4 * 1024 * 1024;
/// Bytes kept free under the inline ceiling for the JSON the budget does not model (the `data_omitted` flags, the `"data":""` keys).
pub const REPLY_RICH_ENVELOPE_MARGIN_BYTES: usize = 64 * 1024;
/// `,"rich":` as serialised after the base payload.
const RICH_KEY_BYTES: usize = 8;

/// One reviewed attachment, in review order.
struct ReviewItem<'a> {
    /// `"task"` for a bound ref (a finished background task's output file), `"tool"` for a staged delivery.
    source: &'static str,
    name: Option<&'a str>,
    mime: &'a str,
    size: usize,
    sha256: &'a str,
    /// A delivery's bytes (borrowed from the turn's state); a bound ref's once [`load_bound_bytes`] fetched them.
    bytes: Option<Cow<'a, [u8]>>,
}

/// The set a reply guard reviews: bound refs, then staged deliveries, then links.
pub struct RichReview<'a> {
    items: Vec<ReviewItem<'a>>,
    /// `(uri, title)`; an empty title is absent.
    links: Vec<(&'a str, &'a str)>,
    /// How many leading items are bound refs (their bytes are not in memory until loaded).
    bound: usize,
}

impl<'a> RichReview<'a> {
    pub fn from_state(state: &'a TurnRichState) -> RichReview<'a> {
        let mut items = Vec::new();
        for r in state.bound() {
            items.push(ReviewItem {
                source: "task",
                name: (!r.name.is_empty()).then_some(r.name.as_str()),
                mime: &r.mime,
                size: r.size as usize,
                sha256: &r.sha256,
                bytes: None,
            });
        }
        let bound = items.len();
        for d in state.deliveries() {
            items.push(ReviewItem {
                source: "tool",
                name: d.name.as_deref(),
                mime: &d.mime,
                size: d.bytes.len(),
                sha256: &d.sha256,
                bytes: Some(Cow::Borrowed(d.bytes.as_slice())),
            });
        }
        let links = state.links().iter().map(|l| (l.uri.as_str(), l.title.as_str())).collect();
        RichReview { items, links, bound }
    }

    /// No attachment and no link.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty() && self.links.is_empty()
    }

    /// The `rich` value for a row whose raw budget is `budget`. `None` is the skeleton: metadata and links only, no `data` and no
    /// `data_omitted`. With a budget, the items are walked in order: an item whose bytes are loaded and whose length fits what is left
    /// carries `data` (standard base64) and spends it; any other item carries `data_omitted: true` and the walk goes on, so a large item
    /// never hides the small ones after it.
    pub fn value(&self, budget: Option<usize>) -> Value {
        let inline = budget.map(|b| self.walk(b, false));
        let attachments: Vec<Value> = self
            .items
            .iter()
            .enumerate()
            .map(|(i, it)| {
                let mut o = Map::new();
                o.insert("source".into(), Value::from(it.source));
                if let Some(n) = it.name {
                    o.insert("name".into(), Value::from(n));
                }
                o.insert("mimeType".into(), Value::from(it.mime));
                o.insert("size".into(), Value::from(it.size));
                o.insert("sha256".into(), Value::from(it.sha256));
                if let Some(inline) = &inline {
                    match (&it.bytes, inline[i]) {
                        (Some(b), true) => {
                            o.insert("data".into(), Value::from(base64::engine::general_purpose::STANDARD.encode(&b[..])));
                        }
                        _ => {
                            o.insert("data_omitted".into(), Value::from(true));
                        }
                    }
                }
                Value::Object(o)
            })
            .collect();
        let links: Vec<Value> = self
            .links
            .iter()
            .map(|(uri, title)| {
                let mut o = Map::new();
                o.insert("uri".into(), Value::from(*uri));
                if !title.is_empty() {
                    o.insert("title".into(), Value::from(*title));
                }
                Value::Object(o)
            })
            .collect();
        let mut rich = Map::new();
        rich.insert("attachments".into(), Value::Array(attachments));
        rich.insert("links".into(), Value::Array(links));
        Value::Object(rich)
    }

    /// THE greedy budget walk, shared by [`Self::value`] and [`Self::fitting`]: per item, whether a row with `budget` raw bytes inlines it.
    /// Items are taken in order; one whose size fits what is left spends it, any other is skipped and the walk goes on, so a large item
    /// never hides the small ones after it. An item whose bytes are not in memory is never inlined unless `assume_loaded` (the read
    /// selection asks what WOULD be inlined once loaded).
    fn walk(&self, budget: usize, assume_loaded: bool) -> Vec<bool> {
        let mut left = budget;
        self.items
            .iter()
            .map(|it| {
                let fits = (assume_loaded || it.bytes.is_some()) && it.size <= left;
                if fits {
                    left -= it.size;
                }
                fits
            })
            .collect()
    }

    /// Serialised length of the skeleton (`value(None)`).
    pub fn skeleton_bytes(&self) -> usize {
        serde_json::to_vec(&self.value(None)).map(|v| v.len()).unwrap_or(usize::MAX / 4)
    }

    /// The raw byte budget of a row whose base payload (`turn_kind`, `reply`, optional `text`, no `rich`) serialises to `base_len` bytes:
    /// `min(4 MiB, (8 MiB - (base_len + 8 + skeleton) - 64 KiB) * 3 / 4)`, saturating at 0. Base64 inflates by 4/3, so the walk keeps the
    /// row's payload under the inline ceiling by construction.
    pub fn budget_for(&self, base_len: usize) -> usize {
        let skeleton = base_len.saturating_add(RICH_KEY_BYTES).saturating_add(self.skeleton_bytes());
        let remaining = MAX_INLINE_CONTENT_BYTES
            .saturating_sub(skeleton)
            .saturating_sub(REPLY_RICH_ENVELOPE_MARGIN_BYTES);
        REPLY_RICH_RAW_BUDGET_BYTES.min(remaining * 3 / 4)
    }

    /// Adds `rich` to `payload` (a row's base payload) under that row's budget.
    pub fn attach(&self, payload: &mut Value) -> anyhow::Result<()> {
        let base_len = serde_json::to_vec(&*payload)
            .map_err(|e| anyhow::anyhow!("serialising hook payload: {e}"))?
            .len();
        payload["rich"] = self.value(Some(self.budget_for(base_len)));
        Ok(())
    }

    /// The indices of the BOUND items a row with `budget` would inline if their bytes were loaded (deliveries are already in memory and
    /// spend the budget too).
    fn fitting(&self, budget: usize) -> Vec<usize> {
        let inline = self.walk(budget, true);
        (0..self.bound).filter(|i| inline[*i]).collect()
    }

    /// The union of [`Self::fitting`] over the distinct `budgets`: each bound item to read, once, in index order.
    fn wanted(&self, budgets: &[usize]) -> Vec<usize> {
        let mut want: Vec<usize> = budgets.iter().flat_map(|b| self.fitting(*b)).collect();
        want.sort_unstable();
        want.dedup();
        want
    }
}

/// Loads the bytes of every bound item that ANY of `budgets` would inline (the union of the distinct rows' walks: a greedy walk with a
/// smaller budget can inline an item a larger walk skipped), once each. An item no row could inline is never read. A read error, a
/// missing blob or a length different from the ref's `size` is an error: the caller then treats `rich` as unavailable for every row.
pub async fn load_bound_bytes(
    pool: &sqlx::PgPool,
    channel_instance: &str,
    review: &mut RichReview<'_>,
    budgets: &[usize],
) -> anyhow::Result<()> {
    for i in review.wanted(budgets) {
        let (sha, size) = (review.items[i].sha256.to_string(), review.items[i].size);
        let bytes = kubeclaw_store::attachment::fetch_blob_bytes(pool, channel_instance, &sha)
            .await?
            .ok_or_else(|| anyhow::anyhow!("bound attachment blob {sha} is missing"))?;
        anyhow::ensure!(
            bytes.len() == size,
            "bound attachment blob {sha} holds {} bytes, its ref says {size}",
            bytes.len()
        );
        review.items[i].bytes = Some(Cow::Owned(bytes));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::rich::normalize_tool_content;
    use kubeclaw_proto::channel::AttachmentRef;
    use serde_json::json;

    fn b64(b: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(b)
    }

    /// PNG magic, zero-padded to exactly `n` bytes (distinct `n` are distinct blobs).
    fn png(n: usize) -> Vec<u8> {
        let mut v = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        v.resize(n.max(8), 0);
        v
    }

    fn user_png(bytes: &[u8]) -> Value {
        json!({"type": "image", "data": b64(bytes), "mimeType": "image/png", "annotations": {"audience": ["user"]}})
    }

    fn link(uri: &str, title: &str) -> Value {
        json!({"type": "resource_link", "uri": uri, "title": title})
    }

    fn state_with(blocks: Vec<Value>) -> TurnRichState {
        let mut s = TurnRichState::default();
        normalize_tool_content("t1", &json!({"content": blocks, "isError": false}), &mut s, true);
        s
    }

    fn task_ref(sha: &str, name: &str, size: u64) -> AttachmentRef {
        AttachmentRef { uri: format!("blob:sha256:{sha}"), name: name.into(), mime: "text/plain".into(), size, sha256: sha.into() }
    }

    #[test]
    fn the_view_is_ordered_bound_then_tool_then_links_and_omits_absent_names() {
        let mut state = state_with(vec![user_png(&png(70)), link("https://example.com/a", "A"), link("https://example.com/b", "")]);
        state.set_bound(vec![task_ref(&"b".repeat(64), "output.txt", 5)]);
        let mut review = RichReview::from_state(&state);
        review.items[0].bytes = Some(Cow::Owned(b"hello".to_vec())); // as if load_bound_bytes had run
        let v = review.value(Some(1 << 20));
        assert_eq!(
            v["attachments"][0],
            json!({"source": "task", "name": "output.txt", "mimeType": "text/plain", "size": 5, "sha256": "b".repeat(64), "data": b64(b"hello")}),
            "bound refs come first"
        );
        let tool = &v["attachments"][1];
        assert_eq!((tool["source"].as_str(), tool["mimeType"].as_str(), tool["size"].as_u64()), (Some("tool"), Some("image/png"), Some(70)));
        assert!(tool.get("name").is_none(), "an unnamed delivery has no name key: {tool}");
        assert_eq!(tool["data"], b64(&png(70)));
        assert_eq!(tool["sha256"].as_str().unwrap().len(), 64);
        assert_eq!(v["links"], json!([{"uri": "https://example.com/a", "title": "A"}, {"uri": "https://example.com/b"}]), "an empty title is absent");
        assert_eq!(v["attachments"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn an_unloaded_bound_item_is_omitted_even_with_budget() {
        let mut state = TurnRichState::default();
        state.set_bound(vec![task_ref(&"c".repeat(64), "output.txt", 5)]);
        let review = RichReview::from_state(&state);
        let v = review.value(Some(1 << 20));
        assert_eq!(v["attachments"][0]["data_omitted"], true);
        assert!(v["attachments"][0].get("data").is_none());
    }

    #[test]
    fn a_budget_of_exactly_four_mib_fits_and_one_byte_more_is_omitted() {
        let state = state_with(vec![user_png(&png(4 * 1024 * 1024))]);
        let review = RichReview::from_state(&state);
        assert_eq!(review.budget_for(60), REPLY_RICH_RAW_BUDGET_BYTES, "a small reply leaves the full 4 MiB");
        let v = review.value(Some(review.budget_for(60)));
        assert!(v["attachments"][0]["data"].is_string(), "exactly 4 MiB fits");
        assert!(v["attachments"][0].get("data_omitted").is_none());
        let state = state_with(vec![user_png(&png(4 * 1024 * 1024 + 1))]);
        let review = RichReview::from_state(&state);
        let v = review.value(Some(review.budget_for(60)));
        assert_eq!(v["attachments"][0]["data_omitted"], true, "one byte more is omitted whole, never cut");
        assert!(v["attachments"][0].get("data").is_none());
    }

    #[test]
    fn a_large_item_is_omitted_and_the_walk_continues_to_later_small_ones() {
        let state = state_with(vec![user_png(&png(3 * 1024 * 1024)), user_png(&png(2 * 1024 * 1024)), user_png(&png(100))]);
        let review = RichReview::from_state(&state);
        let v = review.value(Some(4 * 1024 * 1024));
        let omitted: Vec<bool> = v["attachments"].as_array().unwrap().iter().map(|a| a.get("data_omitted").is_some()).collect();
        assert_eq!(omitted, vec![false, true, false], "3 MiB fits, 2 MiB no longer does, 100 bytes still does");
        // the skeleton (no budget) carries neither flag
        let s = review.value(None);
        assert!(s["attachments"].as_array().unwrap().iter().all(|a| a.get("data").is_none() && a.get("data_omitted").is_none()));
    }

    #[test]
    fn the_budget_shrinks_with_the_base_payload_and_a_7_9_mib_reply_omits_every_item_within_the_ceiling() {
        let state = state_with(vec![user_png(&png(100 * 1024)), user_png(&png(100 * 1024 + 1))]);
        let review = RichReview::from_state(&state);
        let reply = "x".repeat(8_283_000);
        let mut payload = json!({"turn_kind": "inbound", "reply": reply});
        let base_len = serde_json::to_vec(&payload).unwrap().len();
        let sk = review.skeleton_bytes();
        let remaining = MAX_INLINE_CONTENT_BYTES - (base_len + 8 + sk) - REPLY_RICH_ENVELOPE_MARGIN_BYTES;
        assert_eq!(review.budget_for(base_len), REPLY_RICH_RAW_BUDGET_BYTES.min(remaining * 3 / 4), "the documented formula");
        assert!(review.budget_for(base_len) < 100 * 1024, "{}", review.budget_for(base_len));
        review.attach(&mut payload).unwrap();
        assert!(serde_json::to_vec(&payload).unwrap().len() <= MAX_INLINE_CONTENT_BYTES, "the row payload stays under the inline ceiling");
        assert!(payload["rich"]["attachments"].as_array().unwrap().iter().all(|a| a["data_omitted"] == true), "every item is omitted");
        // a reply at the ceiling leaves no budget at all (saturating), and a zero budget inlines nothing
        assert_eq!(review.budget_for(MAX_INLINE_CONTENT_BYTES), 0);
        assert_eq!(review.budget_for(usize::MAX), 0);
        let v = review.value(Some(0));
        assert!(v["attachments"].as_array().unwrap().iter().all(|a| a["data_omitted"] == true));
    }

    #[test]
    fn the_flags_and_data_keys_of_a_full_view_stay_inside_the_margin() {
        let mut blocks: Vec<Value> = (0..6).map(|i| user_png(&png(20 + i))).collect();
        for i in 0..20 {
            let uri = format!("https://example.com/{i}/{}", "a".repeat(2048 - 30));
            blocks.push(link(&uri, &"t".repeat(200)));
        }
        let mut state = state_with(blocks);
        let refs: Vec<AttachmentRef> = (0..4).map(|i| task_ref(&format!("{i}").repeat(64), &"n".repeat(255), 30 + i)).collect();
        for r in refs {
            assert!(state.push_bound(r));
        }
        let mut review = RichReview::from_state(&state);
        assert_eq!((review.items.len(), review.links.len()), (10, 20), "the caps are the maximum the view can carry");
        let mut raw = 0usize;
        for it in review.items.iter_mut().take(4) {
            it.bytes = Some(Cow::Owned(vec![7u8; it.size])); // as if load_bound_bytes had run
        }
        for it in &review.items {
            raw += it.size;
        }
        // The budget accounts for the skeleton and for 4/3 of the raw bytes. Whatever else the serialised view carries (the `"data":""`
        // quoting, the `data_omitted` flags, base64 padding) is what the margin must cover: measure it on the real output, for both the
        // all-inlined and the all-omitted shape.
        let skeleton = review.skeleton_bytes();
        let full = serde_json::to_vec(&review.value(Some(REPLY_RICH_RAW_BUDGET_BYTES))).unwrap().len();
        let omitted = serde_json::to_vec(&review.value(Some(0))).unwrap().len();
        assert!(review.value(Some(REPLY_RICH_RAW_BUDGET_BYTES))["attachments"].as_array().unwrap().iter().all(|a| a.get("data").is_some()));
        let unaccounted_full = full - skeleton - raw * 4 / 3;
        let unaccounted_omitted = omitted - skeleton;
        assert!(unaccounted_full > 0 && unaccounted_omitted > 0, "the measurement sees the keys: {unaccounted_full} {unaccounted_omitted}");
        assert!(unaccounted_full < REPLY_RICH_ENVELOPE_MARGIN_BYTES, "{unaccounted_full}");
        assert!(unaccounted_omitted < REPLY_RICH_ENVELOPE_MARGIN_BYTES, "{unaccounted_omitted}");
    }

    /// Pads `reply` so the row's base payload serialises to exactly `base` bytes.
    fn payload_with_base(base: usize) -> Value {
        let empty = json!({"turn_kind": "inbound", "reply": ""});
        let fixed = serde_json::to_vec(&empty).unwrap().len();
        json!({"turn_kind": "inbound", "reply": "x".repeat(base - fixed)})
    }

    #[test]
    fn the_shrinking_budget_inlines_an_item_that_fits_omits_one_byte_more_and_the_payload_never_passes_the_ceiling() {
        // For item sizes of every residue mod 3 and base payloads swept across the point where the budget crosses the item's size: the
        // item carries `data` exactly when `size <= budget_for(base)`, and the serialised row payload is always within the ceiling, with
        // data inlined within a few bytes of it.
        for n in [200_000usize, 200_001, 200_002] {
            let state = state_with(vec![user_png(&png(n))]);
            let review = RichReview::from_state(&state);
            let sk = review.skeleton_bytes();
            let need = (n * 4).div_ceil(3); // ceil(4n/3): the `remaining` that yields a budget of n
            let base0 = MAX_INLINE_CONTENT_BYTES - REPLY_RICH_ENVELOPE_MARGIN_BYTES - RICH_KEY_BYTES - sk - need;
            let (mut fit, mut omit, mut largest) = (false, false, 0usize);
            for base in (base0 - 8)..(base0 + 8) {
                let mut payload = payload_with_base(base);
                let b = review.budget_for(base);
                review.attach(&mut payload).unwrap();
                let len = serde_json::to_vec(&payload).unwrap().len();
                assert!(len <= MAX_INLINE_CONTENT_BYTES, "n={n} base={base}: {len}");
                let has_data = payload["rich"]["attachments"][0].get("data").is_some();
                assert_eq!(has_data, n <= b, "n={n} base={base} budget={b}");
                if has_data {
                    fit = true;
                    largest = largest.max(len);
                } else {
                    omit = true;
                    assert_eq!(payload["rich"]["attachments"][0]["data_omitted"], true);
                }
            }
            assert!(fit && omit, "n={n}: the sweep must cross the boundary (fit={fit}, omit={omit})");
            assert!(largest > MAX_INLINE_CONTENT_BYTES - REPLY_RICH_ENVELOPE_MARGIN_BYTES - 1024, "n={n}: data really was inlined near the ceiling: {largest}");
        }
    }

    #[test]
    fn a_reply_within_the_skeleton_of_the_ceiling_saturates_the_budget_and_the_row_can_pass_it() {
        // The one window where "under the ceiling by construction" does not hold: the metadata alone no longer fits. Documented limit.
        let state = state_with(vec![user_png(&png(100))]);
        let review = RichReview::from_state(&state);
        let sk = review.skeleton_bytes();
        let base = MAX_INLINE_CONTENT_BYTES - RICH_KEY_BYTES - sk + 1;
        assert_eq!(review.budget_for(base), 0);
        let mut payload = payload_with_base(base);
        review.attach(&mut payload).unwrap();
        assert!(serde_json::to_vec(&payload).unwrap().len() > MAX_INLINE_CONTENT_BYTES);
        assert_eq!(payload["rich"]["attachments"][0]["data_omitted"], true);
    }

    #[test]
    fn fitting_selects_only_bound_items_a_walk_would_inline() {
        let mut state = TurnRichState::default();
        assert!(state.push_bound(task_ref(&"1".repeat(64), "a", 3 * 1024 * 1024)));
        assert!(state.push_bound(task_ref(&"2".repeat(64), "b", 2 * 1024 * 1024)));
        assert!(state.push_bound(task_ref(&"3".repeat(64), "c", 100 * 1024)));
        let review = RichReview::from_state(&state);
        assert_eq!(review.fitting(4 * 1024 * 1024), vec![0, 2], "3 MiB fits, 2 MiB does not, 100 KiB does");
        assert_eq!(review.fitting(2 * 1024 * 1024), vec![1], "a smaller budget skips the first and inlines the second");
        assert_eq!(review.fitting(0), Vec::<usize>::new());
        assert_eq!(review.fitting(10), Vec::<usize>::new(), "nothing that does not fit is ever selected");
        // a delivery spends the budget but is never selected for a read
        let mut state = state_with(vec![user_png(&png(3 * 1024 * 1024))]);
        state.set_bound(vec![task_ref(&"4".repeat(64), "d", 2 * 1024 * 1024)]);
        let review = RichReview::from_state(&state);
        assert_eq!(review.items[0].source, "task", "bound refs lead");
        assert_eq!(review.fitting(4 * 1024 * 1024), vec![0]);
        assert_eq!(review.fitting(2 * 1024 * 1024 + 1), vec![0]);
    }

    #[test]
    fn two_row_budgets_select_different_bound_items_and_the_union_is_wanted_once_each() {
        let mut state = TurnRichState::default();
        assert!(state.push_bound(task_ref(&"1".repeat(64), "a", 3000)));
        assert!(state.push_bound(task_ref(&"2".repeat(64), "b", 2000)));
        assert!(state.push_bound(task_ref(&"3".repeat(64), "c", 100)));
        let review = RichReview::from_state(&state);
        assert_eq!(review.fitting(4000), vec![0, 2]);
        assert_eq!(review.fitting(2500), vec![1, 2]);
        assert_eq!(review.wanted(&[4000, 2500, 4000]), vec![0, 1, 2], "the union, each index once");
        assert_eq!(review.wanted(&[]), Vec::<usize>::new());
    }

    #[test]
    fn a_text_only_view_is_empty() {
        let state = TurnRichState::default();
        let review = RichReview::from_state(&state);
        assert!(review.is_empty());
        assert_eq!(review.value(Some(10)), json!({"attachments": [], "links": []}));
    }
}
