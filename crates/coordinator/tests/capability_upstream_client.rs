//! `HttpMcpClient` against a stub broker (docs/specs/2026-11-09-v2-capability-upstream.md sections 5 and 7): the broker hop, the
//! suppression of everything KubeClaw-minted, SSE answers, the session lifecycle and a broker refusal.

mod common;

use common::upstream_stub::{self, Seen};
use kubeclaw_broker::KeyRing;
use kubeclaw_coordinator::capability::{classify, CallContext, ErrorClass, McpTarget, UserCredentialToken};
use kubeclaw_coordinator::{CapabilityClient, HttpMcpClient};
use kubeclaw_store::registry::Upstream;
use serde_json::json;
use std::time::Duration;

const ENDPOINT: &str = "https://mcp.example.com/v1/mcp?k=1";

fn up(c: &str) -> Upstream {
    Upstream { credential: c.to_string() }
}

fn client(base: &str, ring: &KeyRing) -> HttpMcpClient {
    HttpMcpClient::new(Duration::from_secs(5)).with_broker(base.to_string(), ring.clone())
}

fn assert_clean_broker_request(s: &Seen, ring: &KeyRing, entry: &str) {
    assert_eq!(s.path, "/mcp-static/v1/mcp", "{s:?}");
    assert_eq!(s.query.as_deref(), Some("k=1"), "{s:?}");
    assert!(s.header("authorization").is_none(), "no identity bearer: {s:?}");
    assert_eq!(s.kubeclaw_headers(), vec!["x-kubeclaw-token".to_string()], "only the broker's own token header: {s:?}");
    let claims = ring.verify(s.header("x-kubeclaw-token").unwrap()).expect("a verifying broker token");
    assert_eq!((claims.workload.as_str(), claims.creds), ("coordinator", vec![entry.to_string()]));
}

async fn deletes(stub: &upstream_stub::Stub) -> Vec<Seen> {
    // The session DELETE is sent from a spawned task.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let d: Vec<Seen> = stub.seen().into_iter().filter(|s| s.method == "DELETE").collect();
            if !d.is_empty() {
                return d;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("no session DELETE reached the stub")
}

#[tokio::test]
async fn listing_through_the_broker_sends_only_a_broker_token_and_ends_the_session() {
    let (base, stub) = upstream_stub::spawn().await;
    let ring = KeyRing::generate("k1");
    let c = client(&base, &ring);
    let target = c.target_for(ENDPOINT, Some(&up("mcp-static"))).unwrap();
    assert_eq!(target, McpTarget::Broker { url: format!("{base}/mcp-static/v1/mcp?k=1"), entry: "mcp-static".into() });
    let tools = c.list_tools_at(&target, "").await.unwrap();
    assert_eq!(tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), vec!["search"]);
    let seen = stub.seen();
    let rpc: Vec<_> = seen.iter().filter(|s| s.method == "POST").map(|s| s.rpc_method.clone().unwrap()).collect();
    assert_eq!(rpc, vec!["initialize", "notifications/initialized", "tools/list"]);
    for s in &seen {
        assert_clean_broker_request(s, &ring, "mcp-static");
    }
    // Mcp-Session-Id round-trips on the follow-up requests and on the DELETE.
    for s in seen.iter().filter(|s| s.rpc_method.as_deref() != Some("initialize")) {
        assert_eq!(s.header("mcp-session-id"), Some("sess-1"), "{s:?}");
    }
    let d = deletes(&stub).await;
    assert_eq!(d[0].header("mcp-session-id"), Some("sess-1"));
    assert_clean_broker_request(&d[0], &ring, "mcp-static");
    // Every request (including the DELETE) carried a broker token. Identical tokens within one second are legitimate (no jti).
    assert!(stub.seen().len() >= 4, "positive control: initialize, notification, tools/list and the DELETE were all seen");
    assert!(stub.seen().iter().all(|s| !s.header("x-kubeclaw-token").unwrap().is_empty()));
}

