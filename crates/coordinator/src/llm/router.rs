//! `RoutingProvider`: one `LlmProvider` over several named providers (docs/specs/2026-12-02-v2-multi-llm.md L9).
//!
//! A request goes to the provider its model is routed to (`KUBECLAW_MODEL_ROUTES`), else to the default provider (`anthropic`).
//! Capability questions without a model answer from the default provider; the `_for` variants answer from the routed one.
//!
//! Fallback (`KUBECLAW_MODEL_FALLBACKS`): when the call for the REQUESTED model fails before its stream yields anything with an eligible
//! error ([`fallback_eligible`]), the next model of that model's chain is tried with a stripped request ([`for_hop`]). The first item of
//! the stream is peeked so a failure that only shows on the first read hops too; once an item is committed nothing is retried or hopped.
//! A stream that ends with no event at all is a `Transport` failure (never an empty commit). A hop of a model that has a chain waits at
//! most the head timeout for the HTTP status and headers (`Timeout`), and a model that failed eligibly is skipped for the cooldown by later
//! calls with another target left (counted like a hop); the last target of a chain and a model without a chain are never skipped.
//! Every stream starts with `StreamEvent::Served`, naming the model and provider that answer it. The router meters every hop's final
//! outcome (`LlmProvider::meters_requests`); the retried attempts inside a provider were counted by the provider.

use super::routing_config::{LlmRouting, ProviderKind, ProviderSpec, DEFAULT_PROVIDER};
use super::{
    AnthropicProvider, CompletionRequest, CompletionStream, LlmProvider, LlmRequestError,
    MeteredStream, OpenAiChatProvider, RequestFailure, StreamEvent, TokensField,
};
use crate::turn::metrics::{record_llm_fallback, LlmOutcome, LlmTimer};
use async_trait::async_trait;
use futures::StreamExt;
use kubeclaw_broker::KeyRing;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub struct RoutingProvider {
    default: String,
    providers: BTreeMap<String, Arc<dyn LlmProvider>>,
    routes: HashMap<String, String>,
    /// Requested model -> the models tried after it, in order.
    fallbacks: HashMap<String, Vec<String>>,
    /// The wait for the response head of a hop that has a next target (`None`: unbounded beyond the client's total timeout).
    head_timeout: Option<Duration>,
    /// How long a model that failed eligibly is skipped (zero: never).
    cooldown: Duration,
    /// Model -> when its cooldown ends and the outcome that started it (the reason of the counted skips).
    cooled: Mutex<HashMap<String, (Instant, LlmOutcome)>>,
}

impl RoutingProvider {
    /// `default` and every route target must be a key of `providers`.
    pub fn new(
        default: &str,
        providers: BTreeMap<String, Arc<dyn LlmProvider>>,
        routes: HashMap<String, String>,
    ) -> anyhow::Result<Self> {
        if !providers.contains_key(default) {
            anyhow::bail!("the default LLM provider {default:?} is not defined");
        }
        for (model, target) in &routes {
            if !providers.contains_key(target) {
                anyhow::bail!("model {model:?} is routed to the undefined LLM provider {target:?}");
            }
        }
        Ok(Self {
            default: default.to_string(),
            providers,
            routes,
            fallbacks: HashMap::new(),
            head_timeout: None,
            cooldown: Duration::ZERO,
            cooled: Mutex::new(HashMap::new()),
        })
    }

    /// Bounds the wait for the HTTP status and headers of every hop that has a next target.
    pub fn with_head_timeout(mut self, t: Duration) -> Self {
        self.head_timeout = Some(t);
        self
    }

    /// Skips a model that failed eligibly for `d` (zero turns it off).
    pub fn with_cooldown(mut self, d: Duration) -> Self {
        self.cooldown = d;
        self
    }

    /// The outcome that cooled `model` when its cooldown is still running.
    fn cooled_reason(&self, model: &str) -> Option<LlmOutcome> {
        if self.cooldown.is_zero() {
            return None;
        }
        let mut cooled = self.cooled.lock().unwrap_or_else(|p| p.into_inner());
        match cooled.get(model) {
            Some((until, reason)) if *until > Instant::now() => Some(*reason),
            Some(_) => {
                cooled.remove(model);
                None
            }
            None => None,
        }
    }

    fn set_cooled(&self, model: &str, reason: LlmOutcome) {
        if !self.cooldown.is_zero() {
            self.cooled
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(model.to_string(), (Instant::now() + self.cooldown, reason));
        }
    }

    fn clear_cooled(&self, model: &str) {
        if !self.cooldown.is_zero() {
            self.cooled
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(model);
        }
    }

    /// Sets the fallback chains (requested model -> models tried after it).
    pub fn with_fallbacks(mut self, f: HashMap<String, Vec<String>>) -> Self {
        self.fallbacks = f;
        self
    }

    /// The name of the provider that answers `model`: its route, else the default provider.
    fn provider_name_for(&self, model: &str) -> &str {
        self.routes.get(model).unwrap_or(&self.default)
    }

    /// The route of `model`, else the default provider.
    fn provider_for(&self, model: &str) -> &dyn LlmProvider {
        self.providers[self.provider_name_for(model)].as_ref()
    }

