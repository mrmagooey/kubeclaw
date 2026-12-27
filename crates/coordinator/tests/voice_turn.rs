//! Voice and audio through a real `run_turn` (docs/specs/2026-12-03-v2-voice.md section 9): real Postgres, `FakeLlm`, a wiremock
//! STT/TTS upstream behind the real `AudioClient`. Covers the speech-to-text fallback for an uncovered voice note (transcript reaches
//! the model, is stored as retained text, is readable next turn, is reused on resume, never fires when a capability covers the item,
//! fails the turn with fixed text), the pinned "no STT" error, and `kubeclaw/speak` (audio rides the reply; refusals spend nothing).
mod common;

use common::{
    done, grant_both, insert_channel, insert_user, result_block, rich_deps, seed_capability,
    tool_call, turn_ctx, RecordingSink,
};
use kubeclaw_broker::KeyRing;
use kubeclaw_coordinator::audio_config::{SttSpec, TtsSpec};
use kubeclaw_coordinator::llm::audio::AudioClient;
use kubeclaw_coordinator::llm::{CompletionRequest, FakeLlm};
use kubeclaw_coordinator::turn::control::TurnControl;
use kubeclaw_coordinator::turn::speak::SpeakBuiltin;
use kubeclaw_coordinator::turn::stt::Stt;
use kubeclaw_coordinator::turn::{OutboundRich, OutboundSink, TurnDeps};
use kubeclaw_coordinator::{
    run_turn, CallResult, FakeCapability, ReadAttachmentBuiltin, RouteOutcome,
};
use kubeclaw_proto::channel::AttachmentRef;
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const CHAN: &str = "chan-1";
const NONE_ENABLED: &str = "audio attachments need a transcription capability; none is enabled";
const FAILED: &str = "audio transcription failed";
const DOCUMENT_UNCOVERED: &str =
    "document attachments need a capability whose on_attachment mime filter covers them; none is enabled";
const TRANSCRIPT: &str = "please book the 9am train";

/// 427 bytes: `ID3` v2.3 header (10 bytes, tag size 0) + one MPEG-1 Layer III frame (header FF FB 90 00, 417 bytes in all).
fn tiny_mp3() -> Vec<u8> {
    let mut v = b"ID3\x03\x00\x00\x00\x00\x00\x00".to_vec();
    v.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
    v.resize(10 + 417, 0);
    v
}

fn sha_of(c: char) -> String {
    c.to_string().repeat(64)
}

fn handle_of(c: char) -> String {
    format!("att_{}", c.to_string().repeat(12))
}

fn aref(sha: &str, mime: &str) -> AttachmentRef {
    AttachmentRef {
        uri: format!("blob:sha256:{sha}"),
        name: "note.wav".to_string(),
        mime: mime.to_string(),
        size: 24,
        sha256: sha.to_string(),
    }
}

async fn store_voice(pool: &PgPool, c: char) -> AttachmentRef {
    let sha = sha_of(c);
    let bytes = format!("RIFF....WAVEfmt note {c}").into_bytes();
    kubeclaw_store::attachment::insert_blob(
        pool,
        CHAN,
        &sha,
        "audio/wav",
        bytes.len() as i64,
        &bytes,
    )
    .await
    .unwrap();
    aref(&sha, "audio/wav")
}

// ---------- the world ----------

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    alice: PrincipalId,
    upstream: MockServer,
    client: Arc<AudioClient>,
    sink: Arc<RecordingSink>,
}

async fn world() -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    grant_both(&pool, &alice, CHAN, "tool:kubeclaw/read_attachment").await;
    grant_both(&pool, &alice, CHAN, "tool:kubeclaw/speak").await;
    let upstream = MockServer::start().await;
    let client = Arc::new(AudioClient::new(upstream.uri(), KeyRing::generate("voice")));
    W {
        pool,
        _g: g,
        alice,
        upstream,
        client,
        sink: Arc::new(RecordingSink::default()),
    }
}

