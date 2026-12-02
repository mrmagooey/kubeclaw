//! The `minimal_capability` example, booted in process: the fail-closed per-request verifier choice and the typed hook.
#![cfg(all(feature = "fetch", feature = "mint"))]

#[path = "../examples/minimal_capability.rs"]
#[allow(dead_code)]
mod example;

use std::sync::Arc;
use std::time::Duration;

use kubeclaw_capability_sdk::{KeyClient, KeyRing};
use kubeclaw_proto::{validate, SchemaKind};
use serde_json::{json, Value};

const AUD: &str = "minimal";

struct Harness {
    url: String,
    ring: KeyRing,
    http: reqwest::Client,
}

async fn boot() -> Harness {
    let ring = KeyRing::generate("k1");
    let keys = Arc::new(KeyClient::from_ring(ring.verifying_only(), "http://unused"));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let app = example::router(keys, AUD);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Harness {
        url,
        ring,
        http: reqwest::Client::new(),
    }
}

impl Harness {
    fn probe(&self) -> String {
        self.ring
            .mint_probe_identity(AUD, Duration::from_secs(60))
            .unwrap()
    }
    fn plain(&self) -> String {
        self.ring
            .mint_identity("alice", "ci", "cr", AUD, Duration::from_secs(60))
            .unwrap()
    }
    async fn post(&self, token: &str, body: Value) -> (u16, String) {
        let r = self
            .http
            .post(&self.url)
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    }
    async fn call(&self, token: &str, name: &str, arguments: Value) -> (u16, Value) {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}});
        let (status, text) = self.post(token, body).await;
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }
}

#[tokio::test]
async fn a_probe_token_is_accepted_at_initialize_and_refused_at_tools_call() {
    let h = boot().await;
    let probe = h.probe();
    let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}});
    assert_eq!(h.post(&probe, init).await.0, 200);
    let list = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"});
    assert_eq!(h.post(&probe, list).await.0, 200);
    for name in ["greet", "kubeclaw/on_turn_pre", "kubeclaw.on_turn_pre"] {
        assert_eq!(h.call(&probe, name, json!({})).await.0, 401, "{name}");
    }
    // A call with no usable name, and an unknown method, are strict as well.
    let nameless =
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": 5}});
    assert_eq!(h.post(&probe, nameless).await.0, 401);
    let ping = json!({"jsonrpc": "2.0", "id": 4, "method": "ping"});
    assert_eq!(h.post(&probe, ping).await.0, 401);
}

#[tokio::test]
async fn a_no_purpose_token_calls_the_tool() {
    let h = boot().await;
    let (status, v) = h.call(&h.plain(), "greet", json!({})).await;
    assert_eq!(status, 200);
    assert_eq!(v["result"]["content"][0]["text"], "hello alice");
}

#[tokio::test]
async fn the_typed_hook_answers_and_its_result_is_schema_valid() {
    let h = boot().await;
    let token = h.plain();
    for name in ["kubeclaw/on_turn_pre", "kubeclaw.on_turn_pre"] {
        let args = json!({"turn_kind": "inbound", "first_turn": true, "text": "hi"});
        let (status, v) = h.call(&token, name, args).await;
        assert_eq!(status, 200, "{name}");
        let result = &v["result"];
        validate(SchemaKind::HookResult, result).unwrap();
        assert_eq!(result["isError"], false);
        assert_eq!(result["content"][0]["type"], "text");
    }
    let args = json!({"turn_kind": "inbound", "first_turn": false, "text": "a forbidden word"});
    let (_, v) = h.call(&token, "kubeclaw/on_turn_pre", args).await;
    validate(SchemaKind::HookResult, &v["result"]).unwrap();
    assert_eq!(v["result"]["_meta"]["kubeclaw/verdict"], "deny");
    // A malformed argument object is an error result, not a transport failure.
    let (status, v) = h
        .call(&token, "kubeclaw/on_turn_pre", json!({"first_turn": 5}))
        .await;
    assert_eq!(status, 200);
    assert_eq!(v["result"]["isError"], true);
}

#[tokio::test]
async fn a_batch_body_is_refused_for_a_probe_token() {
    let h = boot().await;
    let batch = json!([
        {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "greet"}}
    ]);
    assert_eq!(h.post(&h.probe(), batch.clone()).await.0, 401);
    // A no-purpose token passes the verifier, but a batch is never dispatched.
    let (status, text) = h.post(&h.plain(), batch).await;
    assert_eq!(status, 200);
    assert!(text.contains("unknown method"), "{text}");
}

#[tokio::test]
async fn a_malformed_body_is_verified_strictly_before_it_is_refused() {
    let h = boot().await;
    let send = |token: Option<String>| {
        let mut r = h.http.post(&h.url).body("{not json");
        if let Some(t) = token {
            r = r.bearer_auth(t);
        }
        async move { r.send().await.unwrap().status().as_u16() }
    };
    assert_eq!(send(None).await, 401);
    assert_eq!(send(Some("not-a-token".into())).await, 401);
    assert_eq!(send(Some(h.probe())).await, 401);
    assert_eq!(send(Some(h.plain())).await, 400);
}