    /// One hop: `req` to the provider `name`, the first stream item peeked. `Err` is a failure before anything was committed (already
    /// counted for this hop); `Ok` is the committed stream, `Served` first, whose end counts the hop. The hop's timer lives in this
    /// future while it awaits, so a dropped call counts `cancelled` once.
    async fn attempt(
        &self,
        name: &str,
        model: &str,
        req: CompletionRequest,
        head_timeout: Option<Duration>,
    ) -> anyhow::Result<CompletionStream> {
        let mut timer = LlmTimer::start(name);
        let call = self.providers[name].complete(req);
        let called = match head_timeout {
            None => call.await,
            Some(t) => tokio::time::timeout(t, call).await.unwrap_or_else(|_| {
                Err(LlmRequestError::new(
                    format!(
                        "no HTTP response head from provider {name:?} within {} s (KUBECLAW_LLM_HEAD_TIMEOUT_SECS)",
                        t.as_secs()
                    ),
                    RequestFailure::Timeout,
                ))
            }),
        };
        let mut stream = match called {
            Ok(s) => s,
            Err(e) => {
                timer.finish(LlmOutcome::from_error(&e));
                return Err(e);
            }
        };
        let first = match stream.next().await {
            Some(Err(e)) => {
                timer.finish(LlmOutcome::from_error(&e));
                return Err(e);
            }
            Some(Ok(ev)) => Ok(ev),
            // A stream with no event at all (a 200 that was not an SSE body, or cut at once) is a failed call, never an empty reply.
            None => {
                let e = LlmRequestError::new(
                    format!("provider {name:?} ended the response without any event"),
                    RequestFailure::Transport,
                );
                timer.finish(LlmOutcome::from_error(&e));
                return Err(e);
            }
        };
        let served = StreamEvent::Served {
            model: model.to_string(),
            provider: name.to_string(),
        };
        let committed: CompletionStream = Box::pin(futures::stream::iter([first]).chain(stream));
        Ok(Box::pin(
            futures::stream::once(std::future::ready(Ok(served)))
                .chain(MeteredStream::new(committed, timer)),
        ))
    }

    fn default_provider(&self) -> &dyn LlmProvider {
        self.providers[&self.default].as_ref()
    }
}

#[async_trait]
impl LlmProvider for RoutingProvider {
    async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        let mut chain = vec![req.model.clone()];
        chain.extend(
            self.fallbacks
                .get(&req.model)
                .into_iter()
                .flatten()
                .cloned(),
        );
        let mut original = Some(req);
        for (i, model) in chain.iter().enumerate() {
            let next = chain.get(i + 1);
            // A cooled model is skipped straight to the next target, which counts like a hop; the last target is always tried.
            if let (Some(next), Some(reason)) = (next, self.cooled_reason(model)) {
                record_llm_fallback(model, next, reason);
                tracing::info!(
                    from_model = %model, to_model = %next, reason = reason.as_str(),
                    "LLM model is cooling down after a failure; skipping it for the fallback model"
                );
                continue;
            }
            let hop = match (i, next.is_some()) {
                (0, true) => original.clone().expect("kept while a hop remains"),
                (0, false) => original.take().expect("taken once"),
                _ => for_hop(original.as_ref().expect("kept while a hop remains"), model),
            };
            let name = self.provider_name_for(model);
            // The head timeout bounds only a call that can hop: the last target keeps the client's total timeout.
            let head = next.and(self.head_timeout);
            let e = match self.attempt(name, model, hop, head).await {
                Ok(stream) => {
                    self.clear_cooled(model);
                    return Ok(stream);
                }
                Err(e) => e,
            };
            let Some(next) = next.filter(|_| fallback_eligible(&e)) else {
                return Err(e);
            };
            let reason = LlmOutcome::from_error(&e);
            self.set_cooled(model, reason);
            record_llm_fallback(model, next, reason);
            tracing::warn!(
                from_model = %model, to_model = %next, provider = %name, reason = reason.as_str(), error = %format!("{e:#}"),
                "LLM call failed before any stream event; trying the fallback model"
            );
        }
        unreachable!("the chain has at least one model and the last hop returns")
    }

    fn meters_requests(&self) -> bool {
        true
    }

    fn provider_label(&self) -> &str {
        &self.default
    }

    fn supports_images(&self) -> bool {
        self.default_provider().supports_images()
    }

    fn supports_document(&self, mime: &str) -> bool {
        self.default_provider().supports_document(mime)
    }

    fn supports_images_for(&self, model: &str) -> bool {
        self.provider_for(model).supports_images()
    }

    fn supports_document_for(&self, model: &str, mime: &str) -> bool {
        self.provider_for(model).supports_document(mime)
    }
}

/// Whether a failure before the first stream event may hop to the next model (E11): a typed request error that is a 429, any 5xx, a
/// timeout or a transport failure, or a bare `reqwest` timeout, connect or request error (not a builder, body or decode error). Every other error is final.
fn fallback_eligible(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        if let Some(r) = cause.downcast_ref::<LlmRequestError>() {
            return matches!(
                r.failure,
                RequestFailure::Status(429 | 500..=599)
                    | RequestFailure::Timeout
                    | RequestFailure::Transport
            );
        }
        cause
            .downcast_ref::<reqwest::Error>()
            .is_some_and(|r| r.is_timeout() || r.is_connect() || r.is_request())
    })
}

/// The request a fallback model gets: `req` for `model`, without thinking (its blocks are signed for the primary and its budget is the
/// primary's choice) and without the messages that held nothing else.
fn for_hop(req: &CompletionRequest, model: &str) -> CompletionRequest {
    let mut hop = req.clone();
    hop.model = model.to_string();
    hop.thinking_budget = None;
    for m in &mut hop.messages {
        if let Some(blocks) = m.content.as_array_mut() {
            blocks
                .retain(|b| !matches!(b["type"].as_str(), Some("thinking" | "redacted_thinking")));
        }
    }
    hop.messages
        .retain(|m| m.content.as_array().is_none_or(|a| !a.is_empty()));
    hop
}

