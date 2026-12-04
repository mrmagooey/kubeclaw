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
/// What a note in a format the upstream does not take becomes: nothing is sent, and the model is told so.
pub const UNSUPPORTED_FORMAT: &str = "[unsupported audio format]";
/// Appended when a transcript is cut at the retained-text cap.
pub const TRUNCATED_MARKER: &str = " [transcript truncated]";

/// The process-wide transcription handle (held by `TurnControl`).
pub struct Stt {
    client: Arc<AudioClient>,
    entry: String,
    model: String,
    /// The bound on one turn's whole transcription loop (`KUBECLAW_STT_TIMEOUT_SECS`).
    timeout: std::time::Duration,
}

impl Stt {
    pub fn new(client: Arc<AudioClient>, spec: &SttSpec) -> Self {
        Self {
            client,
            entry: spec.entry.clone(),
            model: spec.model.clone(),
            timeout: std::time::Duration::from_secs(spec.timeout_secs),
        }
    }

    /// The transcript of one voice note: blank becomes [`BLANK_TRANSCRIPT`], and the text is cut to the retained-text cap (the same
    /// text is injected and stored).
    pub async fn transcribe(&self, mime: &str, bytes: &[u8]) -> anyhow::Result<String> {
        if crate::llm::audio::upload_extension(mime, bytes).is_none() {
            return Ok(UNSUPPORTED_FORMAT.to_string());
        }
        let text = self
            .client
            .transcribe(&self.entry, &self.model, mime, bytes)
            .await?;
        Ok(finish_transcript(&text))
    }
}

