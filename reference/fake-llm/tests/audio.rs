//! The fake audio routes (docs/specs/2026-12-03-v2-voice.md): `/v1/audio/transcriptions` parses a hand-built multipart body and
//! `/v1/audio/speech` serves the fixed MP3; both record into `/debug/calls`.
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use fake_llm::{app, tiny_mp3};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

const BOUNDARY: &str = "kcboundary7f3a";

fn multipart(file: &[u8]) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(
        format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nwhisper-1\r\n"
        )
        .as_bytes(),
    );
    b.extend_from_slice(
        format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\nContent-Type: audio/wav\r\n\r\n")
            .as_bytes(),
    );
    b.extend_from_slice(file);
    b.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    b
}

async fn transcribe(router: Router, file: &[u8]) -> (StatusCode, Vec<u8>) {
    let req = Request::post("/v1/audio/transcriptions")
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .body(Body::from(multipart(file)))
        .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    let status = resp.status();
    (
        status,
        resp.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
}

async fn speak(router: Router, body: Value) -> (StatusCode, Option<String>, Vec<u8>) {
    let req = Request::post("/v1/audio/speech")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    let status = resp.status();
    let ct = resp
        .headers()
        .get("content-type")
        .map(|v| v.to_str().unwrap().to_string());
    (
        status,
        ct,
        resp.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
}

async fn calls(router: Router) -> Vec<Value> {
    let resp = router
        .oneshot(Request::get("/debug/calls").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let v: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    v["calls"].as_array().unwrap().clone()
}

#[tokio::test]
async fn the_transcription_route_counts_the_file_part_bytes() {
    // Bytes that look like a boundary-adjacent CRLF must survive: the part ends at the CRLF before the delimiter only.
    let file = b"RIFF\0\0\0\0WAVEfmt \r\n-- not a boundary";
    let (status, body) = transcribe(app(), file).await;
    assert_eq!(status, StatusCode::OK);
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        v,
        json!({"text": format!("fake transcript of {} bytes", file.len())})
    );
}

#[tokio::test]
async fn a_file_containing_fail_stt_answers_500() {
    let (status, body) = transcribe(app(), b"FAIL_STT pretend wav").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!body.is_empty());
}

#[tokio::test]
async fn a_body_without_a_file_part_is_a_400() {
    let req = Request::post("/v1/audio/transcriptions")
        .header("content-type", format!("multipart/form-data; boundary={BOUNDARY}"))
        .body(Body::from(format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nx\r\n--{BOUNDARY}--\r\n")))
        .unwrap();
    assert_eq!(
        app().oneshot(req).await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
}

fn upload(model: Option<&str>, filename: &str) -> Vec<u8> {
    let mut b = Vec::new();
    if let Some(m) = model {
        b.extend_from_slice(
            format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{m}\r\n"
            )
            .as_bytes(),
        );
    }
    b.extend_from_slice(format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: audio/x\r\n\r\nabc\r\n--{BOUNDARY}--\r\n").as_bytes());
    b
}

async fn status_of(body: Vec<u8>) -> StatusCode {
    let req = Request::post("/v1/audio/transcriptions")
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .body(Body::from(body))
        .unwrap();
    app().oneshot(req).await.unwrap().status()
}

#[tokio::test]
async fn a_request_without_a_model_field_is_a_400() {
    assert_eq!(
        status_of(upload(None, "voice-note.wav")).await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        status_of(upload(Some(""), "voice-note.wav")).await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        status_of(upload(Some("whisper-1"), "voice-note.wav")).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_filename_extension_outside_the_openai_list_is_a_400() {
    for ok in [
        "flac", "m4a", "mp3", "mp4", "mpeg", "mpga", "oga", "ogg", "wav", "webm", "WAV",
    ] {
        assert_eq!(
            status_of(upload(Some("m"), &format!("voice-note.{ok}"))).await,
            StatusCode::OK,
            "{ok}"
        );
    }
    for bad in [
        "voice-note.aac",
        "voice-note.audio",
        "voice-note",
        "voice-note.",
        "voice-note.txt",
    ] {
        assert_eq!(
            status_of(upload(Some("m"), bad)).await,
            StatusCode::BAD_REQUEST,
            "{bad}"
        );
    }
}

#[tokio::test]
async fn the_speech_route_returns_the_427_byte_mp3() {
    let (status, ct, body) = speak(
        app(),
        json!({"model": "tts-1", "input": "hello", "voice": "alloy", "response_format": "mp3"}),
    )
    .await;
    assert_eq!(
        (status, ct.as_deref()),
        (StatusCode::OK, Some("audio/mpeg"))
    );
    assert_eq!(body.len(), 427);
    assert!(body.starts_with(b"ID3"));
    assert_eq!(body, tiny_mp3());
}

#[tokio::test]
async fn another_format_is_a_400_and_fail_tts_is_a_500() {
    let (status, _, _) = speak(app(), json!({"input": "hello", "response_format": "wav"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, _) = speak(
        app(),
        json!({"input": "please FAIL_TTS now", "response_format": "mp3"}),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn both_routes_are_recorded_in_debug_calls() {
    let router = app();
    let file = b"abcdef";
    assert_eq!(transcribe(router.clone(), file).await.0, StatusCode::OK);
    assert_eq!(
        speak(
            router.clone(),
            json!({"input": "hi", "response_format": "mp3"})
        )
        .await
        .0,
        StatusCode::OK
    );
    let recorded = calls(router).await;
    assert_eq!(recorded.len(), 2, "{recorded:?}");
    assert_eq!(
        (recorded[0]["path"].as_str(), recorded[0]["bytes"].as_u64()),
        (Some("/v1/audio/transcriptions"), Some(6))
    );
    assert!(recorded[0]["headers"].is_object());
    assert_eq!(
        (recorded[1]["path"].as_str(), recorded[1]["format"].as_str()),
        (Some("/v1/audio/speech"), Some("mp3"))
    );
}