async fn mount_stt(w: &W, status: u16) {
    let body = json!({"text": TRANSCRIPT});
    Mock::given(method("POST"))
        .and(path("/stt/v1/audio/transcriptions"))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(&w.upstream)
        .await;
}

async fn mount_tts(w: &W) {
    Mock::given(method("POST"))
        .and(path("/tts/v1/audio/speech"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "audio/mpeg")
                .set_body_bytes(tiny_mp3()),
        )
        .mount(&w.upstream)
        .await;
}

/// Requests the upstream saw on `p` (the full path including the catalog entry).
async fn seen(w: &W, p: &str) -> usize {
    w.upstream
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == p)
        .count()
}

fn stt(w: &W) -> Arc<Stt> {
    let spec = SttSpec {
        entry: "stt".into(),
        model: "whisper-1".into(),
        timeout_secs: 180,
    };
    Arc::new(Stt::new(w.client.clone(), &spec))
}

fn speak(w: &W, sink: Arc<dyn OutboundSink>) -> Arc<SpeakBuiltin> {
    let spec = TtsSpec {
        entry: "tts".into(),
        model: "tts-1".into(),
        voice: "alloy".into(),
    };
    Arc::new(SpeakBuiltin::new(w.client.clone(), &spec, sink))
}

/// Deps with STT on (`with_stt`), the read built-in, and speak when `tts`.
fn deps(w: &W, llm: Arc<FakeLlm>, with_stt: bool, tts: Option<Arc<dyn OutboundSink>>) -> TurnDeps {
    let cap: Arc<dyn kubeclaw_coordinator::CapabilityClient> =
        Arc::new(FakeCapability::new(vec![], HashMap::new()));
    let mut d = rich_deps(w.pool.clone(), llm, cap, w.sink.clone());
    d.builtins = vec![Arc::new(ReadAttachmentBuiltin::new(w.pool.clone()))];
    if let Some(sink) = tts {
        d.builtins.push(speak(w, sink));
    }
    if with_stt {
        d.turn_control = Arc::new(TurnControl::default().with_stt(Some(stt(w))));
    }
    d
}

async fn say(w: &W, d: &TurnDeps, conv: &str, text: &str, atts: Vec<AttachmentRef>) {
    let ctx = turn_ctx(&w.pool, w.alice, CHAN, conv).await;
    run_turn(d, ctx, Some(text.to_string()), atts)
        .await
        .unwrap();
}

fn wire(req: &CompletionRequest) -> String {
    serde_json::to_string(&req.messages).unwrap()
}

async fn user_rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM message WHERE role = 'user'")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn retained(pool: &PgPool) -> Vec<Option<Value>> {
    sqlx::query_scalar("SELECT retained FROM message_attachment ORDER BY message_id, ord")
        .fetch_all(pool)
        .await
        .unwrap()
}

// ---------- the speech-to-text fallback ----------

#[tokio::test]
async fn a_voice_note_without_a_capability_is_transcribed_and_the_model_sees_the_transcript() {
    let w = world().await;
    mount_stt(&w, 200).await;
    let llm = Arc::new(FakeLlm::scripted(vec![done()]));
    let a = store_voice(&w.pool, 'a').await;
    say(
        &w,
        &deps(&w, llm.clone(), true, None),
        "room",
        "listen",
        vec![a],
    )
    .await;
    assert!(w.sink.last_end().error.is_none(), "{:?}", w.sink.last_end());
    assert_eq!(seen(&w, "/stt/v1/audio/transcriptions").await, 1);
    let sent = wire(&llm.requests()[0]);
    assert!(
        sent.contains(&format!("[Voice note 1/1 (audio/wav)]: {TRANSCRIPT}")),
        "{sent}"
    );
    assert_eq!(
        retained(&w.pool).await,
        vec![Some(json!([{"by": "kubeclaw/stt", "text": TRANSCRIPT}]))]
    );
}

