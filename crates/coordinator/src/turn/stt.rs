//! The speech-to-text fallback for inbound voice notes (docs/specs/2026-12-03-v2-voice.md section 3). Called once from
//! `body::run_attachment_hooks`, after the `on_attachment` hooks ran: an audio item no capability covered is transcribed here when the
//! operator set `KUBECLAW_STT_UPSTREAM`; with it unset the old "audio needs a transcription capability" turn error is unchanged.
//!
//! The transcript enters the prompt as a user-role text (after the capabilities' text) and is stored as the attachment's retained text,
//! tagged [`RETAINED_BY`], so a later `read_attachment text:true` returns it. Nothing here logs audio bytes or upstream text.

use super::{
    hooks, AttachmentGone, AudioTranscriptionFailed, AudioTranscriptionUnavailable, TurnContext,
    TurnDeps,
};
use crate::audio_config::SttSpec;
use crate::blob::{attachment_kind, AttachmentKind};
use crate::llm::audio::AudioClient;
use kubeclaw_store::attachment::{BlobRow, RetainedPart};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;

/// The `by` of the retained part this module writes. A capability name never contains a `/`, so no manifest can claim it.
pub const RETAINED_BY: &str = "kubeclaw/stt";
/// Most uncovered voice notes transcribed for one turn; more fail the turn before any request.
pub const MAX_STT_ITEMS: usize = 4;
/// What an empty transcript becomes: the item counts as covered and the model is told nothing was heard.
pub const BLANK_TRANSCRIPT: &str = "[no speech recognised]";

/// The process-wide transcription handle (held by `TurnControl`).
pub struct Stt {
    client: Arc<AudioClient>,
    entry: String,
    model: String,
}

impl Stt {
    pub fn new(client: Arc<AudioClient>, spec: &SttSpec) -> Self {
        Self {
            client,
            entry: spec.entry.clone(),
            model: spec.model.clone(),
        }
    }

    /// The transcript of one voice note: blank becomes [`BLANK_TRANSCRIPT`], and the text is cut to the retained-text cap (the same
    /// text is injected and stored).
    pub async fn transcribe(&self, mime: &str, bytes: &[u8]) -> anyhow::Result<String> {
        let text = self
            .client
            .transcribe(&self.entry, &self.model, mime, bytes)
            .await?;
        Ok(finish_transcript(&text))
    }
}

fn finish_transcript(text: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        return BLANK_TRANSCRIPT.to_string();
    }
    text.chars().take(hooks::RETAIN_MAX_CHARS).collect()
}

/// What the fallback adds to the turn: one injected user-role content value per transcribed item (attachment order) and the retained
/// part per item index.
#[derive(Default)]
pub(super) struct SttSeed {
    pub injected: Vec<Value>,
    pub retained: Vec<(usize, RetainedPart)>,
}

/// `[Voice note k/N (<mime>)]: <text>`: `k` the 1-based position among the message's audio items, `n` their count.
pub(super) fn voice_note_line(k: usize, n: usize, mime: &str, text: &str) -> String {
    format!("[Voice note {k}/{n} ({mime})]: {text}")
}

fn audio_indices(owned: &[BlobRow]) -> Vec<usize> {
    (0..owned.len())
        .filter(|&i| attachment_kind(&owned[i].mime) == Some(AttachmentKind::Audio))
        .collect()
}

/// The audio items no hook covered: `(inline indices, count of large ones)`. Item-level (`hooks::item_covered`).
fn uncovered_audio(owned: &[BlobRow], records: &[hooks::HookRecord]) -> (Vec<usize>, usize) {
    let (mut inline, mut large) = (Vec::new(), 0);
    for i in audio_indices(owned)
        .into_iter()
        .filter(|&i| !hooks::item_covered(records, i))
    {
        if super::is_inline(&owned[i]) {
            inline.push(i);
        } else {
            large += 1;
        }
    }
    (inline, large)
}

/// The refusals decided before any request: too many uncovered items, or a large one the fallback never takes (it keeps today's error).
fn check_limits(inline: usize, large: usize) -> anyhow::Result<()> {
    if inline + large > MAX_STT_ITEMS {
        return Err(AudioTranscriptionFailed.into());
    }
    if large > 0 {
        return Err(AudioTranscriptionUnavailable.into());
    }
    Ok(())
}

