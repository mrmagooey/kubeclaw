//! The `kubeclaw/speak` built-in (docs/specs/2026-12-03-v2-voice.md section 4): turns the model's text into an MP3 voice message that
//! rides the reply to the user as an outbound attachment. Registered only when `KUBECLAW_TTS_UPSTREAM` is set, offered to a principal
//! granted `invoke tool:kubeclaw/speak` (never seeded), never offered to a subagent run.
//!
//! Every refusal happens before the upstream is called, so a refused call spends nothing. The result is MCP-shaped: an `audio` block
//! for the user only plus a text block, so `rich::normalize_tool_content` delivers the blob and the model and the stored tool row see
//! `[user-facing attachment: audio/mpeg, <n> bytes]`, never base64. The raw result (base64 included) is what an `on_tool_result` guard
//! that opted into `content` receives, as for any tool that returns audio.

use super::tools::{user_bail, user_err, BuiltinTool, CallMeta, MediaCtx};
use super::{rich, OutboundSink, TurnContext};
use crate::audio_config::TtsSpec;
use crate::llm::audio::{AudioClient, TTS_RESPONSE_CAP};
use base64::Engine;
use serde_json::{json, Value};
use std::sync::Arc;

pub const SPEAK_TOOL: &str = "kubeclaw/speak";
/// OpenAI's input limit for speech synthesis.
pub const MAX_SPEAK_CHARS: usize = 4096;

pub struct SpeakBuiltin {
    client: Arc<AudioClient>,
    entry: String,
    model: String,
    voice: String,
    outbound: Arc<dyn OutboundSink>,
}

impl SpeakBuiltin {
    pub fn new(client: Arc<AudioClient>, spec: &TtsSpec, outbound: Arc<dyn OutboundSink>) -> Self {
        Self {
            client,
            entry: spec.entry.clone(),
            model: spec.model.clone(),
            voice: spec.voice.clone(),
            outbound,
        }
    }

    /// Steps 1-4: the refusals that precede any spend. Returns the text to speak.
    async fn check_request(
        &self,
        ctx: &TurnContext,
        rich: &rich::TurnRichState,
        arguments: &Value,
    ) -> anyhow::Result<String> {
        let text = match arguments["text"].as_str() {
            Some(t) if !t.trim().is_empty() => t,
            _ => user_bail!("text is required"),
        };
        if text.chars().count() > MAX_SPEAK_CHARS {
            user_bail!("text is too long: at most {MAX_SPEAK_CHARS} characters");
        }
        if !self
            .outbound
            .accepts_attachments_for(&ctx.turn_id.0, &ctx.channel_instance)
            .await
        {
            user_bail!("this channel cannot deliver audio");
        }
        if !rich.has_delivery_room(TTS_RESPONSE_CAP) {
            user_bail!("no room for another attachment in this turn");
        }
        Ok(text.to_string())
    }

    /// Steps 5-7: the upstream call and the MCP-shaped result. The upstream's error is logged, never shown.
    async fn synthesize(&self, text: &str) -> anyhow::Result<Value> {
        let bytes = self
            .client
            .speak(&self.entry, &self.model, &self.voice, text)
            .await
            .map_err(|e| {
                tracing::warn!(error = %e, "speech synthesis failed");
                user_err!("speech synthesis failed")
            })?;
        if !rich::magic_ok("audio/mpeg", &bytes) {
            tracing::warn!(
                bytes = bytes.len(),
                "speech synthesis returned a file that is not an mp3"
            );
            user_bail!("speech synthesis returned an unusable file");
        }
        Ok(json!({
            "content": [
                {
                    "type": "audio",
                    "mimeType": "audio/mpeg",
                    "data": base64::engine::general_purpose::STANDARD.encode(&bytes),
                    "annotations": {"audience": ["user"]},
                },
                {"type": "text", "text": format!("spoke {} chars", text.chars().count())},
            ],
            "isError": false,
        }))
    }
}