#[tokio::test]
async fn stt_text_is_not_framed() {
    // The transcript is the user's own words: it is never wrapped in the data-not-instructions frame that capability hook text gets.
    let w = world().await;
    mount_stt(&w, 200).await;
    let llm = Arc::new(FakeLlm::scripted(vec![done()]));
    let a = store_voice(&w.pool, 'a').await;
    say(
        &w,
        &deps(&w, llm.clone(), true, None),
        "room",
        "listen",
        vec![a],
    )
    .await;
    let sent = wire(&llm.requests()[0]);
    assert!(sent.contains(TRANSCRIPT), "{sent}");
    assert!(
        !sent.contains("Context from capability")
            && !sent.contains("End of context from capability"),
        "{sent}"
    );
}

#[tokio::test]
async fn a_later_turn_reads_the_stored_transcript() {
    let w = world().await;
    mount_stt(&w, 200).await;
    let a = store_voice(&w.pool, 'b').await;
    say(
        &w,
        &deps(&w, Arc::new(FakeLlm::scripted(vec![done()])), true, None),
        "room",
        "listen",
        vec![a],
    )
    .await;
    let read = json!({"handle": handle_of('b'), "text": true});
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("r1", "kubeclaw/read_attachment", read),
        done(),
    ]));
    say(
        &w,
        &deps(&w, llm.clone(), true, None),
        "room",
        "what did I say",
        vec![],
    )
    .await;
    let block = result_block(&llm.requests()[1], "r1");
    assert_ne!(block["is_error"], json!(true), "{block}");
    let text = match block["content"].as_str() {
        Some(s) => s.to_string(),
        None => block["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
    };
    let got: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    assert_eq!(got["status"], "retained_text", "{text}");
    assert_eq!(got["retained_by"], json!(["kubeclaw/stt"]), "{text}");
    assert!(
        got["text"]
            .as_str()
            .unwrap_or_default()
            .contains(TRANSCRIPT),
        "{text}"
    );
    assert_eq!(
        seen(&w, "/stt/v1/audio/transcriptions").await,
        1,
        "reading it back makes no new request"
    );
}

/// S10-2: with no `read_attachment` built-in offered, the second turn's request already carries what the first note said, inline next to the
/// note, while the first turn's own request carried only the injected line.
#[tokio::test]
async fn a_later_turn_sees_the_transcript_in_history_without_the_read_attachment_grant() {
    let w = world().await;
    mount_stt(&w, 200).await;
    let first = Arc::new(FakeLlm::scripted(vec![done()]));
    let a = store_voice(&w.pool, 'e').await;
    say(
        &w,
        &deps(&w, first.clone(), true, None),
        "room",
        "listen",
        vec![a],
    )
    .await;
    let one = wire(&first.requests()[0]);
    assert!(
        one.contains(&format!("[Voice note 1/1 (audio/wav)]: {TRANSCRIPT}")),
        "{one}"
    );
    assert!(
        !one.contains("transcript]:"),
        "the live turn is not duplicated: {one}"
    );
    let second = Arc::new(FakeLlm::scripted(vec![done()]));
    let mut d = deps(&w, second.clone(), true, None);
    d.builtins.clear(); // no `read_attachment` at all: the model can only see what the history shows
    say(&w, &d, "room", "what did I say", vec![]).await;
    let two = wire(&second.requests()[0]);
    assert!(
        two.contains(&format!("[Voice note 1/1 transcript]: {TRANSCRIPT}")),
        "{two}"
    );
    assert_eq!(
        seen(&w, "/stt/v1/audio/transcriptions").await,
        1,
        "history reuse makes no request"
    );
}