/// A continued turn: the transcript an earlier run already stored for these items, by index (no second spend).
async fn stored_transcripts(
    deps: &TurnDeps,
    ctx: &TurnContext,
    owned: &[BlobRow],
    inline: &[usize],
) -> anyhow::Result<HashMap<usize, String>> {
    let shas: Vec<String> = inline.iter().map(|&i| owned[i].sha256.clone()).collect();
    let stored =
        kubeclaw_store::attachment_handle::retained_for_shas(&deps.pool, ctx.conversation, &shas)
            .await?;
    Ok(inline
        .iter()
        .filter_map(|&i| {
            let part = stored
                .get(&owned[i].sha256)?
                .iter()
                .find(|p| p.by == RETAINED_BY)?;
            Some((i, part.text.clone()))
        })
        .collect())
}

/// Transcribes `inline` in attachment order, one request at a time; an index in `stored` is reused. Any failure is logged without the
/// upstream text and ends the turn with the fixed error.
async fn transcribe_all(
    deps: &TurnDeps,
    ctx: &TurnContext,
    stt: &Stt,
    owned: &[BlobRow],
    inline: &[usize],
    mut stored: HashMap<usize, String>,
) -> anyhow::Result<Vec<(usize, String)>> {
    let mut out = Vec::with_capacity(inline.len());
    for &i in inline {
        if let Some(text) = stored.remove(&i) {
            out.push((i, text));
            continue;
        }
        let blob = &owned[i];
        let bytes = kubeclaw_store::attachment::fetch_blob_bytes(
            &deps.pool,
            &ctx.channel_instance,
            &blob.sha256,
        )
        .await?
        .ok_or(AttachmentGone)?;
        let text = stt.transcribe(&blob.mime, &bytes).await.map_err(|e| {
            tracing::warn!(index = i, error = %e, "speech-to-text fallback failed");
            AudioTranscriptionFailed
        })?;
        out.push((i, text));
    }
    Ok(out)
}

/// Builds the seed from the transcripts: the injected line per item (`k` counts all audio items, covered or not) and the retained part.
fn seed_from(owned: &[BlobRow], audio: &[usize], texts: Vec<(usize, String)>) -> SttSeed {
    let mut seed = SttSeed::default();
    for (i, text) in texts {
        let k = audio.iter().position(|&a| a == i).map_or(1, |p| p + 1);
        let line = voice_note_line(k, audio.len(), &owned[i].mime, &text);
        seed.injected
            .push(serde_json::json!([{"type": "text", "text": line}]));
        seed.retained.push((
            i,
            RetainedPart {
                by: RETAINED_BY.to_string(),
                text,
            },
        ));
    }
    seed
}