pub(super) fn finish_transcript(text: &str) -> String {
    // Postgres jsonb rejects \u0000: filter it as the capability retain path does.
    let text: String = text.chars().filter(|c| *c != '\0').collect();
    let text = text.trim();
    if text.is_empty() {
        return BLANK_TRANSCRIPT.to_string();
    }
    if text.chars().count() <= hooks::RETAIN_MAX_CHARS {
        return text.to_string();
    }
    // The marker counts against the cap, so the stored text is never cut again by `cap_retained`.
    let keep = hooks::RETAIN_MAX_CHARS - TRUNCATED_MARKER.chars().count();
    let mut cut: String = text.chars().take(keep).collect();
    cut.push_str(TRUNCATED_MARKER);
    cut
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

/// The stored `kubeclaw/stt` transcript of every audio note in `messages`, by sha256, so history shows what the user said without the
/// `read_attachment` grant (docs/specs/2026-12-03-v2-scenario-review-fixes.md S10-2). Only this module's own retained part counts.
pub(super) async fn history_transcripts(
    pool: &sqlx::PgPool,
    conversation: crate::ids::ConversationId,
    messages: &[kubeclaw_store::conversation::StoredMessage],
) -> anyhow::Result<HashMap<String, String>> {
    let shas = super::context::audio_attachment_shas(messages);
    let stored =
        kubeclaw_store::attachment_handle::retained_for_shas(pool, conversation, &shas).await?;
    Ok(stored
        .into_iter()
        .filter_map(|(sha, parts)| {
            let part = parts.into_iter().find(|p| p.by == RETAINED_BY)?;
            Some((sha, part.text))
        })
        .collect())
}

/// Transcribes `inline` in attachment order, one request at a time; an index in `stored` is reused and identical audio (same sha) in
/// one turn is transcribed once. Any failure is logged without the upstream text and ends the turn with the fixed error; the whole
/// loop is bounded by the configured `KUBECLAW_STT_TIMEOUT_SECS` (`Stt::timeout`).
async fn transcribe_all(
    deps: &TurnDeps,
    ctx: &TurnContext,
    stt: &Stt,
    owned: &[BlobRow],
    inline: &[usize],
    stored: HashMap<usize, String>,
) -> anyhow::Result<Vec<(usize, String)>> {
    transcribe_loop(
        owned,
        inline,
        stored,
        stt.timeout,
        |sha| async move {
            kubeclaw_store::attachment::fetch_blob_bytes(&deps.pool, &ctx.channel_instance, &sha)
                .await?
                .ok_or_else(|| anyhow::Error::from(AttachmentGone))
        },
        |mime, bytes| async move { stt.transcribe(&mime, &bytes).await },
    )
    .await
}

/// `transcribe_all` with its two effects injected (blob fetch by sha, one transcription), so the timeout and the memo are testable.
async fn transcribe_loop<F, FF, T, TF>(
    owned: &[BlobRow],
    inline: &[usize],
    mut stored: HashMap<usize, String>,
    limit: std::time::Duration,
    mut fetch: F,
    mut transcribe: T,
) -> anyhow::Result<Vec<(usize, String)>>
where
    F: FnMut(String) -> FF,
    FF: std::future::Future<Output = anyhow::Result<Vec<u8>>>,
    T: FnMut(String, Vec<u8>) -> TF,
    TF: std::future::Future<Output = anyhow::Result<String>>,
{
    let run = async {
        let mut out = Vec::with_capacity(inline.len());
        let mut by_sha: HashMap<&str, String> = HashMap::new();
        for &i in inline {
            if let Some(text) = stored.remove(&i) {
                out.push((i, text));
                continue;
            }
            let blob = &owned[i];
            if let Some(text) = by_sha.get(blob.sha256.as_str()) {
                out.push((i, text.clone()));
                continue;
            }
            let bytes = fetch(blob.sha256.clone()).await?;
            let text = transcribe(blob.mime.clone(), bytes).await.map_err(|e| {
                tracing::warn!(index = i, error = %e, "speech-to-text fallback failed");
                AudioTranscriptionFailed
            })?;
            by_sha.insert(blob.sha256.as_str(), text.clone());
            out.push((i, text));
        }
        anyhow::Ok(out)
    };
    match tokio::time::timeout(limit, run).await {
        Ok(r) => r,
        Err(_) => {
            tracing::warn!("speech-to-text fallback timed out");
            Err(AudioTranscriptionFailed.into())
        }
    }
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

/// What the pure audio checks decided: the uncovered inline items still to transcribe (none = nothing to do).
pub(super) struct AudioPlan {
    audio: Vec<usize>,
    inline: Vec<usize>,
}

/// Phase 9's audio rule, the pure half (no spend, no I/O). No audio: nothing. STT unset: the old rule, an audio message no hook covered
/// is refused with `AudioTranscriptionUnavailable`. STT set: too many or large uncovered items are refused ([`check_limits`]).
pub(super) fn check_audio(
    deps: &TurnDeps,
    owned: &[BlobRow],
    records: &[hooks::HookRecord],
) -> anyhow::Result<AudioPlan> {
    let audio = audio_indices(owned);
    let none = |audio| AudioPlan {
        audio,
        inline: Vec::new(),
    };
    if audio.is_empty() {
        return Ok(none(audio));
    }
    if deps.turn_control.stt().is_none() {
        if !hooks::audio_covered(records) {
            return Err(AudioTranscriptionUnavailable.into());
        }
        return Ok(none(audio));
    }
    let (inline, large) = uncovered_audio(owned, records);
    check_limits(inline.len(), large)?;
    Ok(AudioPlan { audio, inline })
}

/// The spending half: the uncovered inline voice notes are transcribed (a covered item never is). Run only after every pure refusal.
pub(super) async fn cover_audio(
    deps: &TurnDeps,
    ctx: &TurnContext,
    owned: &[BlobRow],
    plan: AudioPlan,
    continuing: bool,
) -> anyhow::Result<SttSeed> {
    let (Some(stt), false) = (deps.turn_control.stt(), plan.inline.is_empty()) else {
        return Ok(SttSeed::default());
    };
    let stored = if continuing {
        stored_transcripts(deps, ctx, owned, &plan.inline).await?
    } else {
        HashMap::new()
    };
    let texts = transcribe_all(deps, ctx, stt, owned, &plan.inline, stored).await?;
    Ok(seed_from(owned, &plan.audio, texts))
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
        assert_eq!(finish_transcript("a\u{0}b"), "ab");
        assert_eq!(finish_transcript("\0 \0"), BLANK_TRANSCRIPT);
        let long = "é".repeat(hooks::RETAIN_MAX_CHARS + 10);
        let cut = finish_transcript(&long);
        assert_eq!(cut.chars().count(), hooks::RETAIN_MAX_CHARS);
        assert!(cut.ends_with("[transcript truncated]"));
        let exact = "é".repeat(hooks::RETAIN_MAX_CHARS);
        assert_eq!(
            finish_transcript(&exact),
            exact,
            "no marker at exactly the cap"
        );
    }

    const DEFAULT_LIMIT: std::time::Duration =
        std::time::Duration::from_secs(crate::audio_config::DEFAULT_STT_TIMEOUT_SECS);

    fn counting_loop(
        owned: &[BlobRow],
        inline: &[usize],
        limit: std::time::Duration,
        delay: std::time::Duration,
    ) -> (anyhow::Result<Vec<(usize, String)>>, usize) {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let r = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap()
            .block_on(transcribe_loop(
                owned,
                inline,
                HashMap::new(),
                limit,
                |_sha| async { Ok(vec![1u8]) },
                |_m, _b| {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    async move {
                        tokio::time::sleep(delay).await;
                        Ok("heard".to_string())
                    }
                },
            ));
        (r, calls.into_inner())
    }

    #[test]
    fn identical_audio_in_one_turn_is_transcribed_once() {
        let mut owned = vec![
            blob("audio/wav", 1),
            blob("audio/wav", 2),
            blob("audio/wav", 1),
        ];
        owned[2].sha256 = owned[0].sha256.clone();
        let (r, calls) =
            counting_loop(&owned, &[0, 1, 2], DEFAULT_LIMIT, std::time::Duration::ZERO);
        assert_eq!(r.unwrap().len(), 3);
        assert_eq!(calls, 2, "the repeated sha costs no second request");
    }

    #[test]
    fn a_stored_row_without_a_stt_part_is_transcribed_again_on_resume() {
        let owned = vec![blob("audio/wav", 1)];
        let (r, calls) = counting_loop(&owned, &[0], DEFAULT_LIMIT, std::time::Duration::ZERO);
        assert_eq!(r.unwrap(), vec![(0, "heard".to_string())]);
        assert_eq!(calls, 1, "an empty stored map means one STT call");
    }

    #[test]
    fn a_stored_transcript_is_reused_without_a_request() {
        let owned = vec![blob("audio/wav", 1)];
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let stored = HashMap::from([(0usize, "kept".to_string())]);
        let r = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(transcribe_loop(
                &owned,
                &[0],
                stored,
                DEFAULT_LIMIT,
                |_s| async { Ok(vec![]) },
                |_m, _b| {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    async { Ok(String::new()) }
                },
            ))
            .unwrap();
        assert_eq!(r, vec![(0, "kept".to_string())]);
        assert_eq!(calls.into_inner(), 0);
    }

    #[test]
    fn the_whole_loop_is_bounded_and_a_timeout_is_audio_transcription_failed() {
        let owned = vec![blob("audio/wav", 1), blob("audio/wav", 2)];
        let each = std::time::Duration::from_secs(100);
        let (r, _) = counting_loop(&owned, &[0, 1], DEFAULT_LIMIT, each);
        let e = r.unwrap_err();
        assert!(
            e.downcast_ref::<AudioTranscriptionFailed>().is_some(),
            "two 100 s requests exceed the 180 s overall bound"
        );
        let (ok, _) = counting_loop(&owned, &[0], DEFAULT_LIMIT, each);
        assert!(ok.is_ok());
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