/// T5: bare ADTS AAC is never sent; the rest of the turn proceeds.
#[tokio::test]
async fn an_unsupported_audio_format_is_not_sent_and_the_turn_proceeds() {
    let w = world().await;
    mount_stt(&w, 200).await;
    let sha = sha_of('f');
    let mut adts = vec![0xFF, 0xF1, 0x50, 0x80];
    adts.resize(24, 0);
    kubeclaw_store::attachment::insert_blob(
        &w.pool,
        CHAN,
        &sha,
        "audio/aac",
        adts.len() as i64,
        &adts,
    )
    .await
    .unwrap();
    let llm = Arc::new(FakeLlm::scripted(vec![done()]));
    say(
        &w,
        &deps(&w, llm.clone(), true, None),
        "room",
        "listen",
        vec![aref(&sha, "audio/aac")],
    )
    .await;
    assert!(w.sink.last_end().error.is_none(), "{:?}", w.sink.last_end());
    assert_eq!(
        seen(&w, "/stt/v1/audio/transcriptions").await,
        0,
        "no spend"
    );
    let sent = wire(&llm.requests()[0]);
    assert!(
        sent.contains("[Voice note 1/1 (audio/aac)]: [unsupported audio format]"),
        "{sent}"
    );
}

#[tokio::test]
async fn a_capability_that_covers_the_item_makes_no_stt_request() {
    let w = world().await;
    mount_stt(&w, 200).await;
    seed_capability(
        &w.pool,
        "transcriber",
        "http://transcriber.test/mcp",
        &["kubeclaw/on_attachment"],
    )
    .await;
    grant_both(&w.pool, &w.alice, CHAN, "capability:transcriber").await;
    let result = CallResult {
        content: json!([{"type": "text", "text": "transcript: from the capability"}]),
        is_error: false,
        structured_content: None,
    };
    let cap: Arc<dyn kubeclaw_coordinator::CapabilityClient> = Arc::new(FakeCapability::new(
        vec![],
        HashMap::from([("kubeclaw/on_attachment".to_string(), result)]),
    ));
    let llm = Arc::new(FakeLlm::scripted(vec![done()]));
    let mut d = deps(&w, llm.clone(), true, None);
    d.capabilities = cap;
    let a = store_voice(&w.pool, 'c').await;
    say(&w, &d, "room", "listen", vec![a]).await;
    assert!(w.sink.last_end().error.is_none(), "{:?}", w.sink.last_end());
    let sent = wire(&llm.requests()[0]);
    assert!(
        sent.contains("from the capability") && !sent.contains("[Voice note"),
        "{sent}"
    );
    assert!(
        w.upstream.received_requests().await.unwrap().is_empty(),
        "the capability won: no STT request at all"
    );
}

#[tokio::test]
async fn a_failing_stt_fails_the_turn_with_the_fixed_text_and_stores_no_user_row() {
    let w = world().await;
    mount_stt(&w, 400).await;
    let llm = Arc::new(FakeLlm::scripted(vec![done()]));
    let a = store_voice(&w.pool, 'd').await;
    say(
        &w,
        &deps(&w, llm.clone(), true, None),
        "room",
        "listen",
        vec![a],
    )
    .await;
    assert_eq!(w.sink.last_end().error.as_deref(), Some(FAILED));
    assert!(llm.requests().is_empty(), "the model is never called");
    assert_eq!(user_rows(&w.pool).await, 0);
    assert_eq!(seen(&w, "/stt/v1/audio/transcriptions").await, 1);
}