#[tokio::test]
async fn a_call_through_the_broker_decodes_sse_and_suppresses_kubeclaw_meta_headers_and_result_keys() {
    let (base, stub) = upstream_stub::spawn().await;
    stub.set_result_meta(json!({"kubeclaw/task": {"external_id": "x", "deadline_seconds": 60, "description": "d"}, "kubeclaw/truncated": {"omitted_bytes": 5}, "vendor/x": 1}));
    let ring = KeyRing::generate("k1");
    let c = client(&base, &ring);
    let target = c.target_for(ENDPOINT, Some(&up("mcp-static"))).unwrap();
    let ctx = CallContext {
        turn_id: Some("t1".into()),
        tool_use_id: Some("toolu_1".into()),
        max_response_bytes: Some(1000),
        agent_run_id: None,
        user_services: [("svc".to_string(), "http://b/s/1".to_string())].into(),
        ..Default::default()
    };
    let user = UserCredentialToken::new("utok".into());
    let out = c.call_tool_at(&target, "", "search", json!({"q": "x"}), Some("deleg"), Some(&user), &ctx).await.unwrap();
    assert_eq!(out.result.content, json!([{"type": "text", "text": "found it"}]), "the SSE answer decoded");
    assert!(!out.result.is_error);
    assert_eq!(out.meta, Some(json!({"vendor/x": 1})), "kubeclaw/* result keys are ignored, others kept");
    let seen = stub.seen();
    let call = seen.iter().find(|s| s.rpc_method.as_deref() == Some("tools/call")).unwrap();
    assert_eq!(call.body["params"]["name"], "search");
    assert_eq!(call.body["params"]["arguments"], json!({"q": "x"}));
    assert_eq!(
        call.body["params"]["_meta"],
        json!({"progressToken": call.body["id"]}),
        "no kubeclaw/* request _meta, only the progress token: {call:?}"
    );
    for s in &seen {
        assert_clean_broker_request(s, &ring, "mcp-static");
        assert!(s.header("x-kubeclaw-delegation").is_none() && s.header("x-kubeclaw-user-credentials").is_none(), "{s:?}");
    }
    let d = deletes(&stub).await;
    assert_eq!(d[0].header("mcp-session-id"), Some("sess-1"));
}

#[tokio::test]
async fn a_direct_call_is_unchanged_bearer_delegation_header_and_whole_meta() {
    let (base, stub) = upstream_stub::spawn().await;
    stub.set_result_meta(json!({"kubeclaw/truncated": {"omitted_bytes": 5}, "vendor/x": 1}));
    let c = HttpMcpClient::new(Duration::from_secs(5)); // no broker at all: Direct needs none
    let url = format!("{base}/direct/mcp");
    let target = c.target_for(&url, None).unwrap();
    assert_eq!(target, McpTarget::Direct { endpoint: url.clone() });
    let ctx = CallContext { turn_id: Some("t1".into()), ..Default::default() };
    let out = c.call_tool_at(&target, "idtok", "search", json!({}), Some("deleg"), None, &ctx).await.unwrap();
    assert_eq!(out.meta, Some(json!({"kubeclaw/truncated": {"omitted_bytes": 5}, "vendor/x": 1})), "Direct keeps the whole result _meta");
    let seen = stub.seen();
    let call = seen.iter().find(|s| s.rpc_method.as_deref() == Some("tools/call")).unwrap();
    assert_eq!(call.path, "/direct/mcp");
    assert_eq!(call.header("authorization"), Some("Bearer idtok"));
    assert_eq!(call.header("x-kubeclaw-delegation"), Some("deleg"));
    assert!(call.header("x-kubeclaw-token").is_none());
    assert_eq!(call.body["params"]["_meta"], json!({"kubeclaw/turn_id": "t1", "progressToken": call.body["id"]}));
}

#[tokio::test]
async fn a_broker_refusal_is_a_typed_4xx_that_names_the_entry_and_never_the_token() {
    let (base, stub) = upstream_stub::spawn().await;
    stub.refuse_with(403);
    let ring = KeyRing::generate("k1");
    let c = client(&base, &ring);
    let target = c.target_for(ENDPOINT, Some(&up("mcp-gone"))).unwrap();
    let err = c.list_tools_at(&target, "").await.expect_err("a refused broker route");
    assert_eq!(classify(&err), Some((ErrorClass::Http4xx, Some(403))));
    let msg = format!("{err:#}");
    assert!(msg.contains("mcp-gone"), "the message names the entry: {msg}");
    let token = stub.seen()[0].header("x-kubeclaw-token").unwrap().to_string();
    assert!(!msg.contains(&token), "the message never carries the minted token: {msg}");
    let out = c.call_tool_at(&target, "", "search", json!({}), None, None, &CallContext::default()).await;
    assert!(out.is_err());
}

#[tokio::test]
async fn an_unresolvable_upstream_is_an_error_before_any_network_call() {
    let (base, stub) = upstream_stub::spawn().await;
    let ring = KeyRing::generate("k1");
    // No broker configured on the client.
    let bare = HttpMcpClient::new(Duration::from_secs(5));
    let err = bare.target_for(ENDPOINT, Some(&up("mcp-static"))).unwrap_err();
    assert!(err.to_string().contains("no broker"), "{err}");
    // A hand-built broker target on a client with no broker is refused before any I/O.
    let forged = McpTarget::Broker { url: format!("{base}/mcp-static/mcp"), entry: "mcp-static".into() };
    assert!(bare.list_tools_at(&forged, "").await.is_err());
    // A damaged (empty) or hostile credential never resolves.
    let c = client(&base, &ring);
    for bad in ["", "a/b", "a?b", "a b"] {
        assert!(c.target_for(ENDPOINT, Some(&up(bad))).is_err(), "{bad:?}");
    }
    assert!(stub.seen().is_empty(), "nothing was dialled: {:?}", stub.seen());
}
