//! The speech client: speech-to-text (a hand-built multipart upload) and text-to-speech (JSON in, binary mp3 out) against an
//! OpenAI-compatible upstream, reached through the broker like every other upstream. Each call mints its own token naming the catalog
//! entry, never follows a redirect, caps the response it reads, and reports one `kubeclaw_audio_requests_total` observation per attempt.
//! Error text never carries the upstream's body.

use super::common::{
    http_client_with, send_with_retry_with, LlmRequestError, RequestFailure, TOKEN_TTL,
};
use crate::audio_config::{STT_PATH, TTS_PATH};
use crate::turn::metrics::{record_audio_request, AudioTimer, LlmOutcome};
use bytes::Bytes;
use futures::StreamExt;
use kubeclaw_broker::{CredentialId, KeyRing};
use std::time::Duration;

/// Ceiling on one speech round trip.
const TTS_TIMEOUT: Duration = Duration::from_secs(60);
/// Ceiling on one synthesis including its retries; recorded as `timeout` when it fires.
pub const TTS_TOTAL_TIMEOUT: Duration = Duration::from_secs(90);
/// A transcription answer is a small JSON object.
pub const STT_RESPONSE_CAP: usize = 1024 * 1024;
/// A synthesized reply must fit one outbound attachment.
pub const TTS_RESPONSE_CAP: usize = crate::blob::MAX_ATTACHMENT_BYTES;

/// The retry set the LLM providers use: rate limiting and the statuses a self-hosted server answers while it restarts.
pub fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 500 | 502 | 503 | 529)
}

pub struct AudioClient {
    bare: String,
    keyring: KeyRing,
    stt_http: reqwest::Client,
    tts_http: reqwest::Client,
    tts_total: Duration,
}

impl AudioClient {
    /// `bare` is the broker's bare base URL (`{bare}/{entry}{path}` is a request URL); a transcription attempt is bounded at the default
    /// `KUBECLAW_STT_TIMEOUT_SECS`.
    pub fn new(bare: String, keyring: KeyRing) -> Self {
        let stt = Duration::from_secs(crate::audio_config::DEFAULT_STT_TIMEOUT_SECS);
        Self::with_timeouts(bare, keyring, stt, TTS_TIMEOUT)
    }

    /// `new` with the configured per-attempt transcription bound.
    pub fn with_stt_timeout(bare: String, keyring: KeyRing, stt: Duration) -> Self {
        Self::with_timeouts(bare, keyring, stt, TTS_TIMEOUT)
    }

    fn with_timeouts(bare: String, keyring: KeyRing, stt: Duration, tts: Duration) -> Self {
        Self::with_all_timeouts(bare, keyring, stt, tts, TTS_TOTAL_TIMEOUT)
    }

    /// Every bound given (tests shorten the synthesis total).
    pub(crate) fn with_all_timeouts(
        bare: String,
        keyring: KeyRing,
        stt: Duration,
        tts: Duration,
        tts_total: Duration,
    ) -> Self {
        Self {
            tts_total,
            bare,
            keyring,
            stt_http: http_client_with(stt),
            tts_http: http_client_with(tts),
        }
    }