#[async_trait::async_trait]
impl BuiltinTool for SpeakBuiltin {
    fn name(&self) -> &'static str {
        SPEAK_TOOL
    }
    fn description(&self) -> &'static str {
        "Speaks text aloud: converts `text` (at most 4096 characters) to an MP3 voice message and attaches it to your reply for the \
         user. Use it when the user sent a voice note or asked to hear the answer. You do not receive the audio; your normal text \
         reply is still sent."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {"text": {"type": "string", "minLength": 1, "maxLength": MAX_SPEAK_CHARS}},
            "required": ["text"],
            "additionalProperties": false,
        })
    }
    fn offered_in(&self, ctx: &TurnContext) -> bool {
        ctx.agent_run().is_none()
    }
    async fn call(
        &self,
        _ctx: &TurnContext,
        _arguments: Value,
        _meta: CallMeta,
    ) -> anyhow::Result<Value> {
        anyhow::bail!("kubeclaw/speak is dispatched with the turn's media context")
    }
    async fn call_with_media(
        &self,
        ctx: &TurnContext,
        arguments: Value,
        _meta: CallMeta,
        media: &mut MediaCtx<'_>,
    ) -> anyhow::Result<Value> {
        let text = self.check_request(ctx, media.rich, &arguments).await?;
        self.synthesize(&text).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::TurnKind;
    use kubeclaw_broker::KeyRing;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn tiny_mp3() -> Vec<u8> {
        let mut v = b"ID3\x03\x00\x00\x00\x00\x00\x00".to_vec();
        v.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
        v.resize(10 + 417, 0);
        v
    }

    struct Sink(bool);
    #[async_trait::async_trait]
    impl OutboundSink for Sink {
        fn bind_turn(&self, _t: &str, _i: &str) {}
        fn accepts_attachments(&self, _t: &str, _i: &str) -> bool {
            self.0
        }
        async fn send_start(&self, _t: &str, _c: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn send_chunk(&self, _t: &str, _d: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn send_end(
            &self,
            _t: &str,
            _text: &str,
            _error: Option<String>,
            _rich: crate::turn::OutboundRich,
        ) -> anyhow::Result<crate::RouteOutcome> {
            Ok(crate::RouteOutcome::Delivered)
        }
    }

    fn ctx(kind: TurnKind) -> TurnContext {
        TurnContext {
            started_via: None,
            kind,
            native_identity: None,
            native_message_id: None,
            origin: Default::default(),
            conversation: crate::ids::ConversationId(uuid::Uuid::new_v4()),
            principal: kubeclaw_store::PrincipalId(uuid::Uuid::new_v4()),
            channel_instance: "chan-1".into(),
            conversation_ref: "conv-1".into(),
            turn_id: crate::ids::TurnId("turn-1".into()),
        }
    }

    fn tool(server: &MockServer, accepts: bool) -> SpeakBuiltin {
        let client = Arc::new(AudioClient::new(server.uri(), KeyRing::generate("k1")));
        let spec = TtsSpec {
            entry: "voice".into(),
            model: "tts-1".into(),
            voice: "alloy".into(),
        };
        SpeakBuiltin::new(client, &spec, Arc::new(Sink(accepts)))
    }

    async fn speech_server(body: Vec<u8>) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/voice/v1/audio/speech"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
            .mount(&server)
            .await;
        server
    }

    /// Runs one call and returns its result with the turn state it filled.
    async fn call(
        tool: &SpeakBuiltin,
        rich: &mut rich::TurnRichState,
        args: Value,
    ) -> anyhow::Result<Value> {
        let llm = crate::llm::FakeLlm::scripted(vec![]);
        let mut media = MediaCtx {
            tool_use_id: "toolu_1",
            rich,
            llm: &llm,
            model: "m",
            window: 100_000,
        };
        tool.call_with_media(
            &ctx(TurnKind::Inbound),
            args,
            CallMeta { group_size: 1 },
            &mut media,
        )
        .await
    }

    fn marked(err: anyhow::Error) -> String {
        err.downcast_ref::<crate::turn::tools::ToolError>()
            .expect("a marked tool error")
            .to_string()
    }

    #[tokio::test]
    async fn every_refusal_is_a_marked_error_and_spends_nothing() {
        let server = speech_server(tiny_mp3()).await;
        let mut rich = rich::TurnRichState::default();
        let t = tool(&server, true);
        for args in [json!({}), json!({"text": 5}), json!({"text": "   "})] {
            assert_eq!(
                marked(call(&t, &mut rich, args).await.unwrap_err()),
                "text is required"
            );
        }
        let long = "é".repeat(MAX_SPEAK_CHARS + 1);
        assert_eq!(
            marked(
                call(&t, &mut rich, json!({"text": long}))
                    .await
                    .unwrap_err()
            ),
            "text is too long: at most 4096 characters"
        );
        let deaf = tool(&server, false);
        assert_eq!(
            marked(
                call(&deaf, &mut rich, json!({"text": "hi"}))
                    .await
                    .unwrap_err()
            ),
            "this channel cannot deliver audio"
        );
        assert!(
            server.received_requests().await.unwrap().is_empty(),
            "nothing was spent"
        );
    }

    #[tokio::test]
    async fn a_full_attachment_budget_refuses_before_the_call() {
        let server = speech_server(tiny_mp3()).await;
        let mut rich = rich::TurnRichState::default();
        for i in 0..rich::MAX_TURN_ATTACHMENTS {
            let mut bytes = tiny_mp3();
            bytes[20] = i as u8 + 1;
            let result = json!({"content": [{"type": "audio", "mimeType": "audio/mpeg", "data": base64::engine::general_purpose::STANDARD.encode(&bytes), "annotations": {"audience": ["user"]}}], "isError": false});
            rich::normalize_tool_content("t", &result, &mut rich, false);
        }
        assert_eq!(rich.deliveries().len(), rich::MAX_TURN_ATTACHMENTS);
        let err = call(&tool(&server, true), &mut rich, json!({"text": "hi"}))
            .await
            .unwrap_err();
        assert_eq!(marked(err), "no room for another attachment in this turn");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn it_is_not_offered_to_a_subagent_run() {
        let t = tool_for_offer();
        assert!(t.offered_in(&ctx(TurnKind::Inbound)));
        assert!(t.offered_in(&ctx(TurnKind::Scheduled)));
        let run = TurnKind::AgentRun {
            run: uuid::Uuid::new_v4(),
            user_present: true,
            depth: 0,
            nest: false,
            scope_task: None,
            budget_root: None,
        };
        assert!(!t.offered_in(&ctx(run)));
    }

    fn tool_for_offer() -> SpeakBuiltin {
        let client = Arc::new(AudioClient::new(
            "http://127.0.0.1:1".into(),
            KeyRing::generate("k1"),
        ));
        let spec = TtsSpec {
            entry: "voice".into(),
            model: "tts-1".into(),
            voice: "alloy".into(),
        };
        SpeakBuiltin::new(client, &spec, Arc::new(Sink(true)))
    }

    #[tokio::test]
    async fn success_delivers_the_mp3_and_the_model_text_has_no_base64() {
        let mp3 = tiny_mp3();
        let server = speech_server(mp3.clone()).await;
        let mut rich = rich::TurnRichState::default();
        let value = call(&tool(&server, true), &mut rich, json!({"text": "héllo"}))
            .await
            .unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&mp3);
        let wrapped = rich::wrap_non_mcp(value);
        let norm = rich::normalize_tool_content("toolu_1", &wrapped, &mut rich, false);
        assert!(!norm.is_error);
        assert_eq!(rich.deliveries().len(), 1);
        assert_eq!(rich.deliveries()[0].mime, "audio/mpeg");
        assert_eq!(rich.deliveries()[0].bytes, mp3);
        assert!(
            norm.text.contains(&format!(
                "[user-facing attachment: audio/mpeg, {} bytes]",
                mp3.len()
            )),
            "{}",
            norm.text
        );
        assert!(norm.text.contains("spoke 5 chars"), "{}", norm.text);
        assert!(
            !norm.text.contains(&b64[..20]),
            "no base64 reaches the model or the stored row"
        );
        let sent = &server.received_requests().await.unwrap()[0];
        let body: Value = serde_json::from_slice(&sent.body).unwrap();
        assert_eq!(
            (
                body["input"].as_str(),
                body["voice"].as_str(),
                body["response_format"].as_str()
            ),
            (Some("héllo"), Some("alloy"), Some("mp3"))
        );
    }

    #[tokio::test]
    async fn an_oversized_answer_is_a_synthesis_failure_and_a_non_mp3_is_unusable() {
        let big = speech_server(vec![b'I'; 6 * 1024 * 1024]).await;
        let mut rich = rich::TurnRichState::default();
        let err = call(&tool(&big, true), &mut rich, json!({"text": "hi"}))
            .await
            .unwrap_err();
        assert_eq!(marked(err), "speech synthesis failed");
        let junk = speech_server(b"not an mp3 at all".to_vec()).await;
        let err = call(&tool(&junk, true), &mut rich, json!({"text": "hi"}))
            .await
            .unwrap_err();
        assert_eq!(marked(err), "speech synthesis returned an unusable file");
        assert!(rich.deliveries().is_empty());
    }

    #[tokio::test]
    async fn a_hung_synthesis_is_cut_at_the_total_timeout() {
        assert_eq!(crate::llm::audio::TTS_TOTAL_TIMEOUT.as_secs(), 90);
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/voice/v1/audio/speech"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(tiny_mp3())
                    .set_delay(std::time::Duration::from_secs(5)),
            )
            .mount(&server)
            .await;
        let ms = std::time::Duration::from_millis;
        let client = Arc::new(AudioClient::with_all_timeouts(
            server.uri(),
            KeyRing::generate("k1"),
            ms(200),
            ms(200),
            ms(200),
        ));
        let spec = TtsSpec {
            entry: "voice".into(),
            model: "tts-1".into(),
            voice: "alloy".into(),
        };
        let t = SpeakBuiltin::new(client, &spec, Arc::new(Sink(true)));
        let before = crate::turn::metrics::audio_requests_total("tts", "timeout");
        let mut rich = rich::TurnRichState::default();
        let started = std::time::Instant::now();
        let err = call(&t, &mut rich, json!({"text": "hi"}))
            .await
            .unwrap_err();
        assert_eq!(marked(err), "speech synthesis failed");
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
        assert!(
            crate::turn::metrics::audio_requests_total("tts", "timeout") > before,
            "the total timeout records `timeout`"
        );
    }

    #[test]
    fn the_schema_and_description_state_the_limits() {
        let t = tool_for_offer();
        assert_eq!(t.name(), "kubeclaw/speak");
        let schema = t.input_schema();
        assert_eq!(schema["properties"]["text"]["maxLength"], 4096);
        assert_eq!(schema["additionalProperties"], false);
        assert!(t.description().contains("4096"));
    }
}