/// Phase 9's audio rule. No audio: nothing. STT unset: the old rule, an audio message no hook covered is refused with
/// `AudioTranscriptionUnavailable`. STT set: the uncovered inline voice notes are transcribed (a covered item never is).
pub(super) async fn cover_audio(
    deps: &TurnDeps,
    ctx: &TurnContext,
    owned: &[BlobRow],
    records: &[hooks::HookRecord],
    continuing: bool,
) -> anyhow::Result<SttSeed> {
    let audio = audio_indices(owned);
    if audio.is_empty() {
        return Ok(SttSeed::default());
    }
    let Some(stt) = deps.turn_control.stt() else {
        if !hooks::audio_covered(records) {
            return Err(AudioTranscriptionUnavailable.into());
        }
        return Ok(SttSeed::default());
    };
    let (inline, large) = uncovered_audio(owned, records);
    check_limits(inline.len(), large)?;
    if inline.is_empty() {
        return Ok(SttSeed::default());
    }
    let stored = if continuing {
        stored_transcripts(deps, ctx, owned, &inline).await?
    } else {
        HashMap::new()
    };
    let texts = transcribe_all(deps, ctx, stt, owned, &inline, stored).await?;
    Ok(seed_from(owned, &audio, texts))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::hooks::{HookOutcome, HookRecord};
    use kubeclaw_store::hook_config::OnError;

    fn blob(mime: &str, size: i64) -> BlobRow {
        BlobRow {
            channel_instance_id: "c".into(),
            sha256: format!("{:064}", size),
            mime: mime.into(),
            size,
        }
    }

    fn answer(received: &[usize], text: &str) -> HookRecord {
        HookRecord {
            capability: "cap".into(),
            hook: "kubeclaw/on_attachment",
            received_audio: true,
            received: received.to_vec(),
            content: serde_json::json!([{"type": "text", "text": text}]),
            meta: None,
            outcome: HookOutcome::Ok,
            on_error: OnError::Open,
            retain: false,
        }
    }

    fn large() -> i64 {
        crate::blob::MAX_ATTACHMENT_BYTES as i64 + 1
    }

    #[test]
    fn a_covered_item_is_never_uncovered_and_partial_coverage_leaves_the_rest() {
        let owned = vec![
            blob("audio/wav", 1),
            blob("audio/ogg", 2),
            blob("image/png", 3),
        ];
        assert_eq!(uncovered_audio(&owned, &[]), (vec![0, 1], 0));
        assert_eq!(
            uncovered_audio(&owned, &[answer(&[0], "hello")]),
            (vec![1], 0)
        );
        assert_eq!(
            uncovered_audio(&owned, &[answer(&[0, 1], "hello")]),
            (vec![], 0)
        );
        assert_eq!(
            uncovered_audio(&owned, &[answer(&[0, 1], "  ")]),
            (vec![0, 1], 0),
            "a blank answer covers nothing"
        );
    }

    #[test]
    fn a_large_uncovered_item_is_counted_apart_from_the_inline_ones() {
        let owned = vec![blob("audio/wav", 1), blob("audio/wav", large())];
        assert_eq!(uncovered_audio(&owned, &[]), (vec![0], 1));
    }

    #[test]
    fn more_than_four_uncovered_items_fail_and_large_uncovered_audio_keeps_the_old_error() {
        assert!(check_limits(4, 0).is_ok());
        let five = check_limits(5, 0).unwrap_err();
        assert!(five.downcast_ref::<AudioTranscriptionFailed>().is_some());
        let mixed = check_limits(4, 1).unwrap_err();
        assert!(
            mixed.downcast_ref::<AudioTranscriptionFailed>().is_some(),
            "the count rule comes first"
        );
        let big = check_limits(1, 1).unwrap_err();
        assert!(big
            .downcast_ref::<AudioTranscriptionUnavailable>()
            .is_some());
        assert!(check_limits(0, 0).is_ok());
    }

    #[test]
    fn the_line_counts_every_audio_item_and_names_the_mime() {
        assert_eq!(
            voice_note_line(2, 3, "audio/aac", "hi there"),
            "[Voice note 2/3 (audio/aac)]: hi there"
        );
        let owned = vec![
            blob("audio/wav", 1),
            blob("image/png", 2),
            blob("audio/aac", 3),
        ];
        let seed = seed_from(&owned, &audio_indices(&owned), vec![(2, "later".into())]);
        assert_eq!(
            seed.injected,
            vec![
                serde_json::json!([{"type": "text", "text": "[Voice note 2/2 (audio/aac)]: later"}])
            ]
        );
        assert_eq!(
            seed.retained,
            vec![(
                2,
                RetainedPart {
                    by: RETAINED_BY.into(),
                    text: "later".into()
                }
            )]
        );
    }

    #[test]
    fn a_blank_transcript_is_the_fixed_placeholder_and_a_long_one_is_cut() {
        assert_eq!(finish_transcript(" \n "), BLANK_TRANSCRIPT);
        assert_eq!(finish_transcript(""), "[no speech recognised]");
        assert_eq!(finish_transcript("  hi  "), "hi");
        let long = "é".repeat(hooks::RETAIN_MAX_CHARS + 10);
        assert_eq!(
            finish_transcript(&long).chars().count(),
            hooks::RETAIN_MAX_CHARS
        );
    }

    /// With STT unset `cover_audio` applies `audio_covered`: this table is that rule, which the unset path must reproduce.
    #[test]
    fn the_unset_rule_is_audio_covered_over_the_records() {
        let cases: Vec<(Vec<HookRecord>, bool)> = vec![
            (vec![], false),
            (vec![answer(&[0], "text")], true),
            (vec![answer(&[0], " ")], false),
            (
                vec![HookRecord {
                    received_audio: false,
                    ..answer(&[0], "text")
                }],
                false,
            ),
            (
                vec![HookRecord {
                    outcome: HookOutcome::IsError,
                    ..answer(&[0], "text")
                }],
                false,
            ),
        ];
        for (records, covered) in cases {
            assert_eq!(hooks::audio_covered(&records), covered);
        }
    }
}