    fn mint_token(&self, entry: &str) -> anyhow::Result<String> {
        self.keyring.mint(
            "coordinator",
            "coordinator",
            &[CredentialId(entry.to_string())],
            TOKEN_TTL,
            // unscoped: speech and transcription provider call
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
    }

    /// Transcribes one voice note: the `text` of the upstream's JSON answer.
    pub async fn transcribe(
        &self,
        entry: &str,
        model: &str,
        mime: &str,
        bytes: &[u8],
    ) -> anyhow::Result<String> {
        let ext = upload_extension(mime, bytes)
            .ok_or_else(|| anyhow::anyhow!("audio format is not one the upstream accepts"))?;
        let boundary = unique_boundary(bytes, new_boundary);
        let body = Bytes::from(multipart_body(&boundary, model, mime, ext, bytes));
        let content_type = format!("multipart/form-data; boundary={boundary}");
        let url = format!("{}/{entry}{STT_PATH}", self.bare);
        let call = async {
            let resp = self
                .send("stt", &self.stt_http, entry, &url, |r| {
                    r.header(reqwest::header::CONTENT_TYPE, &content_type)
                        .body(body.clone())
                })
                .await?;
            parse_transcript(&read_capped(resp, STT_RESPONSE_CAP).await?)
        };
        timed("stt", call).await
    }

    /// Synthesizes `text` to mp3 bytes (at most [`TTS_RESPONSE_CAP`]).
    pub async fn speak(
        &self,
        entry: &str,
        model: &str,
        voice: &str,
        text: &str,
    ) -> anyhow::Result<Vec<u8>> {
        let body = serde_json::json!({
            "model": model,
            "input": text,
            "voice": voice,
            "response_format": "mp3",
        });
        let url = format!("{}/{entry}{TTS_PATH}", self.bare);
        let call = async {
            let resp = self
                .send("tts", &self.tts_http, entry, &url, |r| r.json(&body))
                .await?;
            read_capped(resp, TTS_RESPONSE_CAP).await
        };
        let bounded = async {
            tokio::time::timeout(self.tts_total, call)
                .await
                .map_err(|_| {
                    LlmRequestError::new(
                        "speech synthesis exceeded its total time".to_string(),
                        RequestFailure::Timeout,
                    )
                })?
        };
        timed("tts", bounded).await
    }

    /// One POST with a token minted per attempt; `shape` adds the body and its content type. Retried attempts are counted here.
    async fn send(
        &self,
        op: &'static str,
        http: &reqwest::Client,
        entry: &str,
        url: &str,
        shape: impl Fn(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
    ) -> anyhow::Result<reqwest::Response> {
        send_with_retry_with(
            "audio",
            url,
            is_retryable_status,
            || {
                let token = self.mint_token(entry)?;
                Ok(shape(
                    http.post(url).header(kubeclaw_proto::TOKEN_HEADER, token),
                ))
            },
            |status, secs| record_audio_request(op, LlmOutcome::from_status(status.as_u16()), secs),
        )
        .await
    }
}

/// Runs `call` and records its outcome (the final attempt) under `op`; a dropped future records `cancelled`.
async fn timed<T>(
    op: &str,
    call: impl std::future::Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    let mut timer = AudioTimer::start(op);
    let result = call.await;
    timer.finish(match &result {
        Ok(_) => LlmOutcome::Ok,
        Err(e) => LlmOutcome::from_error(e),
    });
    result
}

/// `{"text": <string>}` and nothing else is an answer.
fn parse_transcript(body: &[u8]) -> anyhow::Result<String> {
    let bad = |why: &str| {
        LlmRequestError::new(
            format!("audio transcription response {why}"),
            RequestFailure::Transport,
        )
    };
    let v: serde_json::Value = serde_json::from_slice(body).map_err(|_| bad("is not JSON"))?;
    match v.get("text") {
        Some(serde_json::Value::String(t)) => Ok(t.clone()),
        _ => Err(bad("has no text field")),
    }
}

/// Reads the whole body, refusing one above `cap`: a declared `content-length` before reading, else the running total while streaming.
pub async fn read_capped(resp: reqwest::Response, cap: usize) -> anyhow::Result<Vec<u8>> {
    let too_big = || {
        LlmRequestError::new(
            format!("audio response is larger than {cap} bytes"),
            RequestFailure::Transport,
        )
    };
    if resp.content_length().is_some_and(|n| n > cap as u64) {
        return Err(too_big());
    }
    let mut out = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| {
            LlmRequestError::from_reqwest(&e, format!("reading the audio response: {e}"))
        })?;
        if out.len() + chunk.len() > cap {
            return Err(too_big());
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn new_boundary() -> String {
    format!("kubeclaw-{}", uuid::Uuid::new_v4().simple())
}

/// A boundary from `generate` that the audio bytes do not contain, so crafted audio cannot close the part and add a form field.
fn unique_boundary(audio: &[u8], mut generate: impl FnMut() -> String) -> String {
    loop {
        let candidate = generate();
        let needle = candidate.as_bytes();
        if !audio.windows(needle.len()).any(|w| w == needle) {
            return candidate;
        }
    }
}

/// The extensions OpenAI's transcription endpoint accepts (it gates on the file name). Only these are ever sent.
pub const UPLOAD_EXTENSIONS: [&str; 10] = [
    "flac", "m4a", "mp3", "mp4", "mpeg", "mpga", "oga", "ogg", "wav", "webm",
];

/// The extension of the uploaded file name, or `None` when the format is not one the upstream takes (the item is then not sent). The
/// container magic decides first (Signal sends MP4 labelled `audio/aac`); the MIME map is the fallback. A raw ADTS AAC stream (frame
/// sync with layer bits `00`) matches no magic and, labelled `audio/aac`, no MIME entry. The attachment's own name never leaves the
/// coordinator.
pub fn upload_extension(mime: &str, bytes: &[u8]) -> Option<&'static str> {
    magic_extension(bytes).or_else(|| mime_extension(mime))
}

fn magic_extension(b: &[u8]) -> Option<&'static str> {
    let at = |from: usize, want: &[u8]| b.get(from..from + want.len()) == Some(want);
    if at(4, b"ftyp") {
        Some("m4a")
    } else if at(0, b"OggS") {
        Some("ogg")
    } else if at(0, b"RIFF") && at(8, b"WAVE") {
        Some("wav")
    } else if at(0, b"ID3") || mpeg_frame_sync(b) {
        Some("mp3")
    } else if at(0, b"fLaC") {
        Some("flac")
    } else if at(0, &[0x1A, 0x45, 0xDF, 0xA3]) {
        Some("webm")
    } else {
        None
    }
}

/// An MPEG audio frame header: 11 sync bits, version not the reserved `01`, layer II or III (layer `00` with the same sync is ADTS AAC;
/// layer I, `11`, is not mp3 and would also match a UTF-16LE byte order mark `FF FE`), and, when the third byte is there, a bitrate
/// index other than `1111` and a sample-rate index other than `11` (both invalid).
fn mpeg_frame_sync(b: &[u8]) -> bool {
    let [0xFF, second, ..] = b else { return false };
    let (version, layer) = ((second >> 3) & 0b11, (second >> 1) & 0b11);
    if second & 0xE0 != 0xE0 || version == 0b01 || !matches!(layer, 0b01 | 0b10) {
        return false;
    }
    b.get(2)
        .is_none_or(|third| third >> 4 != 0xF && (third >> 2) & 0b11 != 0b11)
}

fn mime_extension(mime: &str) -> Option<&'static str> {
    let base = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "audio/wav" | "audio/x-wav" | "audio/wave" => Some("wav"),
        "audio/mpeg" | "audio/mp3" => Some("mp3"),
        "audio/ogg" | "audio/opus" => Some("ogg"),
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" => Some("m4a"),
        "audio/flac" => Some("flac"),
        "audio/webm" => Some("webm"),
        _ => None,
    }
}

