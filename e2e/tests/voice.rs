// e2e/tests/voice.rs
//
// Voice and audio end to end (docs/specs/2026-12-03-v2-voice.md section 9): a voice note no capability covers is transcribed by the
// coordinator's speech-to-text fallback (catalog entry `stt`, served by fake-llm's /v1/audio/transcriptions through the real broker) and the
// transcript is readable on a later turn; the `kubeclaw/speak` built-in (catalog entry `tts`, fake-llm's /v1/audio/speech) attaches an MP3 to
// the reply, refuses without spending on a channel that cannot deliver attachments, and is not offered to a principal without the grant.
// Vehicles only: the real `channel-http` adapter, fake-llm (`CALL_TOOL:` and its "tool result received: <JSON>" reply, the two audio routes
// and their /debug/calls records). Every count is a before/after DELTA of fake-llm's /debug/calls.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` with the coordinator and fake-llm images rebuilt from this branch and the e2e overlay
// applied (KUBECLAW_STT_UPSTREAM=stt, KUBECLAW_TTS_UPSTREAM=tts, the `stt` and `tts` catalog entries); run with `--test-threads=1`.
mod support;

use anyhow::{anyhow, ensure, Context, Result};
use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use support::*;

const NATIVE_USER: &str = "e2e-user";
const STT_PATH: &str = "/v1/audio/transcriptions";
const TTS_PATH: &str = "/v1/audio/speech";

const CH_STT: &str = "voice-stt-http";
const USER_STT: &str = "voice-stt-user";
const CH_SPEAK: &str = "voice-speak-http";
const USER_SPEAK: &str = "voice-speak-user";
const CH_NOATT: &str = "voice-noatt-http";
const USER_NOATT: &str = "voice-noatt-user";
const CH_NOGRANT: &str = "voice-nogrant-http";
const USER_NOGRANT: &str = "voice-nogrant-user";

/// The smallest recognisable WAV header (the bytes the fake transcriber counts).
const WAV: &[u8] = b"RIFF\0\0\0\0WAVEfmt ";

/// Removes the named instances' conversations (cascading messages and links) and blobs, pass or fail.
struct Cleanup(&'static [&'static str]);

impl Cleanup {
    fn sweep(channels: &[&str]) {
        let list = channels
            .iter()
            .map(|c| format!("'{c}'"))
            .collect::<Vec<_>>()
            .join(",");
        for sql in [
            format!("DELETE FROM conversation WHERE channel_instance_id IN ({list})"),
            format!("DELETE FROM blob WHERE channel_instance_id IN ({list})"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("voice cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        Self::sweep(self.0);
    }
}

/// How many requests fake-llm has recorded on `path` so far.
fn calls_on(path: &str) -> Result<usize> {
    let pf = PortForward::start("fake-llm", 8080)?;
    Ok(fake_llm_call_list(pf.local_port)?
        .iter()
        .filter(|c| c["path"] == path)
        .count())
}

/// A channel-http adapter for a fresh instance and principal holding `grants`; `env` is extra adapter environment.
fn adapter(
    channel: &str,
    user: &str,
    grants: &[&str],
    env: &[(&str, &str)],
) -> Result<(ChannelHttpProcess, PortForward, String)> {
    let credential = seed_e2e_fixture(channel, user, grants, &[])?;
    let credential_file = write_temp_credential(channel, &credential);
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coord_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let process =
        ChannelHttpProcess::start_with_env(&binary, &coord_addr, channel, &credential_file, env)?;
    Ok((process, coord_pf, credential))
}

/// One message with one attachment; returns the terminal event.
fn say_with(
    adapter: &ChannelHttpProcess,
    conversation: &str,
    text: &str,
    key: &str,
    mime: &str,
    bytes: &[u8],
) -> Result<Value> {
    let resp = reqwest::blocking::Client::new()
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&json!({
            "user": NATIVE_USER,
            "conversation": conversation,
            "text": text,
            "idempotency_key": key,
            "attachments": [{"mime": mime, "data_base64": base64::engine::general_purpose::STANDARD.encode(bytes)}],
        }))
        .timeout(std::time::Duration::from_secs(60))
        .send()
        .context("POST /message failed")?;
    let status = resp.status();
    let body = resp.text()?;
    ensure!(
        status.is_success(),
        "channel-http returned {status}: {body}"
    );
    parse_sse_events(&body)
        .into_iter()
        .find(|e| e["done"] == true)
        .ok_or_else(|| anyhow!("no done event: {body}"))
}

fn text_of(done: &Value) -> &str {
    done["text"]
        .as_str()
        .unwrap_or_else(|| panic!("done event carried no text: {done}"))
}

fn speak_call(text: &str) -> String {
    format!("CALL_TOOL:kubeclaw/speak:{}", json!({ "text": text }))
}

#[test]
fn an_uncovered_voice_note_is_transcribed_and_readable_later() -> Result<()> {
    let _ring = shared_ring();
    let channels: &'static [&'static str] = &[CH_STT];
    Cleanup::sweep(channels);
    let _cleanup = Cleanup(channels);
    let (adapter, _pf, _cred) = adapter(CH_STT, USER_STT, &["tool:kubeclaw/read_attachment"], &[])?;

    let before = calls_on(STT_PATH)?;
    let done = say_with(
        &adapter,
        "conv-voice-1",
        "listen to this",
        "voice-1",
        "audio/wav",
        WAV,
    )?;
    let want = format!("fake transcript of {} bytes", WAV.len());
    assert!(
        text_of(&done).contains(&want),
        "the model saw the transcript: {done}"
    );
    assert_eq!(
        calls_on(STT_PATH)? - before,
        1,
        "exactly one transcription request"
    );

    let handle = format!("att_{}", &format!("{:x}", Sha256::digest(WAV))[..12]);
    let args = json!({"handle": handle, "text": true});
    let done = adapter.say_done(
        NATIVE_USER,
        "conv-voice-1",
        &format!("CALL_TOOL:kubeclaw/read_attachment:{args}"),
        "voice-2",
    )?;
    let reply = text_of(&done);
    assert!(
        reply.contains("retained_text") && reply.contains(&want),
        "the stored transcript is read back: {done}"
    );
    assert_eq!(
        calls_on(STT_PATH)? - before,
        1,
        "reading it back makes no new request"
    );
    Ok(())
}

#[test]
fn speak_attaches_an_mp3_to_the_reply() -> Result<()> {
    let _ring = shared_ring();
    let channels: &'static [&'static str] = &[CH_SPEAK];
    Cleanup::sweep(channels);
    let _cleanup = Cleanup(channels);
    let (adapter, _pf, credential) = adapter(CH_SPEAK, USER_SPEAK, &["tool:kubeclaw/speak"], &[])?;