fn build_one(spec: &ProviderSpec, bare: &str, keyring: &KeyRing) -> Arc<dyn LlmProvider> {
    match spec.kind {
        ProviderKind::Anthropic => {
            let p = AnthropicProvider::for_entry(bare.to_string(), &spec.entry, &spec.path);
            let p = if spec.noimages { p.without_images() } else { p };
            Arc::new(
                p.with_provider_name(&spec.name)
                    .with_keyring(keyring.clone()),
            )
        }
        ProviderKind::OpenAiChat => {
            let tokens_field = if spec.max_completion_tokens {
                TokensField::MaxCompletionTokens
            } else {
                TokensField::MaxTokens
            };
            Arc::new(
                OpenAiChatProvider::new(
                    bare.to_string(),
                    &spec.entry,
                    &spec.path,
                    !spec.noimages,
                    tokens_field,
                )
                .with_provider_name(&spec.name)
                .with_keyring(keyring.clone()),
            )
        }
    }
}

/// One provider per spec of `routing`, all reached through the bare broker origin `bare` and minting tokens with `keyring`; the default
/// provider is the one named `anthropic`.
pub fn build_routing_provider(
    routing: &LlmRouting,
    bare: &str,
    keyring: &KeyRing,
) -> anyhow::Result<Arc<RoutingProvider>> {
    let providers = routing
        .providers
        .iter()
        .map(|(name, spec)| (name.clone(), build_one(spec, bare, keyring)))
        .collect();
    let routes = routing
        .routes
        .iter()
        .map(|(m, p)| (m.clone(), p.clone()))
        .collect();
    let fallbacks = routing
        .fallbacks
        .iter()
        .map(|(m, c)| (m.clone(), c.clone()))
        .collect();
    Ok(Arc::new(
        RoutingProvider::new(DEFAULT_PROVIDER, providers, routes)?
            .with_fallbacks(fallbacks)
            .with_head_timeout(Duration::from_secs(routing.head_timeout_secs))
            .with_cooldown(Duration::from_secs(routing.fallback_cooldown_secs)),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use std::sync::Mutex;
    use std::time::Duration;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn a_bare_reqwest_builder_error_is_not_fallback_eligible() {
        let e = reqwest::Client::new().get("not a url").build().unwrap_err();
        assert!(e.is_builder());
        assert!(!fallback_eligible(&anyhow::Error::new(e)));
    }

    /// Records the models it was asked for; capabilities are fixed per instance.
    type Seen = Arc<Mutex<Vec<(String, String)>>>;

    struct Stub {
        name: &'static str,
        images: bool,
        docs: bool,
        seen: Seen,
    }

    #[async_trait]
    impl LlmProvider for Stub {
        async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
            self.seen
                .lock()
                .unwrap()
                .push((self.name.to_string(), req.model));
            Ok(Box::pin(futures::stream::iter([Ok(StreamEvent::End {
                stop_reason: "end_turn".into(),
            })])))
        }
        fn supports_images(&self) -> bool {
            self.images
        }
        fn supports_document(&self, _mime: &str) -> bool {
            self.docs
        }
    }

    fn request(model: &str) -> CompletionRequest {
        CompletionRequest {
            model: model.to_string(),
            system: None,
            messages: vec![],
            tools: vec![],
            max_tokens: 16,
            thinking_budget: None,
        }
    }

    fn stub_router(default: &str) -> (RoutingProvider, Seen) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mk = |name, images, docs| -> Arc<dyn LlmProvider> {
            Arc::new(Stub {
                name,
                images,
                docs,
                seen: seen.clone(),
            })
        };
        let providers = BTreeMap::from([
            ("anthropic".to_string(), mk("anthropic", true, true)),
            ("openai".to_string(), mk("openai", false, false)),
        ]);
        let routes = HashMap::from([("routed-model".to_string(), "openai".to_string())]);
        (
            RoutingProvider::new(default, providers, routes).unwrap(),
            seen,
        )
    }

    #[tokio::test]
    async fn a_routed_model_reaches_its_provider_and_an_unrouted_one_the_default() {
        let (r, seen) = stub_router("anthropic");
        let _ = r.complete(request("routed-model")).await.unwrap();
        let _ = r.complete(request("model-a")).await.unwrap();
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                ("openai".to_string(), "routed-model".to_string()),
                ("anthropic".to_string(), "model-a".to_string())
            ]
        );
    }

    #[tokio::test]
    async fn a_redefined_default_answers_unrouted_models() {
        let (r, seen) = stub_router("openai");
        let _ = r.complete(request("model-a")).await.unwrap();
        assert_eq!(
            *seen.lock().unwrap(),
            vec![("openai".to_string(), "model-a".to_string())]
        );
        assert!(
            !r.supports_images(),
            "the model-less answer is the default provider's"
        );
    }

    #[test]
    fn capabilities_are_answered_per_model_and_without_a_model_from_the_default() {
        let (r, _) = stub_router("anthropic");
        assert!(r.supports_images() && r.supports_document("application/pdf"));
        assert!(
            r.supports_images_for("model-a")
                && r.supports_document_for("model-a", "application/pdf")
        );
        assert!(!r.supports_images_for("routed-model"));
        assert!(!r.supports_document_for("routed-model", "application/pdf"));
    }

    #[test]
    fn new_refuses_an_unknown_default_or_target() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let one: Arc<dyn LlmProvider> = Arc::new(Stub {
            name: "a",
            images: true,
            docs: true,
            seen,
        });
        let providers = || BTreeMap::from([("a".to_string(), one.clone())]);
        let e = RoutingProvider::new("missing", providers(), HashMap::new())
            .err()
            .unwrap()
            .to_string();
        assert!(e.contains("missing"), "{e}");
        let routes = HashMap::from([("m".to_string(), "ghost".to_string())]);
        let e = RoutingProvider::new("a", providers(), routes)
            .err()
            .unwrap()
            .to_string();
        assert!(e.contains("ghost") && e.contains("\"m\""), "{e}");
        assert!(RoutingProvider::new("a", providers(), HashMap::new()).is_ok());
    }

    const MESSAGES_OK: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1}}}\n\n\
