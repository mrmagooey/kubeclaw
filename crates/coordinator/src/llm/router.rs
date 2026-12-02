//! `RoutingProvider`: one `LlmProvider` over several named providers (docs/specs/2026-12-02-v2-multi-llm.md L9).
//!
//! A request goes to the provider its model is routed to (`KUBECLAW_MODEL_ROUTES`), else to the default provider (`anthropic`).
//! Capability questions without a model answer from the default provider; the `_for` variants answer from the routed one. No fallback
//! (a later cycle).

use super::routing_config::{LlmRouting, ProviderKind, ProviderSpec, DEFAULT_PROVIDER};
use super::{
    AnthropicProvider, CompletionRequest, CompletionStream, LlmProvider, OpenAiChatProvider,
    TokensField,
};
use async_trait::async_trait;
use kubeclaw_broker::KeyRing;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

pub struct RoutingProvider {
    default: String,
    providers: BTreeMap<String, Arc<dyn LlmProvider>>,
    routes: HashMap<String, String>,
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
        })
    }

    /// The route of `model`, else the default provider.
    fn provider_for(&self, model: &str) -> &dyn LlmProvider {
        let name = self.routes.get(model).unwrap_or(&self.default);
        self.providers[name].as_ref()
    }

    fn default_provider(&self) -> &dyn LlmProvider {
        self.providers[&self.default].as_ref()
    }
}

#[async_trait]
impl LlmProvider for RoutingProvider {
    async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        self.provider_for(&req.model).complete(req).await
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

fn build_one(spec: &ProviderSpec, bare: &str, keyring: &KeyRing) -> Arc<dyn LlmProvider> {
    match spec.kind {
        ProviderKind::Anthropic => {
            let p = AnthropicProvider::for_entry(bare.to_string(), &spec.entry, &spec.path);
            let p = if spec.noimages { p.without_images() } else { p };
            Arc::new(p.with_keyring(keyring.clone()))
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
    Ok(Arc::new(RoutingProvider::new(
        DEFAULT_PROVIDER,
        providers,
        routes,
    )?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use std::sync::Mutex;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Records the models it was asked for; capabilities are fixed per instance.
    struct Stub {
        name: &'static str,
        images: bool,
        docs: bool,
        seen: Arc<Mutex<Vec<(String, String)>>>,
    }

    #[async_trait]
    impl LlmProvider for Stub {
        async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
            self.seen
                .lock()
                .unwrap()
                .push((self.name.to_string(), req.model));
            Ok(Box::pin(futures::stream::empty()))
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

    fn stub_router(default: &str) -> (RoutingProvider, Arc<Mutex<Vec<(String, String)>>>) {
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
}