    let before = calls_on(TTS_PATH)?;
    let done = adapter.say_done(NATIVE_USER, "conv-speak-1", &speak_call("hi"), "speak-1")?;
    let atts = done["attachments"]
        .as_array()
        .with_context(|| format!("no attachments in {done}"))?;
    assert_eq!(atts.len(), 1, "{done}");
    assert_eq!(atts[0]["mime"], "audio/mpeg", "{done}");
    assert_eq!(
        calls_on(TTS_PATH)? - before,
        1,
        "exactly one speech request"
    );

    let sha = atts[0]["sha256"]
        .as_str()
        .with_context(|| format!("no sha256 in {done}"))?;
    let blob_pf = PortForward::start("coordinator", 9001)?;
    let fetched = reqwest::blocking::Client::new()
        .get(format!(
            "http://127.0.0.1:{}/v1/blobs/{sha}",
            blob_pf.local_port
        ))
        .header("x-kubeclaw-instance", CH_SPEAK)
        .header("authorization", format!("Bearer {}", credential.trim()))
        .send()?;
    let status = fetched.status();
    ensure!(
        status == 200,
        "blob fetch failed ({status}): {}",
        fetched.text()?
    );
    let got = fetched.bytes()?;
    assert!(
        got.starts_with(b"ID3"),
        "the delivered bytes are fake-llm's MP3 ({} bytes)",
        got.len()
    );
    assert_eq!(format!("{:x}", Sha256::digest(&got)), sha);
    Ok(())
}

#[test]
fn speak_on_a_channel_without_attachments_is_a_tool_error_and_spends_nothing() -> Result<()> {
    let _ring = shared_ring();
    let channels: &'static [&'static str] = &[CH_NOATT];
    Cleanup::sweep(channels);
    let _cleanup = Cleanup(channels);
    let env = [("KUBECLAW_CHANNEL_DECLARE_ATTACHMENTS", "false")];
    let (adapter, _pf, _cred) = adapter(CH_NOATT, USER_NOATT, &["tool:kubeclaw/speak"], &env)?;

    let before = calls_on(TTS_PATH)?;
    let done = adapter.say_done(NATIVE_USER, "conv-noatt-1", &speak_call("hi"), "noatt-1")?;
    assert!(
        text_of(&done).contains("this channel cannot deliver audio"),
        "{done}"
    );
    assert!(done.get("attachments").is_none(), "{done}");
    assert_eq!(
        calls_on(TTS_PATH)? - before,
        0,
        "a refused call spends nothing"
    );
    Ok(())
}

#[test]
fn speak_without_the_grant_is_not_offered() -> Result<()> {
    let _ring = shared_ring();
    let channels: &'static [&'static str] = &[CH_NOGRANT];
    Cleanup::sweep(channels);
    let _cleanup = Cleanup(channels);
    let (adapter, _pf, _cred) = adapter(
        CH_NOGRANT,
        USER_NOGRANT,
        &["tool:kubeclaw/read_attachment"],
        &[],
    )?;

    let before = calls_on(TTS_PATH)?;
    let done = adapter.say_done(
        NATIVE_USER,
        "conv-nogrant-1",
        &speak_call("hi"),
        "nogrant-1",
    )?;
    assert!(
        text_of(&done).to_lowercase().contains("unknown tool"),
        "an ungranted tool is never offered: {done}"
    );
    assert!(done.get("attachments").is_none(), "{done}");
    assert_eq!(calls_on(TTS_PATH)? - before, 0, "no speech call");
    Ok(())
}