event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    const CHAT_OK: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

    #[tokio::test]
    async fn the_built_router_posts_to_each_providers_entry_and_path() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/anthropic/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(MESSAGES_OK, "text/event-stream"))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/chat/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(CHAT_OK, "text/event-stream"))
            .mount(&server)
            .await;
        let routing = LlmRouting::parse(
            Some(std::ffi::OsStr::new("openai=openai_chat:chat:noimages")),
            Some(std::ffi::OsStr::new("routed-model=openai")),
        )
        .unwrap();
        let ring = KeyRing::generate("k1");
        let router = build_routing_provider(&routing, &server.uri(), &ring).unwrap();
        for model in ["routed-model", "model-a"] {
            let mut s = router.complete(request(model)).await.unwrap();
            while s.next().await.is_some() {}
        }
        let reqs = server.received_requests().await.unwrap();
        let paths: Vec<&str> = reqs.iter().map(|r| r.url.path()).collect();
        assert_eq!(
            paths,
            ["/chat/v1/chat/completions", "/anthropic/v1/messages"]
        );
        let creds = |i: usize| {
            let t = reqs[i]
                .headers
                .get(kubeclaw_proto::TOKEN_HEADER)
                .unwrap()
                .to_str()
                .unwrap()
                .to_string();
            ring.verify(&t).unwrap().creds
        };
        assert_eq!(creds(0), vec!["chat".to_string()]);
        assert_eq!(creds(1), vec!["anthropic".to_string()]);
        let body: serde_json::Value = serde_json::from_slice(&reqs[0].body).unwrap();
        assert_eq!(body["model"], "routed-model");
        assert!(
            !router.supports_images_for("routed-model"),
            "noimages hides images for the provider's models"
        );
        assert!(router.supports_images_for("model-a"));
        assert!(!router.supports_document_for("routed-model", "application/pdf"));
    }

    #[test]
    fn the_default_routing_builds_the_builtin_only() {
        let ring = KeyRing::generate("k1");
        let router =
            build_routing_provider(&LlmRouting::default(), "http://broker.test", &ring).unwrap();
        assert!(router.supports_images() && router.supports_images_for("anything"));
        assert!(router.supports_document("application/pdf"));
    }

    #[test]
    fn a_max_completion_tokens_provider_builds() {
        let routing = LlmRouting::parse(
            Some(std::ffi::OsStr::new(
                "o=openai_chat:chat:max_completion_tokens",
            )),
            None,
        )
        .unwrap();
        assert!(build_routing_provider(&routing, "http://b", &KeyRing::generate("k1")).is_ok());
    }

    // ---- fallback ----

    use crate::llm::{Message, Role};
    use std::collections::VecDeque;

    type Script = anyhow::Result<Vec<anyhow::Result<StreamEvent>>>;

    /// One recorded provider call.
    #[derive(Debug, Clone, PartialEq)]
    struct Call {
        provider: &'static str,
        model: String,
        thinking_budget: Option<u32>,
        messages: Vec<Message>,
    }
    type Calls = Arc<Mutex<Vec<Call>>>;

    /// Pops the next scripted answer per call (an exhausted script answers with an `End` stream) and records the call.
    struct Scripted {
        name: &'static str,
        script: Mutex<VecDeque<Script>>,
        calls: Calls,
    }

    #[async_trait]
    impl LlmProvider for Scripted {
        async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
            self.calls.lock().unwrap().push(Call {
                provider: self.name,
                model: req.model.clone(),
                thinking_budget: req.thinking_budget,
                messages: req.messages.clone(),
            });
            let next = self.script.lock().unwrap().pop_front();
            match next.unwrap_or_else(|| Ok(vec![Ok(end())])) {
                Ok(events) => Ok(Box::pin(futures::stream::iter(events))),
                Err(e) => Err(e),
            }
        }
    }

    /// Never answers.
    struct Hang;
    #[async_trait]
    impl LlmProvider for Hang {
        async fn complete(&self, _: CompletionRequest) -> anyhow::Result<CompletionStream> {
            std::future::pending().await
        }
    }

    fn end() -> StreamEvent {
        StreamEvent::End {
            stop_reason: "end_turn".into(),
        }
    }

    fn text(t: &str) -> StreamEvent {
        StreamEvent::TextDelta(t.into())
    }

    fn typed(failure: RequestFailure, text: &str) -> anyhow::Error {
        anyhow::Error::new(LlmRequestError::for_test(text, failure))
    }

    fn status(s: u16) -> anyhow::Error {
        typed(RequestFailure::Status(s), &format!("status {s}"))
    }

    fn served(model: &str, provider: &str) -> String {
        format!(
            "{:?}",
            StreamEvent::Served {
                model: model.into(),
                provider: provider.into()
            }
        )
    }

    /// A router over `Scripted` providers named by `scripts`' keys (`anthropic` is the default and must be listed).
    fn scripted_router(
        scripts: Vec<(&'static str, Vec<Script>)>,
        routes: &[(&str, &str)],
        fallbacks: &[(&str, &[&str])],
    ) -> (RoutingProvider, Calls) {
        let calls: Calls = Arc::new(Mutex::new(Vec::new()));
        let providers = scripts
            .into_iter()
            .map(|(name, script)| {
                let p: Arc<dyn LlmProvider> = Arc::new(Scripted {
                    name,
                    script: Mutex::new(script.into()),
                    calls: calls.clone(),
                });
                (name.to_string(), p)
            })
            .collect();
        let routes = routes
            .iter()
            .map(|(m, p)| (m.to_string(), p.to_string()))
            .collect();
        let fallbacks = fallbacks
            .iter()
            .map(|(m, c)| (m.to_string(), c.iter().map(|x| x.to_string()).collect()))
            .collect();
        (
            RoutingProvider::new("anthropic", providers, routes)
                .unwrap()
                .with_fallbacks(fallbacks),
            calls,
        )
    }

    async fn drain(mut s: CompletionStream) -> Vec<String> {
        let mut out = Vec::new();
        while let Some(item) = s.next().await {
            out.push(match item {
                Ok(ev) => format!("{ev:?}"),
                Err(e) => format!("err:{e}"),
            });
        }
        out
    }

    fn models(calls: &Calls) -> Vec<String> {
        calls
            .lock()
            .unwrap()
            .iter()
            .map(|c| c.model.clone())
            .collect()
    }

    fn series(line_start: &str) -> f64 {
        let mut out = String::new();
        crate::turn::metrics::render(&mut out);
        out.lines()
            .find_map(|l| {
                l.strip_prefix(line_start)
                    .and_then(|rest| rest.trim().parse().ok())
            })
            .unwrap_or(0.0)
    }

    fn requests(outcome: &str, provider: &str) -> f64 {
        series(&format!(
            "kubeclaw_llm_requests_total{{outcome=\"{outcome}\",provider=\"{provider}\"}} "
        ))
    }

    fn fallbacks_total(from: &str, to: &str, reason: &str) -> u64 {
        crate::turn::metrics::llm_fallbacks_total(from, to, reason)
    }

    #[tokio::test]
    async fn the_first_event_of_every_stream_is_served() {
        let (r, _) = scripted_router(
            vec![
                ("anthropic", vec![Ok(vec![Ok(text("hi")), Ok(end())])]),
                ("openai", vec![]),
            ],
            &[("routed-model", "openai")],
            &[("fb-a", &["fb-b"])],
        );
        let with_chain = drain(r.complete(request("fb-a")).await.unwrap()).await;
        assert_eq!(with_chain[0], served("fb-a", "anthropic"));
        assert_eq!(with_chain.len(), 3);
        let routed = drain(r.complete(request("routed-model")).await.unwrap()).await;
        assert_eq!(
            routed,
            vec![served("routed-model", "openai"), format!("{:?}", end())]
        );
    }

    #[tokio::test]
    async fn a_503_429_529_500_timeout_and_transport_hop_to_the_next_model() {
        let cases = [
            status(503),
            status(429),
            status(529),
            status(500),
            typed(RequestFailure::Timeout, "timed out"),
            typed(RequestFailure::Transport, "reset"),
        ];
        for e in cases {
            let label = format!("{e}");
            let (r, calls) = scripted_router(
                vec![(
                    "anthropic",
                    vec![Err(e), Ok(vec![Ok(text("ok")), Ok(end())])],
                )],
                &[],
                &[("fb-a", &["fb-b"])],
            );
            let got = drain(r.complete(request("fb-a")).await.unwrap()).await;
            assert_eq!(got[0], served("fb-b", "anthropic"), "{label}");
            assert_eq!(models(&calls), ["fb-a", "fb-b"], "{label}");
        }
    }

    #[tokio::test]
    async fn a_400_401_403_404_422_do_not_hop() {
        for s in [400u16, 401, 403, 404, 422] {
            let before = fallbacks_total("fb-a", "fb-b", "http_4xx");
            let (r, calls) = scripted_router(
                vec![("anthropic", vec![Err(status(s))])],
                &[],
                &[("fb-a", &["fb-b"])],
            );
            let e = r.complete(request("fb-a")).await.err().unwrap();
            assert_eq!(e.to_string(), format!("status {s}"));
            assert_eq!(models(&calls), ["fb-a"], "the target is never called");
            assert_eq!(fallbacks_total("fb-a", "fb-b", "http_4xx"), before);
        }
    }

    #[tokio::test]
    async fn an_untyped_error_does_not_hop() {
        for e in [
            anyhow::anyhow!("x"),
            anyhow::anyhow!("could not mint a broker token"),
        ] {
            let text = e.to_string();
            let (r, calls) = scripted_router(
                vec![("anthropic", vec![Err(e)])],
                &[],
                &[("fb-a", &["fb-b"])],
            );
            let got = r.complete(request("fb-a")).await.err().unwrap();
            assert_eq!(got.to_string(), text);
            assert_eq!(models(&calls), ["fb-a"]);
        }
    }

    #[tokio::test]
    async fn a_first_item_error_hops_and_a_first_item_ok_commits() {
        let (r, calls) = scripted_router(
            vec![(
                "anthropic",
                vec![
                    Ok(vec![Err(status(503))]),
                    Ok(vec![Ok(text("hi")), Ok(end())]),
                ],
            )],
            &[],
            &[("fb-a", &["fb-b"])],
        );
        let got = drain(r.complete(request("fb-a")).await.unwrap()).await;
        assert_eq!(
            got,
            vec![
                served("fb-b", "anthropic"),
                format!("{:?}", text("hi")),
                format!("{:?}", end())
            ]
        );
        assert_eq!(models(&calls), ["fb-a", "fb-b"]);
        // The first item is Ok: committed, re-emitted right after `Served`, and the target is not called.
        let (r, calls) = scripted_router(
            vec![(
                "anthropic",
                vec![Ok(vec![Ok(text("one")), Ok(text("two")), Ok(end())])],
            )],
            &[],
            &[("fb-a", &["fb-b"])],
        );
        let got = drain(r.complete(request("fb-a")).await.unwrap()).await;
        assert_eq!(
            got[..2],
            [served("fb-a", "anthropic"), format!("{:?}", text("one"))]
        );
        assert_eq!(models(&calls), ["fb-a"]);
    }

    #[tokio::test]
    async fn an_error_after_the_first_event_is_returned_and_never_hops() {
        let (r, calls) = scripted_router(
            vec![(
                "anthropic",
                vec![Ok(vec![
                    Ok(text("hi")),
                    Err(typed(RequestFailure::Transport, "cut")),
                ])],
            )],
            &[],
            &[("fb-a", &["fb-b"])],
        );
        let got = drain(r.complete(request("fb-a")).await.unwrap()).await;
        assert_eq!(
            got,
            vec![
                served("fb-a", "anthropic"),
                format!("{:?}", text("hi")),
                "err:cut".to_string()
            ]
        );
        assert_eq!(models(&calls), ["fb-a"], "the target saw zero calls");
    }

    #[tokio::test]
    async fn an_empty_stream_is_a_transport_error_that_hops_and_is_not_recorded_ok() {
        // a provider name no other test uses: the request counters are process-global
        let (ok_before, tr_before) = (requests("ok", "ec-p"), requests("transport", "ec-p"));
        let before = fallbacks_total("empty-a", "empty-b", "transport");
        let (r, calls) = scripted_router(
            vec![("anthropic", vec![]), ("ec-p", vec![Ok(vec![])])],
            &[("empty-a", "ec-p"), ("empty-b", "ec-p")],
            &[("empty-a", &["empty-b"])],
        );
        let got = drain(r.complete(request("empty-a")).await.unwrap()).await;
        assert_eq!(got, vec![served("empty-b", "ec-p"), format!("{:?}", end())]);
        assert_eq!(models(&calls), ["empty-a", "empty-b"]);
        assert_eq!(
            fallbacks_total("empty-a", "empty-b", "transport") - before,
            1
        );
        assert_eq!(
            requests("ok", "ec-p") - ok_before,
            1.0,
            "only the answered hop is ok"
        );
        assert_eq!(
            requests("transport", "ec-p") - tr_before,
            1.0,
            "the empty stream is a transport failure"
        );
    }

    #[tokio::test]
    async fn an_empty_stream_with_no_target_left_is_the_error() {
        let (r, _) = scripted_router(vec![("anthropic", vec![Ok(vec![])])], &[], &[]);
        let e = r.complete(request("empty-solo")).await.err().unwrap();
        let t = e.downcast_ref::<LlmRequestError>().expect("typed");
        assert_eq!(t.failure, RequestFailure::Transport);
    }

    fn cool(r: RoutingProvider, secs: u64) -> RoutingProvider {
        r.with_cooldown(Duration::from_secs(secs))
    }

    #[tokio::test]
    async fn a_cooled_primary_is_skipped_and_counted_like_a_hop() {
        let before = fallbacks_total("cool-a", "cool-b", "http_5xx");
        let (r, calls) = scripted_router(
            vec![("anthropic", vec![Err(status(503))])],
            &[],
            &[("cool-a", &["cool-b"])],
        );
        let r = cool(r, 60);
        drain(r.complete(request("cool-a")).await.unwrap()).await;
        drain(r.complete(request("cool-a")).await.unwrap()).await;
        drain(r.complete(request("cool-a")).await.unwrap()).await;
        assert_eq!(
            models(&calls),
            ["cool-a", "cool-b", "cool-b", "cool-b"],
            "the primary is tried once, then skipped"
        );
        assert_eq!(fallbacks_total("cool-a", "cool-b", "http_5xx") - before, 3);
    }

    #[tokio::test]
    async fn the_cooldown_expires() {
        let (r, calls) = scripted_router(
            vec![("anthropic", vec![Err(status(503))])],
            &[],
            &[("cool-c", &["cool-d"])],
        );
        let r = r.with_cooldown(Duration::from_millis(60));
        drain(r.complete(request("cool-c")).await.unwrap()).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        let got = drain(r.complete(request("cool-c")).await.unwrap()).await;
        assert_eq!(got[0], served("cool-c", "anthropic"), "the primary is back");
        assert_eq!(models(&calls), ["cool-c", "cool-d", "cool-c"]);
    }

    #[tokio::test]
    async fn a_success_clears_a_long_cooldown() {
        // cl-a is cooled by its 503, then answers as the LAST target of another chain (never skipped there), which clears it
        let (r, calls) = scripted_router(
            vec![(
                "anthropic",
                vec![
                    Err(status(503)),
                    Ok(vec![Ok(end())]),
                    Err(status(503)),
                    Ok(vec![Ok(end())]),
                ],
            )],
            &[],
            &[("cl-a", &["cl-b"]), ("cl-c", &["cl-a"])],
        );
        let r = cool(r, 3600);
        drain(r.complete(request("cl-a")).await.unwrap()).await;
        drain(r.complete(request("cl-c")).await.unwrap()).await;
        drain(r.complete(request("cl-a")).await.unwrap()).await;
        assert_eq!(
            models(&calls),
            ["cl-a", "cl-b", "cl-c", "cl-a", "cl-a"],
            "the last call tries cl-a again instead of skipping it"
        );
    }

    #[tokio::test]
    async fn the_cooldown_never_skips_the_last_target_nor_a_model_without_a_chain() {
        let (r, calls) = scripted_router(
            vec![(
                "anthropic",
                vec![
                    Err(status(503)),
                    Err(status(503)),
                    Err(status(503)),
                    Err(status(503)),
                ],
            )],
            &[],
            &[("cool-e", &["cool-f"])],
        );
        let r = cool(r, 60);
        assert!(r.complete(request("cool-e")).await.is_err());
        // cool-e is cooled, the last target cool-f failed too but is never cooled or skipped
        assert!(r.complete(request("cool-e")).await.is_err());
        assert_eq!(models(&calls), ["cool-e", "cool-f", "cool-f"]);
        // a model with no chain: every call goes to the provider
        let (r, calls) = scripted_router(
            vec![("anthropic", vec![Err(status(503)), Err(status(503))])],
            &[],
            &[],
        );
        let r = cool(r, 60);
        assert!(r.complete(request("solo")).await.is_err());
        assert!(r.complete(request("solo")).await.is_err());
        assert_eq!(models(&calls), ["solo", "solo"]);
    }

    #[tokio::test]
    async fn a_zero_cooldown_and_a_final_error_never_cool() {
        let (r, calls) = scripted_router(
            vec![(
                "anthropic",
                vec![
                    Err(status(503)),
                    Err(status(503)),
                    Err(status(400)),
                    Ok(vec![Ok(end())]),
                ],
            )],
            &[],
            &[("cool-g", &["cool-h"]), ("cool-i", &["cool-j"])],
        );
        // cooldown 0: the primary is asked again on the next call
        let r = cool(r, 0);
        assert!(
            r.complete(request("cool-g")).await.is_err(),
            "both hops 503"
        );
        assert_eq!(models(&calls), ["cool-g", "cool-h"]);
        // a final 400 never cools, with the cooldown on
        let r = r.with_cooldown(Duration::from_secs(60));
        assert!(r.complete(request("cool-i")).await.is_err());
        drain(r.complete(request("cool-i")).await.unwrap()).await;
        assert_eq!(models(&calls), ["cool-g", "cool-h", "cool-i", "cool-i"]);
    }

    /// Answers `complete` only after `delay`.
    struct Slow(Duration);
    #[async_trait]
    impl LlmProvider for Slow {
        async fn complete(&self, _: CompletionRequest) -> anyhow::Result<CompletionStream> {
            tokio::time::sleep(self.0).await;
            Ok(Box::pin(futures::stream::iter([Ok(end())])))
        }
    }

    #[tokio::test]
    async fn the_head_timeout_hops_a_model_with_a_chain_and_spares_one_without() {
        let providers = BTreeMap::from([
            (
                "anthropic".to_string(),
                Arc::new(Hang) as Arc<dyn LlmProvider>,
            ),
            (
                "fast".to_string(),
                Arc::new(Slow(Duration::ZERO)) as Arc<dyn LlmProvider>,
            ),
            (
                "slow".to_string(),
                Arc::new(Slow(Duration::from_millis(150))) as Arc<dyn LlmProvider>,
            ),
        ]);
        let routes = HashMap::from([
            ("hang-a".to_string(), "anthropic".to_string()),
            ("hang-b".to_string(), "fast".to_string()),
            ("slow-solo".to_string(), "slow".to_string()),
            ("slow-last".to_string(), "slow".to_string()),
        ]);
        let before = fallbacks_total("hang-a", "hang-b", "timeout");
        let r = RoutingProvider::new("anthropic", providers, routes)
            .unwrap()
            .with_fallbacks(HashMap::from([
                ("hang-a".to_string(), vec!["hang-b".to_string()]),
                ("slow-first".to_string(), vec!["slow-last".to_string()]),
            ]))
            .with_head_timeout(Duration::from_millis(50));
        let got = drain(r.complete(request("hang-a")).await.unwrap()).await;
        assert_eq!(got[0], served("hang-b", "fast"));
        assert_eq!(fallbacks_total("hang-a", "hang-b", "timeout") - before, 1);
        // no chain: the 150 ms answer is not cut by the 50 ms head timeout
        assert!(r.complete(request("slow-solo")).await.is_ok());
        // the last target of a chain is not cut either
        let r2 = r.with_fallbacks(HashMap::from([(
            "hang-a".to_string(),
            vec!["slow-last".to_string()],
        )]));
        let got = drain(r2.complete(request("hang-a")).await.unwrap()).await;
        assert_eq!(got[0], served("slow-last", "slow"));
    }

    #[tokio::test]
    async fn the_chain_is_walked_in_order_and_ends_with_the_last_error() {
        let before = [("a", "b"), ("b", "c"), ("c", "d")].map(|(f, t)| {
            fallbacks_total(&format!("chain-{f}"), &format!("chain-{t}"), "http_5xx")
        });
        let fail = |t: &str| Err(typed(RequestFailure::Status(503), t));
        let (r, calls) = scripted_router(
            vec![(
                "anthropic",
                vec![fail("e-a"), fail("e-b"), fail("e-c"), fail("e-d")],
            )],
            &[],
            &[("chain-a", &["chain-b", "chain-c", "chain-d"])],
        );
        let e = r.complete(request("chain-a")).await.err().unwrap();
        assert_eq!(e.to_string(), "e-d", "the last hop's error");
        assert_eq!(models(&calls), ["chain-a", "chain-b", "chain-c", "chain-d"]);
        let after = [("a", "b"), ("b", "c"), ("c", "d")].map(|(f, t)| {
            fallbacks_total(&format!("chain-{f}"), &format!("chain-{t}"), "http_5xx")
        });
        assert_eq!(
            after
                .iter()
                .zip(before)
                .map(|(a, b)| a - b)
                .collect::<Vec<_>>(),
            [1, 1, 1]
        );
    }

    #[tokio::test]
    async fn a_target_own_chain_is_ignored() {
        let (r, calls) = scripted_router(
            vec![("anthropic", vec![Err(status(503)), Err(status(503))])],
            &[],
            &[("fb-a", &["fb-b"]), ("fb-b", &["fb-c"])],
        );
        assert!(r.complete(request("fb-a")).await.is_err());
        assert_eq!(models(&calls), ["fb-a", "fb-b"], "fb-c is never called");
    }

    #[tokio::test]
    async fn a_hop_strips_thinking_and_the_budget_and_nothing_else() {
        let msg = |role, content: serde_json::Value| Message { role, content };
        let tool_use =
            serde_json::json!({"type": "tool_use", "id": "t1", "name": "n", "input": {}});
        let history = vec![
            msg(Role::User, serde_json::json!("hello")),
            msg(
                Role::Assistant,
                serde_json::json!([
                    {"type": "thinking", "thinking": "hm", "signature": "s"},
                    {"type": "redacted_thinking", "data": "d"},
                    {"type": "text", "text": "ok"},
                    tool_use,
                ]),
            ),
            msg(
                Role::User,
                serde_json::json!([{"type": "tool_result", "tool_use_id": "t1", "content": "r"}]),
            ),
            msg(
                Role::Assistant,
                serde_json::json!([{"type": "thinking", "thinking": "only", "signature": "s"}]),
            ),
            msg(
                Role::User,
                serde_json::json!([{"type": "kubeclaw_image", "mime": "image/png", "data": "AA=="}]),
            ),
        ];
        let mut req = request("fb-a");
        req.messages = history.clone();
        req.thinking_budget = Some(2048);
        req.system = Some("sys".into());
        req.max_tokens = 99;
        let (r, calls) = scripted_router(
            vec![("anthropic", vec![Err(status(503))])],
            &[],
            &[("fb-a", &["fb-b"])],
        );
        let _ = r.complete(req).await.unwrap();
        let calls = calls.lock().unwrap();
        assert_eq!(
            (calls[0].model.as_str(), calls[0].thinking_budget),
            ("fb-a", Some(2048))
        );
        assert_eq!(calls[0].messages, history, "the primary keeps everything");
        assert_eq!(
            (calls[1].model.as_str(), calls[1].thinking_budget),
            ("fb-b", None)
        );
        let expected = vec![
            history[0].clone(),
            msg(
                Role::Assistant,
                serde_json::json!([{"type": "text", "text": "ok"}, {"type": "tool_use", "id": "t1", "name": "n", "input": {}}]),
            ),
            history[2].clone(),
            history[4].clone(),
        ];
        assert_eq!(calls[1].messages, expected);
    }

    #[tokio::test]
    async fn a_hop_to_another_provider_uses_that_provider() {
        let (r, calls) = scripted_router(
            vec![("anthropic", vec![Err(status(503))]), ("openai", vec![])],
            &[("fb-b", "openai")],
            &[("fb-a", &["fb-b"])],
        );
        let got = drain(r.complete(request("fb-a")).await.unwrap()).await;
        assert_eq!(got[0], served("fb-b", "openai"));
        let providers: Vec<_> = calls.lock().unwrap().iter().map(|c| c.provider).collect();
        assert_eq!(providers, ["anthropic", "openai"]);
    }

    #[tokio::test]
    async fn the_hop_is_metered_per_provider() {
        let (e5, ok) = (requests("http_5xx", "mp1"), requests("ok", "mp2"));
        let fb = fallbacks_total("metered-a", "metered-b", "http_5xx");
        let (r, _) = scripted_router(
            vec![
                ("anthropic", vec![]),
                ("mp1", vec![Err(status(503))]),
                ("mp2", vec![]),
            ],
            &[("metered-a", "mp1"), ("metered-b", "mp2")],
            &[("metered-a", &["metered-b"])],
        );
        drain(r.complete(request("metered-a")).await.unwrap()).await;
        assert_eq!(requests("http_5xx", "mp1") - e5, 1.0);
        assert_eq!(requests("ok", "mp2") - ok, 1.0);
        assert_eq!(
            fallbacks_total("metered-a", "metered-b", "http_5xx") - fb,
            1
        );
    }

    #[tokio::test]
    async fn a_dropped_pending_complete_records_cancelled_once() {
        let before = requests("cancelled", "mp-hang");
        let providers = BTreeMap::from([
            (
                "anthropic".to_string(),
                Arc::new(Hang) as Arc<dyn LlmProvider>,
            ),
            (
                "mp-hang".to_string(),
                Arc::new(Hang) as Arc<dyn LlmProvider>,
            ),
        ]);
        let routes = HashMap::from([("hang-model".to_string(), "mp-hang".to_string())]);
        let r = RoutingProvider::new("anthropic", providers, routes).unwrap();
        let waited = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            r.complete(request("hang-model")),
        )
        .await;
        assert!(waited.is_err(), "still pending");
        assert_eq!(requests("cancelled", "mp-hang") - before, 1.0);
    }

    #[tokio::test]
    async fn no_fallbacks_configured_costs_one_hop_and_clones_nothing_observable() {
        let (r, calls) = scripted_router(vec![("anthropic", vec![])], &[], &[]);
        let mut req = request("fb-a");
        req.thinking_budget = Some(7);
        let got = drain(r.complete(req).await.unwrap()).await;
        assert_eq!(got[0], served("fb-a", "anthropic"));
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].thinking_budget,
            Some(7),
            "the request goes through unchanged"
        );
    }

    #[tokio::test]
    async fn retried_attempts_and_the_final_one_are_counted_once_each() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/anthropic/v1/messages"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(3)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/anthropic/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(MESSAGES_OK, "text/event-stream"))
            .mount(&server)
            .await;
        let routing = LlmRouting::parse(
            Some(std::ffi::OsStr::new("mp-count=anthropic:anthropic")),
            Some(std::ffi::OsStr::new("count-model=mp-count")),
        )
        .unwrap();
        let router =
            build_routing_provider(&routing, &server.uri(), &KeyRing::generate("k1")).unwrap();
        let (e5, ok) = (requests("http_5xx", "mp-count"), requests("ok", "mp-count"));
        let s = crate::llm::complete_metered(router.as_ref(), request("count-model"))
            .await
            .unwrap();
        drain(s).await;
        assert_eq!(
            requests("http_5xx", "mp-count") - e5,
            3.0,
            "the retried attempts are the provider's"
        );
        assert_eq!(
            requests("ok", "mp-count") - ok,
            1.0,
            "the final outcome is the router's, and complete_metered adds nothing"
        );
    }
}