/// The part's `Content-Type`: the MIME as given when it is plain token characters, else a neutral type (never a header injection).
fn safe_content_type(mime: &str) -> &str {
    let ok = !mime.is_empty()
        && mime.len() <= 100
        && mime
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'+' | b'-' | b'_'));
    if ok {
        mime
    } else {
        "application/octet-stream"
    }
}

/// The multipart body: `model`, `response_format` (`json`) and `file` (named `voice-note.<ext>`), closed by the final boundary.
pub fn multipart_body(boundary: &str, model: &str, mime: &str, ext: &str, bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + 512);
    for (name, value) in [("model", model), ("response_format", "json")] {
        out.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes(),
        );
    }
    out.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"voice-note.{}\"\r\nContent-Type: {}\r\n\r\n",
            ext,
            safe_content_type(mime)
        )
        .as_bytes(),
    );
    out.extend_from_slice(bytes);
    out.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::metrics::audio_requests_total;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const SECRET: &str = "UPSTREAM-SECRET-BODY";

    fn client(server: &MockServer, ring: &KeyRing) -> AudioClient {
        AudioClient::new(server.uri(), ring.clone())
    }

    fn ring() -> KeyRing {
        KeyRing::generate("k1")
    }

    async fn mock(server: &MockServer, p: &str, resp: ResponseTemplate) {
        Mock::given(method("POST"))
            .and(path(p.to_string()))
            .respond_with(resp)
            .mount(server)
            .await;
    }

    fn text_json(t: &str) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_raw(format!("{{\"text\":\"{t}\"}}"), "application/json")
    }

    async fn stt(c: &AudioClient) -> anyhow::Result<String> {
        c.transcribe("speech", "whisper-1", "audio/wav", b"abc")
            .await
    }

    #[test]
    fn multipart_body_golden_bytes() {
        let got = multipart_body("BB", "whisper-1", "audio/aac", "aac", b"\x00\x01\xff");
        let mut want = Vec::new();
        want.extend_from_slice(
            b"--BB\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nwhisper-1\r\n\
              --BB\r\nContent-Disposition: form-data; name=\"response_format\"\r\n\r\njson\r\n\
              --BB\r\nContent-Disposition: form-data; name=\"file\"; filename=\"voice-note.aac\"\r\nContent-Type: audio/aac\r\n\r\n",
        );
        want.extend_from_slice(b"\x00\x01\xff");
        want.extend_from_slice(b"\r\n--BB--\r\n");
        assert_eq!(got, want);
    }

    #[test]
    fn a_hostile_mime_cannot_inject_a_header() {
        let got = multipart_body("BB", "m", "audio/x\r\nX-Evil: 1", "wav", b"a");
        let text = String::from_utf8_lossy(&got).to_string();
        assert!(!text.contains("X-Evil"), "{text}");
        assert!(text.contains("Content-Type: application/octet-stream\r\n"));
    }

    #[test]
    fn the_boundary_is_regenerated_while_the_audio_contains_it() {
        let mut candidates = vec!["fresh".to_string(), "kubeclaw-clash".to_string()];
        let audio = b"xx kubeclaw-clash yy";
        let got = unique_boundary(audio, || candidates.pop().unwrap());
        assert_eq!(got, "fresh");
        assert!(candidates.is_empty());
    }

    #[test]
    fn real_boundaries_are_random_and_prefixed() {
        let (a, b) = (new_boundary(), new_boundary());
        assert!(a.starts_with("kubeclaw-") && a != b);
        assert!(a["kubeclaw-".len()..]
            .chars()
            .all(|c| c.is_ascii_hexdigit()));
    }

    fn with_magic(head: &[u8]) -> Vec<u8> {
        let mut v = head.to_vec();
        v.resize(32, 0);
        v
    }

    #[test]
    fn the_extension_comes_from_the_container_magic_first() {
        let mut ftyp = vec![0, 0, 0, 0x18];
        ftyp.extend_from_slice(b"ftypM4A ");
        let mut wav = b"RIFF\x24\0\0\0WAVE".to_vec();
        wav.extend_from_slice(b"fmt ");
        for (head, mime, ext) in [
            (ftyp.as_slice(), "audio/aac", "m4a"),
            (b"OggS\0\x02".as_slice(), "audio/aac", "ogg"),
            (wav.as_slice(), "audio/mpeg", "wav"),
            (b"ID3\x03\0".as_slice(), "audio/x-unknown", "mp3"),
            (&[0xFF, 0xFB, 0x90, 0x00], "audio/aac", "mp3"),
            (&[0xFF, 0xF3, 0x90, 0x00], "", "mp3"),
            (&[0xFF, 0xE5, 0x00], "", "mp3"),
            (&[0xFF, 0xF5, 0x90, 0x00], "", "mp3"),
            (b"fLaC\0\0".as_slice(), "audio/aac", "flac"),
            (&[0x1A, 0x45, 0xDF, 0xA3, 1], "audio/aac", "webm"),
        ] {
            assert_eq!(
                upload_extension(mime, &with_magic(head)),
                Some(ext),
                "{head:?}"
            );
            assert!(UPLOAD_EXTENSIONS.contains(&ext));
        }
    }

    #[test]
    fn raw_adts_aac_and_unknown_bytes_are_not_uploadable() {
        // ADTS: sync 0xFFF with layer bits 00 (0xF1 = MPEG-4, 0xF9 = MPEG-2): not mp3, and `audio/aac` has no MIME entry.
        for head in [[0xFF, 0xF1, 0x50, 0x80], [0xFF, 0xF9, 0x50, 0x80]] {
            assert_eq!(upload_extension("audio/aac", &with_magic(&head)), None);
        }
        // Not mp3: a UTF-16LE byte order mark, the reserved version, bitrate index 1111, sample-rate index 11.
        for head in [
            &[0xFF, 0xFE, b'A', 0][..],
            &[0xFF, 0xFE, 0x00, 0x00],
            &[0xFF, 0xEB, 0x90, 0x00],
            &[0xFF, 0xFB, 0xF0, 0x00],
            &[0xFF, 0xFB, 0x9C, 0x00],
        ] {
            assert_eq!(
                upload_extension("audio/aac", &with_magic(head)),
                None,
                "{head:?}"
            );
        }
        assert_eq!(upload_extension("audio/aac", b"abc"), None);
        assert_eq!(upload_extension("audio/unknown", b"abc"), None);
        assert_eq!(upload_extension("", b""), None);
        // A RIFF that is not WAVE, and a short `ftyp` probe.
        assert_eq!(upload_extension("audio/aac", b"RIFF\0\0\0\0AVI "), None);
        assert_eq!(upload_extension("audio/aac", b"\0\0\0\x18fty"), None);
    }

    #[test]
    fn mime_extension_table() {
        for (mime, ext) in [
            ("audio/wav", Some("wav")),
            ("audio/x-wav", Some("wav")),
            ("audio/wave", Some("wav")),
            ("audio/mpeg", Some("mp3")),
            ("audio/mp3", Some("mp3")),
            ("audio/ogg", Some("ogg")),
            ("audio/opus", Some("ogg")),
            ("audio/aac", None),
            ("audio/mp4", Some("m4a")),
            ("audio/m4a", Some("m4a")),
            ("audio/x-m4a", Some("m4a")),
            ("audio/flac", Some("flac")),
            ("audio/webm", Some("webm")),
            ("audio/ogg; codecs=opus", Some("ogg")),
            ("AUDIO/MPEG", Some("mp3")),
            ("audio/unknown", None),
            ("", None),
        ] {
            assert_eq!(mime_extension(mime), ext, "{mime}");
        }
    }

    #[tokio::test]
    async fn an_unsupported_format_is_not_sent() {
        let server = MockServer::start().await;
        mock(&server, "/speech/v1/audio/transcriptions", text_json("x")).await;
        let adts = with_magic(&[0xFF, 0xF1, 0x50, 0x80]);
        let e = client(&server, &ring())
            .transcribe("speech", "whisper-1", "audio/aac", &adts)
            .await
            .unwrap_err();
        assert!(
            e.to_string().contains("not one the upstream accepts"),
            "{e:#}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn multipart_body_parses_with_a_real_parser() {
        let audio = b"RIFF\x04\0\0\0WAVE\r\n--looks-like-a-delimiter\x00\xff";
        let boundary = "kubeclaw-0123456789abcdef";
        let body = multipart_body(boundary, "whisper-1", "audio/wav", "wav", audio);
        let stream =
            futures::stream::once(
                async move { Ok::<_, std::convert::Infallible>(Bytes::from(body)) },
            );
        let mut mp = multer::Multipart::new(stream, boundary);
        let seen = futures::executor::block_on(async {
            let mut seen = Vec::new();
            while let Some(field) = mp.next_field().await.unwrap() {
                let name = field.name().map(str::to_string);
                let file = field.file_name().map(str::to_string);
                let ct = field.content_type().map(|m| m.to_string());
                let data = field.bytes().await.unwrap();
                seen.push((name, file, ct, data.to_vec()));
            }
            seen
        });
        assert_eq!(
            seen,
            vec![
                (Some("model".into()), None, None, b"whisper-1".to_vec()),
                (Some("response_format".into()), None, None, b"json".to_vec()),
                (
                    Some("file".into()),
                    Some("voice-note.wav".into()),
                    Some("audio/wav".into()),
                    audio.to_vec()
                ),
            ]
        );
    }

    #[tokio::test]
    async fn transcribe_posts_multipart_with_a_token_naming_the_entry() {
        let server = MockServer::start().await;
        mock(&server, "/speech/v1/audio/transcriptions", text_json("hi")).await;
        let ring = ring();
        let before = audio_requests_total("stt", "ok");
        let got = stt(&client(&server, &ring)).await.unwrap();
        assert_eq!(got, "hi");
        assert!(audio_requests_total("stt", "ok") > before);

        let reqs = server.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 1);
        let r = &reqs[0];
        assert_eq!(r.method.as_str(), "POST");
        assert_eq!(r.url.path(), "/speech/v1/audio/transcriptions");
        let ct = r.headers.get("content-type").unwrap().to_str().unwrap();
        let boundary = ct.strip_prefix("multipart/form-data; boundary=").expect(ct);
        assert!(boundary.starts_with("kubeclaw-"));
        assert_eq!(
            r.body,
            multipart_body(boundary, "whisper-1", "audio/wav", "wav", b"abc")
        );
        let token = r
            .headers
            .get(kubeclaw_proto::TOKEN_HEADER)
            .unwrap()
            .to_str()
            .unwrap();
        assert_eq!(ring.verify(token).unwrap().creds, ["speech"]);
    }

    #[tokio::test]
    async fn transcribe_refuses_answers_that_are_not_a_text_object() {
        for (body, why) in [
            ("{\"x\":1}".to_string(), "no text field"),
            ("{\"text\":5}".to_string(), "no text field"),
            (SECRET.to_string(), "not JSON"),
        ] {
            let server = MockServer::start().await;
            mock(
                &server,
                "/speech/v1/audio/transcriptions",
                ResponseTemplate::new(200).set_body_string(body),
            )
            .await;
            let e = stt(&client(&server, &ring()))
                .await
                .unwrap_err()
                .to_string();
            assert!(e.contains(why) && !e.contains(SECRET), "{e}");
        }
    }

    #[tokio::test]
    async fn transcribe_refuses_a_two_mebibyte_answer() {
        let server = MockServer::start().await;
        let body = format!("{{\"text\":\"{}\"}}", "a".repeat(2 * 1024 * 1024));
        mock(
            &server,
            "/speech/v1/audio/transcriptions",
            ResponseTemplate::new(200).set_body_string(body),
        )
        .await;
        let e = stt(&client(&server, &ring()))
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("larger than"), "{e}");
    }

    #[tokio::test]
    async fn a_503_is_retried_and_counted_then_the_200_wins() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(503).set_body_string(SECRET))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        mock(&server, "/speech/v1/audio/transcriptions", text_json("ok")).await;
        let before = audio_requests_total("stt", "http_5xx");
        assert_eq!(stt(&client(&server, &ring())).await.unwrap(), "ok");
        assert!(audio_requests_total("stt", "http_5xx") > before);
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_400_is_final_and_its_body_is_not_in_the_error() {
        let server = MockServer::start().await;
        mock(
            &server,
            "/speech/v1/audio/transcriptions",
            ResponseTemplate::new(400).set_body_string(SECRET),
        )
        .await;
        let err = stt(&client(&server, &ring())).await.unwrap_err();
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        let typed = err.downcast_ref::<LlmRequestError>().unwrap();
        assert_eq!(typed.failure, RequestFailure::Status(400));
        let text = format!("{err:#}");
        assert!(
            text.starts_with("broker rejected audio request:") && !text.contains(SECRET),
            "{text}"
        );
    }

    #[tokio::test]
    async fn a_hung_upstream_times_out() {
        let server = MockServer::start().await;
        mock(
            &server,
            "/speech/v1/audio/transcriptions",
            text_json("late").set_delay(Duration::from_secs(3)),
        )
        .await;
        let c = AudioClient::with_timeouts(
            server.uri(),
            ring(),
            Duration::from_millis(200),
            Duration::from_millis(200),
        );
        let err = stt(&c).await.unwrap_err();
        assert_eq!(LlmOutcome::from_error(&err), LlmOutcome::Timeout, "{err:#}");
    }

    #[tokio::test]
    async fn speak_sends_the_json_fields_and_returns_the_bytes() {
        let server = MockServer::start().await;
        let mp3 = vec![0x49, 0x44, 0x33, 1, 2, 3];
        mock(
            &server,
            "/voice/v1/audio/speech",
            ResponseTemplate::new(200).set_body_raw(mp3.clone(), "audio/mpeg"),
        )
        .await;
        let ring = ring();
        let before = audio_requests_total("tts", "ok");
        let got = client(&server, &ring)
            .speak("voice", "tts-1", "alloy", "hello there")
            .await
            .unwrap();
        assert_eq!(got, mp3);
        assert!(audio_requests_total("tts", "ok") > before);
        let r = &server.received_requests().await.unwrap()[0];
        let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"model": "tts-1", "input": "hello there", "voice": "alloy", "response_format": "mp3"})
        );
        let token = r
            .headers
            .get(kubeclaw_proto::TOKEN_HEADER)
            .unwrap()
            .to_str()
            .unwrap();
        assert_eq!(ring.verify(token).unwrap().creds, ["voice"]);
    }

    #[tokio::test]
    async fn speak_refuses_six_mebibytes() {
        let server = MockServer::start().await;
        mock(
            &server,
            "/voice/v1/audio/speech",
            ResponseTemplate::new(200).set_body_bytes(vec![0u8; 6 * 1024 * 1024]),
        )
        .await;
        let e = client(&server, &ring())
            .speak("voice", "tts-1", "alloy", "x")
            .await
            .unwrap_err();
        assert!(e.to_string().contains("larger than"), "{e:#}");
    }

    #[tokio::test]
    async fn read_capped_stops_a_streamed_body_without_a_length() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf).await;
            let _ = s
                .write_all(b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n")
                .await;
            for _ in 0..8 {
                let chunk = vec![b'a'; 1024 * 1024];
                let head = format!("{:x}\r\n", chunk.len());
                if s.write_all(head.as_bytes()).await.is_err()
                    || s.write_all(&chunk).await.is_err()
                    || s.write_all(b"\r\n").await.is_err()
                {
                    return;
                }
            }
            let _ = s.write_all(b"0\r\n\r\n").await;
        });
        let resp = reqwest::Client::new()
            .post(format!("http://{addr}/"))
            .send()
            .await
            .unwrap();
        assert!(resp.content_length().is_none());
        let e = read_capped(resp, 3 * 1024 * 1024).await.unwrap_err();
        assert!(e.to_string().contains("larger than"), "{e:#}");
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed() {
        let server = MockServer::start().await;
        mock(
            &server,
            "/voice/v1/audio/speech",
            ResponseTemplate::new(302).insert_header("location", "/elsewhere"),
        )
        .await;
        let err = client(&server, &ring())
            .speak("voice", "tts-1", "alloy", "x")
            .await
            .unwrap_err();
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        assert!(
            err.to_string()
                .starts_with("broker rejected audio request:"),
            "{err:#}"
        );
        assert_eq!(
            err.downcast_ref::<LlmRequestError>().unwrap().failure,
            RequestFailure::Status(302)
        );
    }
}