#[tokio::test]
async fn with_stt_unset_the_old_audio_error_is_unchanged() {
    let w = world().await;
    mount_stt(&w, 200).await;
    let llm = Arc::new(FakeLlm::scripted(vec![done()]));
    let a = store_voice(&w.pool, 'e').await;
    say(
        &w,
        &deps(&w, llm.clone(), false, None),
        "room",
        "listen",
        vec![a],
    )
    .await;
    assert_eq!(w.sink.last_end().error.as_deref(), Some(NONE_ENABLED));
    assert!(llm.requests().is_empty());
    assert_eq!(user_rows(&w.pool).await, 0);
    assert!(w.upstream.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn five_uncovered_voice_notes_fail_before_any_request() {
    let w = world().await;
    mount_stt(&w, 200).await;
    let llm = Arc::new(FakeLlm::scripted(vec![done()]));
    let mut atts = Vec::new();
    for c in ['1', '2', '3', '4', '5'] {
        atts.push(store_voice(&w.pool, c).await);
    }
    say(
        &w,
        &deps(&w, llm.clone(), true, None),
        "room",
        "listen",
        atts,
    )
    .await;
    assert_eq!(w.sink.last_end().error.as_deref(), Some(FAILED));
    assert!(llm.requests().is_empty());
    assert_eq!(user_rows(&w.pool).await, 0);
    assert!(
        w.upstream.received_requests().await.unwrap().is_empty(),
        "the cap is checked before any spend"
    );
}

#[tokio::test]
async fn a_voice_note_with_an_uncoverable_document_is_refused_before_any_stt_request() {
    let w = world().await;
    mount_stt(&w, 200).await;
    let llm = Arc::new(FakeLlm::scripted(vec![done()]));
    let voice = store_voice(&w.pool, '1').await;
    let bytes = vec![b'a'; kubeclaw_coordinator::blob::MAX_ATTACHMENT_BYTES];
    let sha = sha_of('d');
    kubeclaw_store::attachment::insert_blob(
        &w.pool,
        CHAN,
        &sha,
        "text/plain",
        bytes.len() as i64,
        &bytes,
    )
    .await
    .unwrap();
    let doc = AttachmentRef {
        size: bytes.len() as u64,
        ..aref(&sha, "text/plain")
    };
    say(
        &w,
        &deps(&w, llm.clone(), true, None),
        "room",
        "listen",
        vec![voice, doc],
    )
    .await;
    assert_eq!(w.sink.last_end().error.as_deref(), Some(DOCUMENT_UNCOVERED));
    assert!(llm.requests().is_empty());
    assert_eq!(user_rows(&w.pool).await, 0);
    assert!(
        w.upstream.received_requests().await.unwrap().is_empty(),
        "the later pure refusals are decided before any spend"
    );
}

// ---------- resume ----------

mod resume {
    use super::*;
    use kubeclaw_coordinator::turn::durable::{inbound_row, InboundTurnPayload, Phase1Gate};
    use kubeclaw_coordinator::turn::recovery::{recover_startup, Recovery};
    use kubeclaw_coordinator::{ConnectionRegistry, RegistryOutboundSink};
    use kubeclaw_proto::channel::coordinator_msg::Payload;
    use kubeclaw_store::conversation::NewUserRow;
    use kubeclaw_store::turn::{self as turn_store, ResumePatch, ResumePhase};
    use std::time::Duration;
    use tokio::sync::mpsc;
    use uuid::Uuid;

    /// A dead process left a running inbound turn whose committed input is a voice note with its stored transcript.
    async fn seed(w: &W, sha: &str) -> Uuid {
        let conv =
            kubeclaw_store::conversation::load_or_create_conversation(&w.pool, CHAN, "c-voice")
                .await
                .unwrap();
        let content = json!([
            {"type": "text", "text": "listen"},
            {"type": "kubeclaw_attachment", "sha256": sha, "mime": "audio/wav", "size": 24, "name": "note.wav"}
        ]);
        let stored = kubeclaw_store::attachment::RetainedText {
            ord: 0,
            parts: vec![kubeclaw_store::attachment::RetainedPart {
                by: "kubeclaw/stt".into(),
                text: "STORED BEFORE CRASH".into(),
            }],
        };
        let input = kubeclaw_store::conversation::append_user_row(
            &w.pool,
            NewUserRow {
                conversation: conv,
                instance: CHAN,
                conversation_ref: "c-voice",
                content: &content,
                attachment_shas: std::slice::from_ref(&sha.to_string()),
                native_identity: Some("alice-native"),
                anonymous_inbound: false,
                sender_principal: None,
                native_message_id: Some("native-1"),
                retained: &[stored],
            },
        )
        .await
        .unwrap();
        let (id, dead) = (Uuid::new_v4(), Uuid::new_v4());
        let payload = InboundTurnPayload {
            owner_principal: w.alice.0,
            owner_anon_subject: None,
            principal: w.alice.0,
            idem: None,
            text: "gone".into(),
            attachments: vec![],
            weak_sender: None,
            direct: false,
            native_identity: "alice-native".into(),
            conversation_kind: 0,
            native_message_id: "native-1".into(),
            claim: true,
            verified_hash: "h".into(),
        };
        let new = inbound_row(dead, id, CHAN, "c-voice", w.alice.0, &payload);
        let mut tx = w.pool.begin().await.unwrap();
        turn_store::admit_inbound_turn(&mut tx, CHAN, None, &new, true)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        turn_store::null_payload(&w.pool, &kubeclaw_store::fence::Fence::fresh(id, dead))
            .await
            .unwrap();
        turn_store::set_conversation_id(
            &w.pool,
            &kubeclaw_store::fence::Fence::fresh(id, dead),
            conv.0,
        )
        .await
        .unwrap();
        let patch = ResumePatch {
            phase: Some(ResumePhase::Input),
            input_last_id: Some(input),
            user_message_id: Some(input),
            direct: Some(false),
            conversation_kind: Some(0),
            native_identity: Some("alice-native".into()),
            native_message_id: Some("native-1".into()),
            ..Default::default()
        };
        assert!(turn_store::merge_resume(
            &w.pool,
            &kubeclaw_store::fence::Fence::fresh(id, dead),
            &patch
        )
        .await
        .unwrap());
        sqlx::query("UPDATE turn SET owner_instance = $2, lease_until = now() - interval '10 seconds' WHERE id = $1")
            .bind(id)
            .bind(dead)
            .execute(&w.pool)
            .await
            .unwrap();
        id
    }

    #[tokio::test]
    async fn a_resumed_turn_reuses_the_stored_transcript() {
        let w = world().await;
        mount_stt(&w, 200).await;
        let a = store_voice(&w.pool, 'f').await;
        let turn = seed(&w, &a.sha256).await;
        let registry = Arc::new(ConnectionRegistry::new());
        let sink = Arc::new(RegistryOutboundSink::new(registry.clone()));
        sink.set_pool(w.pool.clone());
        let (tx, mut rx) = mpsc::channel(64);
        registry.attach(CHAN.to_string(), Default::default(), tx, "h".into());
        let llm = Arc::new(FakeLlm::scripted(vec![done()]));
        let mut d = deps(&w, llm.clone(), true, None);
        d.outbound = sink.clone();
        let rec = Recovery::new(Arc::new(d), sink, Duration::from_secs(900))
            .with_resume(3, Duration::from_secs(3600));
        recover_startup(&rec, Phase1Gate::new().signal())
            .await
            .unwrap();
        let end = loop {
            let m = tokio::time::timeout(Duration::from_secs(20), rx.recv())
                .await
                .expect("no End")
                .expect("closed")
                .unwrap();
            if let Some(Payload::OutboundEnd(e)) = m.payload {
                break e;
            }
        };
        assert_eq!((end.turn_id, end.text.as_str()), (turn.to_string(), "done"));
        assert!(
            w.upstream.received_requests().await.unwrap().is_empty(),
            "the stored transcript is reused: zero STT requests"
        );
        let sent = wire(&llm.requests()[0]);
        assert!(
            sent.contains("[Voice note 1/1 (audio/wav)]: STORED BEFORE CRASH"),
            "{sent}"
        );
    }
}

// ---------- speak ----------

/// A sink that cannot deliver attachments (the adapter declared none); everything else is the recording sink.
struct NoAttachments(Arc<RecordingSink>);

#[async_trait::async_trait]
impl OutboundSink for NoAttachments {
    fn bind_turn(&self, turn_id: &str, instance_id: &str) {
        self.0.bind_turn(turn_id, instance_id)
    }
    fn accepts_attachments(&self, _turn_id: &str, _instance_id: &str) -> bool {
        false
    }
    async fn send_start(&self, turn_id: &str, conversation_ref: &str) -> anyhow::Result<()> {
        self.0.send_start(turn_id, conversation_ref).await
    }
    async fn send_chunk(&self, turn_id: &str, text_delta: &str) -> anyhow::Result<()> {
        self.0.send_chunk(turn_id, text_delta).await
    }
    async fn send_end(
        &self,
        turn_id: &str,
        text: &str,
        error: Option<String>,
        rich: OutboundRich,
    ) -> anyhow::Result<RouteOutcome> {
        self.0.send_end(turn_id, text, error, rich).await
    }
}

#[tokio::test]
async fn a_speak_call_attaches_mp3_to_the_reply() {
    let w = world().await;
    mount_tts(&w).await;
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("s1", "kubeclaw/speak", json!({"text": "hello there"})),
        done(),
    ]));
    let d = deps(&w, llm.clone(), false, Some(w.sink.clone()));
    say(&w, &d, "room", "say hi", vec![]).await;
    let end = w.sink.last_end();
    assert!(end.error.is_none(), "{end:?}");
    assert_eq!(end.rich.attachments.len(), 1, "{:?}", end.rich);
    let att = &end.rich.attachments[0];
    assert_eq!(att.mime, "audio/mpeg");
    let bytes = kubeclaw_store::attachment::fetch_blob_bytes(&w.pool, CHAN, &att.sha256)
        .await
        .unwrap()
        .expect("blob stored");
    assert_eq!(bytes, tiny_mp3());
    assert_eq!(seen(&w, "/tts/v1/audio/speech").await, 1);
    // The model and the stored tool row see a label, never the audio.
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD.encode(tiny_mp3());
    assert!(!wire(&llm.requests()[1]).contains(&b64));
    let rows: Vec<String> =
        sqlx::query_scalar("SELECT content::text FROM message WHERE role = 'tool'")
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert!(rows.iter().all(|r| !r.contains(&b64)), "{rows:?}");
    assert!(
        rows.iter()
            .any(|r| r.contains("user-facing attachment: audio/mpeg")),
        "{rows:?}"
    );
}

