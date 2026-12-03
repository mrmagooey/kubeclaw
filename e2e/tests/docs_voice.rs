//! Docs gate for voice and audio (scenario 10, `docs/specs/2026-12-03-v2-voice.md`): the INSTALL section, the env and metrics rows, the scenario
//! rows, risks 469-475, the status row, the changelog entry. No cluster: string presence in the shipped docs, whitespace-normalised.
mod support_docs;
use support_docs::{
    assert_absent, assert_changelog_mentions, assert_heading, assert_mentions, assert_risk_exists,
    assert_scenario_status, highest_risk, read_norm, read_raw,
};

const HEADING: &str = "## Voice and audio";

#[test]
fn install_has_the_section_between_the_handles_and_the_jobs_sections() {
    let raw = read_raw("docs/INSTALL.md");
    assert_heading("docs/INSTALL.md", &raw, HEADING);
    let handles = raw.find("## Operating attachment handles").unwrap();
    let at = raw.find(HEADING).unwrap();
    let jobs = raw.find("## Operating background tool Jobs (G5c)").unwrap();
    assert!(handles < at && at < jobs, "the section is out of place");
    assert!(
        raw.contains("[Voice and audio](#voice-and-audio)"),
        "the Contents has no entry for the section"
    );
}

#[test]
fn install_states_the_variables_the_grant_the_texts_and_the_limits() {
    let doc = read_norm("docs/INSTALL.md");
    assert_mentions(
        "docs/INSTALL.md",
        &doc,
        &[
            "`KUBECLAW_STT_UPSTREAM`",
            "`KUBECLAW_STT_MODEL`",
            "`KUBECLAW_TTS_UPSTREAM`",
            "`KUBECLAW_TTS_MODEL`",
            "`KUBECLAW_TTS_VOICE`",
            "`kubeclaw/speak`",
            "`invoke tool:kubeclaw/speak`",
            "`kubeclaw/stt`",
            "`audio transcription failed`",
            "`[no speech recognised]`",
            "`kubeclaw_audio_requests_total{op,outcome}`",
            "`kubeclaw_audio_request_seconds{op}`",
            "`audio/aac`",
            "`kubeclaw-capability-transcription`",
            "`faster-whisper-server` or `speaches`",
            "Audio spend is outside budgets",
            "At most 4 uncovered audio items per turn",
            "needs a `by_handle` capability",
            "`text` is at most 4096 characters",
            "`this channel cannot deliver audio`",
            "receives the tool's raw result, which for `kubeclaw/speak` is the full base64 audio",
            "This applies to any tool that returns audio",
            "OpenAI-compatible servers only",
        ],
    );
}

#[test]
fn whisper_asr_webservice_is_named_only_as_not_supported() {
    let doc = read_norm("docs/INSTALL.md");
    assert_mentions(
        "docs/INSTALL.md",
        &doc,
        &["`whisper-asr-webservice` does not answer these routes"],
    );
    assert_eq!(
        doc.matches("whisper-asr-webservice").count(),
        1,
        "whisper-asr-webservice may appear only in the sentence that says it does not answer these routes"
    );
    assert_absent(
        "docs/INSTALL.md",
        &doc,
        &[
            "whisper-asr-webservice works",
            "whisper-asr-webservice is supported",
        ],
    );
}

#[test]
fn the_variable_and_metric_rows_exist() {
    let doc = read_norm("docs/INSTALL.md");
    assert_mentions(
        "docs/INSTALL.md",
        &doc,
        &[
            "| `KUBECLAW_STT_UPSTREAM` | empty |",
            "| `KUBECLAW_STT_MODEL` | `whisper-1` |",
            "| `KUBECLAW_TTS_UPSTREAM` | empty |",
            "| `KUBECLAW_TTS_MODEL` | `tts-1` |",
            "| `KUBECLAW_TTS_VOICE` | `alloy` |",
            "| `kubeclaw_audio_requests_total{op,outcome}` | counter |",
            "| `kubeclaw_audio_request_seconds{op}` | histogram |",
        ],
    );
}

#[test]
fn the_scenario_rows_and_the_signal_line() {
    assert_scenario_status(
        "Voice and audio",
        "present (verified against a fake upstream only; a real-provider format check is outstanding)",
    );
    assert_scenario_status("OAuth credential kind in the broker", "absent");
    let gaps = read_norm("docs/scenario-gaps.md");
    assert_mentions(
        "docs/scenario-gaps.md",
        &gaps,
        &[
            "Skipped by the user's decision (2026-12-03",
            "no streaming voice",
            "no voice-note flag in the channel protocol",
            "mp3-only output",
            "audio spend outside budgets",
            "voice notes (`audio/aac`) are discussed in INSTALL \"Voice and audio\"",
        ],
    );
    assert_absent(
        "docs/scenario-gaps.md",
        &gaps,
        &["voice notes (`audio/aac`) undiscussed"],
    );
}

#[test]
fn project_state_has_risks_469_to_475_the_status_row_and_the_closing_statement() {
    for n in 469..=475 {
        assert_risk_exists(n);
    }
    assert!(highest_risk(&read_raw("docs/PROJECT-STATE.md")) >= 475);
    let doc = read_norm("docs/PROJECT-STATE.md");
    assert_mentions(
        "docs/PROJECT-STATE.md",
        &doc,
        &[
            "**Audio spend is outside budgets.**",
            "**Transcripts are stored unconditionally.**",
            "**A resumed turn re-runs STT when nothing was stored.**",
            "**Format limits are the upstream's and mp3 only goes out.**",
            "**One hook's text covers every item it received.**",
            "**The channel protocol has no voice-note flag.**",
            "**Voice data leaves the cluster to the configured upstream.**",
            "**Voice and audio (scenario 10)**",
            "highest accepted risk 475 (next is 476",
            "**Current (2026-12-03, later).**",
            "Phase 3 is complete: all ten scenarios are addressed",
            "`scripts/release.sh 0.1.0 --publish`",
            "`RELEASE_REMOTE=origin`",
        ],
    );
}

#[test]
fn the_changelog_and_the_design_files_record_it() {
    assert_changelog_mentions(&[
        "Voice and audio: an opt-in speech-to-text fallback and a `kubeclaw/speak` built-in",
        "`KUBECLAW_STT_UPSTREAM`",
        "`KUBECLAW_STT_MODEL`",
        "`KUBECLAW_TTS_UPSTREAM`",
        "`KUBECLAW_TTS_MODEL`",
        "`KUBECLAW_TTS_VOICE`",
        "`kubeclaw_audio_requests_total`",
        "`kubeclaw_audio_request_seconds`",
    ]);
    for f in [
        "docs/specs/2026-12-03-v2-voice.md",
        "docs/plans/2026-12-03-v2-voice.md",
    ] {
        assert!(
            support_docs::repo_root().join(f).is_file(),
            "{f} is missing"
        );
    }
}