#[tokio::test]
async fn speak_refuses_on_a_channel_that_cannot_deliver_audio_without_spending() {
    let w = world().await;
    mount_tts(&w).await;
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("s1", "kubeclaw/speak", json!({"text": "hello there"})),
        done(),
    ]));
    let mut d = deps(
        &w,
        llm.clone(),
        false,
        Some(Arc::new(NoAttachments(w.sink.clone()))),
    );
    d.outbound = Arc::new(NoAttachments(w.sink.clone()));
    say(&w, &d, "room", "say hi", vec![]).await;
    let block = result_block(&llm.requests()[1], "s1");
    assert_eq!(block["is_error"], json!(true), "{block}");
    assert!(
        block
            .to_string()
            .contains("this channel cannot deliver audio"),
        "{block}"
    );
    assert!(
        w.upstream.received_requests().await.unwrap().is_empty(),
        "a refused call spends nothing"
    );
    assert!(w.sink.last_end().rich.attachments.is_empty());
    // control: the oversize and blank refusals also happen before any request
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("s2", "kubeclaw/speak", json!({"text": "   "})),
        done(),
    ]));
    let d = deps(&w, llm.clone(), false, Some(w.sink.clone()));
    say(&w, &d, "room", "say nothing", vec![]).await;
    assert_eq!(
        result_block(&llm.requests()[1], "s2")["is_error"],
        json!(true)
    );
    assert!(w.upstream.received_requests().await.unwrap().is_empty());
}
