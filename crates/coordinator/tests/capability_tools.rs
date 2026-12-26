//! Capability tools joining the visible tool list (M2b Task 4): a
//! capability's tools appear qualified `<capability>__<tool>`, are gated by
//! a per-capability grant (`capability:<name>`, never a per-tool one), fail
//! open when the capability is unreachable, and a qualified-name collision
//! between two capabilities drops the tool from BOTH rather than shadowing
//! one silently. The final test is the security assertion: the identity
//! token a capability receives is bound to the pinned `TurnContext`, not to
//! anything the model could supply, and is scoped to that ONE capability.

mod common;

use common::{grant_both as grant, seed_capability, tool};
use kubeclaw_broker::KeyRing;
use kubeclaw_coordinator::ids::TurnId;
use kubeclaw_coordinator::jobs::FakeJobRunner;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::turn::tools::visible_tool_list;
use kubeclaw_coordinator::turn::{run_turn, OutboundSink, TurnContext, TurnDeps};
use kubeclaw_coordinator::{CallResult, CapabilityClient, FakeCapability, McpTool, RouteOutcome};
use common::grant_role;
use kubeclaw_policy::{AuthzRequest, Decision, PermissionSet, PolicyEngine, SqlPolicyEngine};
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::PrincipalId;
use sqlx::PgPool;
use std::collections::HashMap;
use std::time::Duration;
use uuid::Uuid;

const TTL: Duration = Duration::from_secs(60);

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

async fn insert_user(pool: &PgPool, username: &str) -> PrincipalId {
    let id = Uuid::new_v4();
    sqlx::query(
        r#"INSERT INTO "user" (id, username, email, status) VALUES ($1, $2, $3, 'active')"#,
    )
    .bind(id)
    .bind(username)
    .bind(format!("{username}@example.com"))
    .execute(pool)
    .await
    .expect("insert user");
    PrincipalId(id)
}

async fn insert_channel(pool: &PgPool, id: &str) {
    let ty = format!("{id}-type");
    sqlx::query(
        // D4 (docs/specs/2026-09-29-v2-unverified-ceiling.md, spec delta
        // 2): this file's test channels never tested verification/ceiling
        // -- restriction behavior. Registered as 'oidc_jwt' (verified) so
        // the new unverified-channel cap in `SqlPolicyEngine::authorize()`
        // does not apply here, keeping every existing assertion in this
        // file testing exactly what it always did.
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ($1, $2, 'brokered', 'oidc_jwt', '{}'::jsonb)",
    )
    .bind(&ty)
    .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
    .execute(pool)
    .await
    .expect("insert channel_manifest");
    sqlx::query(
        "INSERT INTO channel_instance (id, type, config, credential_ref) \
         VALUES ($1, $2, '{}'::jsonb, NULL)",
    )
    .bind(id)
    .bind(&ty)
    .execute(pool)
    .await
    .expect("insert channel_instance");
}

async fn seed_tool_manifest(pool: &PgPool, name: &str) {
    sqlx::query(
        "INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace) \
         VALUES ($1, $2, $3, '{}'::jsonb, '{}', '{}'::jsonb, 30, false)",
    )
    .bind(name)
    .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
    .bind(format!("test tool {name}"))
    .execute(pool)
    .await
    .expect("insert tool_manifest");
}

fn test_ctx(
    conversation: kubeclaw_coordinator::ids::ConversationId,
    principal: PrincipalId,
    channel_instance: &str,
) -> TurnContext {
    TurnContext {
        started_via: None,
        kind: kubeclaw_coordinator::turn::TurnKind::Inbound,
        native_identity: None,
        native_message_id: None,
        origin: Default::default(),
        conversation,
        principal,
        channel_instance: channel_instance.to_string(),
        conversation_ref: "thread-1".to_string(),
        turn_id: TurnId("t-1".to_string()),
    }
}

#[tokio::test]
async fn capability_tools_appear_qualified_and_hooks_are_hidden() {
    let (pool, _c) = test_pool().await;
    let principal = insert_user(&pool, "alice").await;
    insert_channel(&pool, "chan-a").await;
    seed_capability(
        &pool,
        "rag",
        "http://rag.test/mcp",
        &["kubeclaw/on_turn_pre"],
    )
    .await;
    grant(&pool, &principal, "chan-a", "capability:rag").await;

    let conv = load_or_create_conversation(&pool, "chan-a", "thread-1")
        .await
        .unwrap();
    let ctx = test_ctx(conv, principal, "chan-a");
    let policy = SqlPolicyEngine::new(pool.clone());
    let keyring = KeyRing::generate("test");

    let fake = FakeCapability::new(
        vec![
            tool("search"),
            McpTool {
                name: "kubeclaw/on_turn_pre".to_string(),
                description: "hook".to_string(),
                input_schema: serde_json::json!({"type": "object"}), title: None, output_schema: None, annotations: None,
            },
        ],
        HashMap::new(),
    );

    let visible = visible_tool_list(
        &pool,
        &policy,
        &ctx,
        &[],
        &fake,
        Some(&keyring),
        TTL,
        &kubeclaw_coordinator::capability::health::CapabilityHealth::disabled(),
    )
    .await
    .unwrap();
    let names: Vec<&str> = visible.iter().map(|v| v.name.as_str()).collect();

    assert!(
        names.contains(&"rag__search"),
        "capability tools are qualified: {names:?}"
    );
    assert!(
        // `contains`, NOT `starts_with`. A hook that slipped past the filter
        // is QUALIFIED like any other capability tool, so it arrives as
        // `rag__kubeclaw/on_turn_pre` -- which does not start with
        // `kubeclaw/`. Asserting on the prefix therefore passed happily with
        // the filter removed, proven by mutation: the model would have been
        // offered the hook under its qualified name and could have invoked
        // it directly, with nothing to notice.
        !names.iter().any(|n| n.contains("kubeclaw/")),
        "hooks must be hidden from the model: {names:?}"
    );
}

/// #130: a `kubeclaw.`-prefixed tool (a hook alias or any other name under the prefix) never reaches the model.
#[tokio::test]
async fn dotted_hook_names_are_hidden_from_the_model() {
    let (pool, _c) = test_pool().await;
    let principal = insert_user(&pool, "alice").await;
    insert_channel(&pool, "chan-a").await;
    seed_capability(
        &pool,
        "rag",
        "http://rag.test/mcp",
        &["kubeclaw.on_turn_pre"],
    )
    .await;
    grant(&pool, &principal, "chan-a", "capability:rag").await;
    let conv = load_or_create_conversation(&pool, "chan-a", "thread-1")
        .await
        .unwrap();
    let ctx = test_ctx(conv, principal, "chan-a");
    let policy = SqlPolicyEngine::new(pool.clone());
    let keyring = KeyRing::generate("test");
    let hook = |n: &str| McpTool {
        name: n.to_string(),
        description: "hook".to_string(),
        input_schema: serde_json::json!({"type": "object"}), title: None, output_schema: None, annotations: None,
    };
    let fake = FakeCapability::new(
        vec![
            tool("search"),
            hook("kubeclaw.on_turn_pre"),
            hook("kubeclaw.on_attachment"),
            hook("kubeclaw.not_a_hook"),
        ],
        HashMap::new(),
    );
    let visible = visible_tool_list(
        &pool,
        &policy,
        &ctx,
        &[],
        &fake,
        Some(&keyring),
        TTL,
        &kubeclaw_coordinator::capability::health::CapabilityHealth::disabled(),
    )
    .await
    .unwrap();
    let names: Vec<&str> = visible.iter().map(|v| v.name.as_str()).collect();
    assert!(names.contains(&"rag__search"), "control: {names:?}");
    assert!(
        !names.iter().any(|n| n.contains("kubeclaw")),
        "dotted hooks must be hidden from the model: {names:?}"
    );
}

#[tokio::test]
async fn invalid_and_duplicate_qualified_tool_names_are_skipped_and_siblings_stay() {
    let (pool, _c) = test_pool().await;
    let principal = insert_user(&pool, "alice").await;
    insert_channel(&pool, "chan-a").await;
    seed_capability(&pool, "rag", "http://rag.test/mcp", &[]).await;
    grant(&pool, &principal, "chan-a", "capability:rag").await;
    let conv = load_or_create_conversation(&pool, "chan-a", "thread-1")
        .await
        .unwrap();
    let ctx = test_ctx(conv, principal, "chan-a");
    let policy = SqlPolicyEngine::new(pool.clone());
    let keyring = KeyRing::generate("test");

    // "rag__" is 5 chars: a 59-char tool name qualifies to exactly 64 (valid), 60 to 65 (invalid).
    let fits = "a".repeat(59);
    let too_long = "b".repeat(60);
    let fake = FakeCapability::new(
        vec![
            tool("search"),
            tool("dotted.name"),
            tool("has space"),
            tool(&too_long),
            tool(&fits),
            tool("search"),
        ],
        HashMap::new(),
    );
    let visible = visible_tool_list(
        &pool,
        &policy,
        &ctx,
        &[],
        &fake,
        Some(&keyring),
        TTL,
        &kubeclaw_coordinator::capability::health::CapabilityHealth::disabled(),
    )
    .await
    .unwrap();
    let mut names: Vec<String> = visible.iter().map(|v| v.name.clone()).collect();
    names.sort();
    let mut want = vec!["rag__search".to_string(), format!("rag__{fits}")];
    want.sort();
    // The valid siblings (incl. the 64-char boundary name) stay; the duplicate "search" is offered once, not dropped.
    assert_eq!(names, want);
}

#[tokio::test]
async fn an_unauthorized_capability_contributes_no_tools() {
    let (pool, _c) = test_pool().await;
    let principal = insert_user(&pool, "bob").await;
    insert_channel(&pool, "chan-b").await;
    seed_capability(&pool, "rag", "http://rag.test/mcp", &[]).await;
    // Deliberately no `capability:rag` grant yet.

    let conv = load_or_create_conversation(&pool, "chan-b", "thread-1")
        .await
        .unwrap();
    let ctx = test_ctx(conv, principal, "chan-b");
    let policy = SqlPolicyEngine::new(pool.clone());
    let keyring = KeyRing::generate("test");
    let fake = FakeCapability::new(vec![tool("search")], HashMap::new());

    let visible = visible_tool_list(
        &pool,
        &policy,
        &ctx,
        &[],
        &fake,
        Some(&keyring),
        TTL,
        &kubeclaw_coordinator::capability::health::CapabilityHealth::disabled(),
    )
    .await
    .unwrap();
    assert!(
        !visible.iter().any(|v| v.name.starts_with("rag__")),
        "an unauthorized capability must be invisible"
    );

    // Positive control: grant it and the tool appears, so the assertion
    // above cannot pass merely because listing itself is broken.
    grant(&pool, &principal, "chan-b", "capability:rag").await;
    let visible2 = visible_tool_list(
        &pool,
        &policy,
        &ctx,
        &[],
        &fake,
        Some(&keyring),
        TTL,
        &kubeclaw_coordinator::capability::health::CapabilityHealth::disabled(),
    )
    .await
    .unwrap();
    assert!(visible2.iter().any(|v| v.name == "rag__search"));
}

#[tokio::test]
async fn an_unreachable_capability_is_omitted_and_the_turn_continues() {
    let (pool, _c) = test_pool().await;
    let principal = insert_user(&pool, "carol").await;
    insert_channel(&pool, "chan-c").await;
    seed_capability(&pool, "rag", "http://rag.test/mcp", &[]).await;
    seed_tool_manifest(&pool, "http_get").await; // an ordinary registry tool
    grant(&pool, &principal, "chan-c", "capability:rag").await;
    grant(&pool, &principal, "chan-c", "tool:http_get").await;

    let conv = load_or_create_conversation(&pool, "chan-c", "thread-1")
        .await
        .unwrap();
    let ctx = test_ctx(conv, principal, "chan-c");
    let policy = SqlPolicyEngine::new(pool.clone());
    let keyring = KeyRing::generate("test");

    let visible = visible_tool_list(
        &pool,
        &policy,
        &ctx,
        &[],
        &FakeCapability::unreachable(),
        Some(&keyring),
        TTL,
        &kubeclaw_coordinator::capability::health::CapabilityHealth::disabled(),
    )
    .await
    .expect("an unreachable capability must NOT fail the turn");

    assert!(
        !visible.iter().any(|v| v.name.starts_with("rag__")),
        "the unreachable capability's tools are omitted"
    );
    // Positive control: the rest of the turn's tools survive -- this is
    // what "fail open" means, and without it this test would pass on a
    // total failure of visible_tool_list itself.
    assert!(
        visible.iter().any(|v| v.name == "http_get"),
        "registry tools must be unaffected by a capability outage"
    );
}

/// Routes `list_tools`/`call_tool` per endpoint -- `FakeCapability` answers
/// the same scripted tools regardless of which endpoint it's asked about,
/// which cannot exercise two DIFFERENT capabilities offering different
/// tools in one turn. Only used by the collision test below.
struct RoutingCapability {
    by_endpoint: HashMap<String, Vec<McpTool>>,
}

#[async_trait::async_trait]
impl CapabilityClient for RoutingCapability {
    async fn list_tools(&self, endpoint: &str, _token: &str) -> anyhow::Result<Vec<McpTool>> {
        Ok(self.by_endpoint.get(endpoint).cloned().unwrap_or_default())
    }
    async fn call_tool(
        &self,
        _endpoint: &str,
        _token: &str,
        _tool: &str,
        _arguments: serde_json::Value,
        _delegation: Option<&str>,
        _call: &kubeclaw_coordinator::CallContext,
    ) -> anyhow::Result<CallResult> {
        anyhow::bail!("RoutingCapability does not script calls")
    }
}

#[tokio::test]
async fn two_capabilities_producing_the_same_qualified_name_both_lose_it() {
    // `a` offering `b__c`, and `a__b` offering `c`, both qualify to
    // `a__b__c`.
    let (pool, _c) = test_pool().await;
    let principal = insert_user(&pool, "dana").await;
    insert_channel(&pool, "chan-d").await;
    seed_capability(&pool, "a", "http://a.test/mcp", &[]).await;
    seed_capability(&pool, "a__b", "http://ab.test/mcp", &[]).await;
    grant(&pool, &principal, "chan-d", "capability:a").await;
    grant(&pool, &principal, "chan-d", "capability:a__b").await;

    let conv = load_or_create_conversation(&pool, "chan-d", "thread-1")
        .await
        .unwrap();
    let ctx = test_ctx(conv, principal, "chan-d");
    let policy = SqlPolicyEngine::new(pool.clone());
    let keyring = KeyRing::generate("test");

    let mut by_endpoint = HashMap::new();
    by_endpoint.insert("http://a.test/mcp".to_string(), vec![tool("b__c")]);
    by_endpoint.insert(
        "http://ab.test/mcp".to_string(),
        vec![tool("c"), tool("safe")],
    );
    let routing = RoutingCapability { by_endpoint };

    let visible = visible_tool_list(
        &pool,
        &policy,
        &ctx,
        &[],
        &routing,
        Some(&keyring),
        TTL,
        &kubeclaw_coordinator::capability::health::CapabilityHealth::disabled(),
    )
    .await
    .unwrap();
    let names: Vec<&str> = visible.iter().map(|v| v.name.as_str()).collect();

    assert!(
        !names.contains(&"a__b__c"),
        "a colliding qualified name must be offered by neither: {names:?}"
    );
    // Positive control: the non-colliding tool from the same capability
    // survives, so collision handling drops exactly the collision and
    // nothing more.
    assert!(
        names.contains(&"a__b__safe"),
        "non-colliding tools must be unaffected: {names:?}"
    );
}

struct NoopSink;

#[async_trait::async_trait]
impl OutboundSink for NoopSink {
    fn bind_turn(&self, _turn_id: &str, _instance_id: &str) {}
    async fn send_start(&self, _turn_id: &str, _conversation_ref: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_chunk(&self, _turn_id: &str, _text_delta: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_end(
        &self,
        _turn_id: &str,
        _text: &str,
        _error: Option<String>,
        _rich: kubeclaw_coordinator::turn::OutboundRich,
    ) -> anyhow::Result<RouteOutcome> {
        Ok(RouteOutcome::Delivered)
    }
}

#[tokio::test]
async fn a_capability_call_presents_an_identity_token_for_that_capability() {
    // The security assertion: the token the capability receives names the
    // PINNED principal and is audience-bound to that capability.
    let (pool, _c) = test_pool().await;
    let principal = insert_user(&pool, "erin").await;
    insert_channel(&pool, "chan-e").await;
    seed_capability(&pool, "rag", "http://rag.test/mcp", &[]).await;
    grant(&pool, &principal, "chan-e", "capability:rag").await;

    let conv = load_or_create_conversation(&pool, "chan-e", "thread-1")
        .await
        .unwrap();
    let ctx = test_ctx(conv, principal, "chan-e");
    let keyring = KeyRing::generate("test");

    let mut results = HashMap::new();
    results.insert(
        "search".to_string(),
        CallResult {
            content: serde_json::json!([{"type": "text", "text": "found it"}]),
            is_error: false, structured_content: None,
        },
    );
    let fake = std::sync::Arc::new(FakeCapability::new(vec![tool("search")], results));

    let llm = FakeLlm::scripted(vec![
        vec![
            StreamEvent::ToolCall {
                id: "call-1".to_string(),
                name: "rag__search".to_string(),
                arguments: serde_json::json!({"q": "x"}),
            },
            StreamEvent::End {
                stop_reason: "tool_use".to_string(),
            },
        ],
        vec![
            StreamEvent::TextDelta("done".to_string()),
            StreamEvent::End {
                stop_reason: "end_turn".to_string(),
            },
        ],
    ]);

    let deps = TurnDeps {
        services: Default::default(),
        usage: Default::default(),
        egress_tag_grace: Default::default(),
        background: std::sync::Arc::new(
            kubeclaw_coordinator::task::background::BackgroundJobs::new(
                kubeclaw_coordinator::config::BackgroundConfig::default(),
            ),
        ),
        pool: pool.clone(),
        policy: std::sync::Arc::new(SqlPolicyEngine::new(pool.clone())),
        llm: std::sync::Arc::new(llm),
        jobs: std::sync::Arc::new(FakeJobRunner::new(HashMap::new())),
        outbound: std::sync::Arc::new(NoopSink),
        builtins: vec![],
        capabilities: fake.clone(),
        keyring: Some(keyring.clone()),
        capability_token_ttl: TTL,
        identity_token_max_bytes:
            kubeclaw_coordinator::principal_claims::DEFAULT_IDENTITY_TOKEN_MAX_BYTES,
        model: "test-model".to_string(),
        context_window_tokens: 200_000,
        max_output_tokens: 4096,
        thinking_budget: None,
        large_attachment_max_bytes: 5_242_880,
        pending_attachments: Default::default(),
        default_system_prompt: None,
        live_turns: Default::default(),
        turn_control: Default::default(),
        oidc: None,
        admin_oidc_audience: None,
        reserved_oidc_issuers: Vec::new(),
        matrix: None,
        signed_webhook: None,
        health: kubeclaw_coordinator::capability::health::CapabilityHealth::disabled(),
    };

    let principal_str = ctx.principal.0.to_string();

    tokio::time::timeout(
        Duration::from_secs(10),
        run_turn(&deps, ctx, Some("hi".to_string()), Vec::new()),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn");

    let calls = fake.calls();
    // calls[0] is the list_tools call (empty tool name); the call_tool
    // invocation is the next one that names a real tool.
    let (_endpoint, token, called_tool) = calls
        .iter()
        .find(|(_, _, t)| !t.is_empty())
        .expect("the capability must have been called with a tool name");
    assert_eq!(
        called_tool, "search",
        "the capability receives its OWN unqualified name"
    );

    let claims = keyring
        .verifying_only()
        .verify_identity(token, "rag")
        .expect("the token must verify for the capability it was minted for");
    assert_eq!(claims.principal, principal_str);
    assert!(
        keyring
            .verifying_only()
            .verify_identity(token, "other")
            .is_err(),
        "the token must not verify for a different capability"
    );
}

/// Runs one turn in which the model issues `ids` as a single batch of `rag__search` calls against `fake`;
/// returns the turn id and the persisted tool_result blocks (in call order).
async fn run_search_batch(
    fake: std::sync::Arc<FakeCapability>,
    ids: &[&str],
) -> (String, Vec<serde_json::Value>) {
    let (pool, _c) = test_pool().await;
    let principal = insert_user(&pool, "erin").await;
    insert_channel(&pool, "chan-e").await;
    seed_capability(&pool, "rag", "http://rag.test/mcp", &[]).await;
    grant(&pool, &principal, "chan-e", "capability:rag").await;
    let conv = load_or_create_conversation(&pool, "chan-e", "thread-1")
        .await
        .unwrap();
    let ctx = test_ctx(conv, principal, "chan-e");
    let turn_id = ctx.turn_id.0.clone();

    let mut first: Vec<StreamEvent> = ids
        .iter()
        .map(|id| StreamEvent::ToolCall {
            id: id.to_string(),
            name: "rag__search".to_string(),
            arguments: serde_json::json!({"q": "x"}),
        })
        .collect();
    first.push(StreamEvent::End {
        stop_reason: "tool_use".to_string(),
    });
    let llm = FakeLlm::scripted(vec![
        first,
        vec![
            StreamEvent::TextDelta("done".to_string()),
            StreamEvent::End {
                stop_reason: "end_turn".to_string(),
            },
        ],
    ]);
    let deps = TurnDeps {
        services: Default::default(),
        usage: Default::default(),
        egress_tag_grace: Default::default(),
        background: std::sync::Arc::new(
            kubeclaw_coordinator::task::background::BackgroundJobs::new(
                kubeclaw_coordinator::config::BackgroundConfig::default(),
            ),
        ),
        pool: pool.clone(),
        policy: std::sync::Arc::new(SqlPolicyEngine::new(pool.clone())),
        llm: std::sync::Arc::new(llm),
        jobs: std::sync::Arc::new(FakeJobRunner::new(HashMap::new())),
        outbound: std::sync::Arc::new(NoopSink),
        builtins: vec![],
        capabilities: fake,
        keyring: Some(KeyRing::generate("test")),
        capability_token_ttl: TTL,
        identity_token_max_bytes:
            kubeclaw_coordinator::principal_claims::DEFAULT_IDENTITY_TOKEN_MAX_BYTES,
        model: "test-model".to_string(),
        context_window_tokens: 200_000,
        max_output_tokens: 4096,
        thinking_budget: None,
        large_attachment_max_bytes: 5_242_880,
        pending_attachments: Default::default(),
        default_system_prompt: None,
        live_turns: Default::default(),
        turn_control: Default::default(),
        oidc: None,
        admin_oidc_audience: None,
        reserved_oidc_issuers: Vec::new(),
        matrix: None,
        signed_webhook: None,
        health: kubeclaw_coordinator::capability::health::CapabilityHealth::disabled(),
    };
    tokio::time::timeout(
        Duration::from_secs(10),
        run_turn(&deps, ctx, Some("hi".to_string()), Vec::new()),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn");

    let blocks = kubeclaw_store::conversation::load_context(&pool, conv)
        .await
        .unwrap()
        .messages
        .iter()
        .filter(|m| matches!(m.role, kubeclaw_store::conversation::Role::Tool))
        .flat_map(|m| m.content.as_array().cloned().unwrap_or_default())
        .collect();
    (turn_id, blocks)
}

fn search_fake(meta: Option<serde_json::Value>, is_error: bool) -> std::sync::Arc<FakeCapability> {
    let mut results = HashMap::new();
    results.insert(
        "search".to_string(),
        CallResult {
            content: serde_json::json!([{"type": "text", "text": "found it"}]),
            is_error, structured_content: None,
        },
    );
    let mut f = FakeCapability::new(vec![tool("search")], results);
    if let Some(m) = meta {
        f = f.with_meta("search", m);
    }
    std::sync::Arc::new(f)
}

const MARKER_123: &str = "[output truncated by the capability: 123 bytes omitted]";

#[tokio::test]
async fn capability_call_carries_turn_id_tool_use_id_and_budget() {
    let fake = search_fake(None, false);
    let (turn_id, _) = run_search_batch(fake.clone(), &["toolu_A"]).await;
    let ctxs = fake.contexts();
    assert_eq!(ctxs.len(), 1);
    assert_eq!(ctxs[0].0, "search");
    assert_eq!(ctxs[0].1.turn_id, Some(turn_id));
    assert_eq!(ctxs[0].1.tool_use_id.as_deref(), Some("toolu_A"));
    assert_eq!(ctxs[0].1.max_response_bytes, Some(100_000));
}

#[tokio::test]
async fn a_two_call_batch_gets_distinct_tool_use_ids_and_a_halved_budget() {
    let fake = search_fake(None, false);
    run_search_batch(fake.clone(), &["toolu_A", "toolu_B"]).await;
    let ctxs = fake.contexts();
    assert_eq!(ctxs.len(), 2);
    assert_eq!(ctxs[0].1.tool_use_id.as_deref(), Some("toolu_A"));
    assert_eq!(ctxs[1].1.tool_use_id.as_deref(), Some("toolu_B"));
    assert_eq!(ctxs[0].1.max_response_bytes, Some(50_000));
    assert_eq!(ctxs[1].1.max_response_bytes, Some(50_000));
}

#[tokio::test]
async fn a_truncated_result_shows_the_appended_line_in_the_stored_tool_result() {
    let fake = search_fake(
        Some(serde_json::json!({"kubeclaw/truncated": {"omitted_bytes": 123}})),
        false,
    );
    let (_, blocks) = run_search_batch(fake, &["toolu_A"]).await;
    let text = blocks[0]["content"].as_str().unwrap();
    let found = text.find("found it").expect("the capability's own text");
    let marker = text.find(MARKER_123).expect("the truncation line");
    assert!(
        found < marker,
        "marker comes after the capability text: {text:?}"
    );
    assert!(text.ends_with(MARKER_123), "{text:?}");
    assert_eq!(blocks[0]["is_error"], false);
}

#[tokio::test]
async fn a_malformed_truncation_marker_does_not_fail_the_call() {
    let fake = search_fake(
        Some(serde_json::json!({"kubeclaw/truncated": {"omitted_bytes": -5}})),
        false,
    );
    let (_, blocks) = run_search_batch(fake, &["toolu_A"]).await;
    assert_eq!(blocks[0]["is_error"], false);
    let text = blocks[0]["content"].as_str().unwrap();
    assert!(
        text.contains("found it") && !text.contains("truncated"),
        "{text:?}"
    );
}

#[tokio::test]
async fn truncation_marker_is_ignored_on_an_error_result() {
    let fake = search_fake(
        Some(serde_json::json!({"kubeclaw/truncated": {"omitted_bytes": 123}})),
        true,
    );
    let (_, blocks) = run_search_batch(fake, &["toolu_A"]).await;
    assert_eq!(blocks[0]["is_error"], true);
    assert!(!blocks[0]["content"].as_str().unwrap().contains("truncated"));
}

// ---- per-tool grants (docs/specs/2026-10-24-v2-tool-grants-and-task-progress.md 4.3) ----

const HEALTH_OFF: fn() -> kubeclaw_coordinator::capability::health::CapabilityHealth =
    kubeclaw_coordinator::capability::health::CapabilityHealth::disabled;

/// (resource, verdict) of every `capability:*` authorization row for `p`, oldest first.
async fn cap_audit(pool: &PgPool, p: &PrincipalId) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT resource, verdict FROM authz_audit WHERE principal = $1 AND resource LIKE 'capability:%' ORDER BY id",
    )
    .bind(p.0)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// How many `list_tools` calls the fake saw (an empty tool name marks a listing).
fn listings(fake: &FakeCapability) -> usize {
    fake.calls().iter().filter(|c| c.2.is_empty()).count()
}

async fn names_for(
    pool: &PgPool,
    principal: PrincipalId,
    chan: &str,
    fake: &dyn CapabilityClient,
) -> Vec<String> {
    let conv = load_or_create_conversation(pool, chan, "thread-1").await.unwrap();
    let ctx = test_ctx(conv, principal, chan);
    let visible = visible_tool_list(
        pool,
        &SqlPolicyEngine::new(pool.clone()),
        &ctx,
        &[],
        fake,
        Some(&KeyRing::generate("test")),
        TTL,
        &HEALTH_OFF(),
    )
    .await
    .unwrap();
    let mut names: Vec<String> =
        visible.iter().map(|v| v.name.clone()).filter(|n| n.contains("__")).collect();
    names.sort();
    names
}

#[tokio::test]
async fn a_capability_level_grant_lists_every_tool_with_one_listing_audit_row_per_capability() {
    let (pool, _c) = test_pool().await;
    let p = insert_user(&pool, "dana").await;
    insert_channel(&pool, "chan-d").await;
    seed_capability(&pool, "echo", "http://echo.test/mcp", &[]).await;
    grant(&pool, &p, "chan-d", "capability:echo").await;
    let fake = FakeCapability::new(vec![tool("echo"), tool("whoami")], HashMap::new());
    assert_eq!(names_for(&pool, p, "chan-d", &fake).await, ["echo__echo", "echo__whoami"]);
    // Unchanged audit volume: exactly the one capability-level row, and no per-tool listing rows.
    assert_eq!(cap_audit(&pool, &p).await, [("capability:echo".to_string(), "allow".to_string())]);
}

#[tokio::test]
async fn a_per_tool_grant_lists_only_that_tool() {
    let (pool, _c) = test_pool().await;
    let p = insert_user(&pool, "erin2").await;
    insert_channel(&pool, "chan-p").await;
    seed_capability(&pool, "echo", "http://echo.test/mcp", &[]).await;
    grant(&pool, &p, "chan-p", "capability:echo/echo").await;
    let fake = FakeCapability::new(vec![tool("echo"), tool("whoami")], HashMap::new());
    assert_eq!(names_for(&pool, p, "chan-p", &fake).await, ["echo__echo"]);
    let rows = cap_audit(&pool, &p).await;
    let row = |r: &str, v: &str| (r.to_string(), v.to_string());
    assert_eq!(
        rows,
        [
            row("capability:echo", "deny"),
            row("capability:echo/echo", "allow"),
            row("capability:echo/whoami", "deny"),
        ],
        "one capability deny plus one row per safe-named tool"
    );
}

#[tokio::test]
async fn a_principal_with_no_grant_at_any_level_is_never_dialled() {
    let (pool, _c) = test_pool().await;
    let none = insert_user(&pool, "nobody").await;
    let per_tool = insert_user(&pool, "pertool").await;
    insert_channel(&pool, "chan-n").await;
    seed_capability(&pool, "echo", "http://echo.test/mcp", &[]).await;
    grant(&pool, &per_tool, "chan-n", "capability:echo/echo").await;
    let fake = FakeCapability::new(vec![tool("echo")], HashMap::new());
    assert!(names_for(&pool, none, "chan-n", &fake).await.is_empty());
    assert_eq!(listings(&fake), 0, "no grant at any level: the capability is never dialled");
    // Positive control: the per-tool principal makes the listing happen.
    assert_eq!(names_for(&pool, per_tool, "chan-n", &fake).await, ["echo__echo"]);
    assert_eq!(listings(&fake), 1);
}

#[tokio::test]
async fn the_per_tool_checks_are_made_only_when_the_capability_level_check_is_denied_and_a_tool_grant_exists() {
    let (pool, _c) = test_pool().await;
    let level = insert_user(&pool, "level").await;
    let per_tool = insert_user(&pool, "pertool2").await;
    let elsewhere = insert_user(&pool, "elsewhere").await;
    insert_channel(&pool, "chan-o").await;
    seed_capability(&pool, "echo", "http://echo.test/mcp", &[]).await;
    seed_capability(&pool, "other", "http://other.test/mcp", &[]).await;
    grant(&pool, &level, "chan-o", "capability:echo").await;
    grant(&pool, &per_tool, "chan-o", "capability:echo/echo").await;
    grant(&pool, &elsewhere, "chan-o", "capability:other/x").await;
    let fake = FakeCapability::new(vec![tool("echo"), tool("whoami")], HashMap::new());
    names_for(&pool, level, "chan-o", &fake).await;
    names_for(&pool, per_tool, "chan-o", &fake).await;
    names_for(&pool, elsewhere, "chan-o", &fake).await;
    let slashes = |rows: &[(String, String)], cap: &str| {
        rows.iter().filter(|(r, _)| r.starts_with(&format!("capability:{cap}/"))).count()
    };
    assert_eq!(slashes(&cap_audit(&pool, &level).await, "echo"), 0);
    assert!(slashes(&cap_audit(&pool, &per_tool).await, "echo") > 0);
    // A tool grant of ANOTHER capability does not trigger per-tool checks (or a dial) for `echo`.
    let rows = cap_audit(&pool, &elsewhere).await;
    assert_eq!(slashes(&rows, "echo"), 0, "{rows:?}");
    assert!(rows.contains(&("capability:echo".to_string(), "deny".to_string())));
}

#[tokio::test]
async fn a_tool_with_a_name_outside_the_safe_charset_is_hidden_from_a_per_tool_principal_and_shown_to_a_capability_level_one() {
    let (pool, _c) = test_pool().await;
    let level = insert_user(&pool, "level3").await;
    let per_tool = insert_user(&pool, "pertool3").await;
    insert_channel(&pool, "chan-u").await;
    seed_capability(&pool, "echo", "http://echo.test/mcp", &[]).await;
    grant(&pool, &level, "chan-u", "capability:echo").await;
    grant(&pool, &per_tool, "chan-u", "capability:echo/echo").await;
    // `Query` is a valid MODEL name (`echo__Query`) with no per-tool resource.
    let fake = FakeCapability::new(vec![tool("echo"), tool("Query")], HashMap::new());
    assert_eq!(names_for(&pool, level, "chan-u", &fake).await, ["echo__Query", "echo__echo"]);
    assert_eq!(names_for(&pool, per_tool, "chan-u", &fake).await, ["echo__echo"]);
    // Spec test `a_tool_with_an_unsafe_name_is_dropped_without_a_second_authorize_call` (I3) is this assertion: dropped WITHOUT a second authorize call: one capability deny row + one row for the safe tool only.
    assert_eq!(cap_audit(&pool, &per_tool).await.len(), 2);
}

#[tokio::test]
async fn a_channel_ceiling_of_a_tool_resource_narrows_a_capability_wildcard_grant() {
    let (pool, _c) = test_pool().await;
    let p = insert_user(&pool, "ceil").await;
    insert_channel(&pool, "chan-k").await;
    seed_capability(&pool, "echo", "http://echo.test/mcp", &[]).await;
    // The USER holds the wildcard; only the CHANNEL ceiling is tool-level. The raw grants name no tool of `echo`,
    // so the pre-check must also treat "raw grants cover capability:echo" as a reason to try per-tool checks.
    grant_role(&pool, "user", &p.0.to_string(), "invoke", "capability:*").await;
    grant_role(&pool, "channel_instance", "chan-k", "invoke", "capability:echo/echo").await;
    let fake = FakeCapability::new(vec![tool("echo"), tool("whoami")], HashMap::new());
    assert_eq!(names_for(&pool, p, "chan-k", &fake).await, ["echo__echo"]);
}

/// Wraps the SQL engine; denies one resource from its SECOND check on, so a tool is listed (check 1) and then refused at
/// step 9 (check 2): a grant revoked between listing and call, deterministically.
struct RevokeAfterListing {
    inner: SqlPolicyEngine,
    resource: &'static str,
    seen: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl PolicyEngine for RevokeAfterListing {
    async fn authorize(&self, req: &AuthzRequest) -> anyhow::Result<Decision> {
        if req.resource.0 == self.resource
            && self.seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 1
        {
            return Ok(Decision::Deny { reason: "revoked".into() });
        }
        self.inner.authorize(req).await
    }
    async fn effective_grants(&self, p: PrincipalId) -> anyhow::Result<PermissionSet> {
        self.inner.effective_grants(p).await
    }
}

/// One turn in which the model calls `qualified` once; returns the fake and the persisted tool_result blocks.
async fn one_call_turn(
    pool: &PgPool,
    principal: PrincipalId,
    chan: &str,
    policy: std::sync::Arc<dyn PolicyEngine>,
    fake: std::sync::Arc<FakeCapability>,
    qualified: &str,
) -> Vec<serde_json::Value> {
    let conv = load_or_create_conversation(pool, chan, "thread-1").await.unwrap();
    let ctx = test_ctx(conv, principal, chan);
    let llm = FakeLlm::scripted(vec![
        vec![
            StreamEvent::ToolCall {
                id: "call-1".into(),
                name: qualified.into(),
                arguments: serde_json::json!({"q": "x"}),
            },
            StreamEvent::End { stop_reason: "tool_use".into() },
        ],
        vec![
            StreamEvent::TextDelta("done".into()),
            StreamEvent::End { stop_reason: "end_turn".into() },
        ],
    ]);
    let deps = TurnDeps {
        services: Default::default(),
        usage: Default::default(),
        egress_tag_grace: Default::default(),
        background: std::sync::Arc::new(kubeclaw_coordinator::task::background::BackgroundJobs::new(
            kubeclaw_coordinator::config::BackgroundConfig::default(),
        )),
        pool: pool.clone(),
        policy,
        llm: std::sync::Arc::new(llm),
        jobs: std::sync::Arc::new(FakeJobRunner::new(HashMap::new())),
        outbound: std::sync::Arc::new(NoopSink),
        builtins: vec![],
        capabilities: fake,
        keyring: Some(KeyRing::generate("test")),
        capability_token_ttl: TTL,
        identity_token_max_bytes:
            kubeclaw_coordinator::principal_claims::DEFAULT_IDENTITY_TOKEN_MAX_BYTES,
        model: "test-model".to_string(),
        context_window_tokens: 200_000,
        max_output_tokens: 4096,
        thinking_budget: None,
        large_attachment_max_bytes: 5_242_880,
        pending_attachments: Default::default(),
        default_system_prompt: None,
        live_turns: Default::default(),
        turn_control: Default::default(),
        oidc: None,
        admin_oidc_audience: None,
        reserved_oidc_issuers: Vec::new(),
        matrix: None,
        signed_webhook: None,
        health: HEALTH_OFF(),
    };
    tokio::time::timeout(Duration::from_secs(10), run_turn(&deps, ctx, Some("hi".into()), Vec::new()))
        .await
        .expect("run_turn must not hang")
        .expect("run_turn");
    kubeclaw_store::conversation::load_context(pool, conv)
        .await
        .unwrap()
        .messages
        .iter()
        .filter(|m| matches!(m.role, kubeclaw_store::conversation::Role::Tool))
        .flat_map(|m| m.content.as_array().cloned().unwrap_or_default())
        .collect()
}

fn calls_of(fake: &FakeCapability) -> usize {
    fake.calls().iter().filter(|c| !c.2.is_empty()).count()
}

#[tokio::test]
async fn step_9_reauthorizes_the_per_tool_resource_and_a_revoked_tool_is_refused_with_the_no_longer_authorized_text() {
    let (pool, _c) = test_pool().await;
    let p = insert_user(&pool, "revoke").await;
    insert_channel(&pool, "chan-r").await;
    seed_capability(&pool, "echo", "http://echo.test/mcp", &[]).await;
    grant(&pool, &p, "chan-r", "capability:echo/whoami").await;
    let mut results = HashMap::new();
    results.insert(
        "whoami".to_string(),
        CallResult { content: serde_json::json!([{"type": "text", "text": "me"}]), is_error: false, structured_content: None },
    );
    // Control: the unrevoked per-tool principal's call reaches the capability.
    let fake = std::sync::Arc::new(FakeCapability::new(vec![tool("whoami")], results.clone()));
    let ok = one_call_turn(
        &pool, p, "chan-r", std::sync::Arc::new(SqlPolicyEngine::new(pool.clone())), fake.clone(), "echo__whoami",
    )
    .await;
    assert_eq!(calls_of(&fake), 1, "{ok:?}");
    // Revoked between listing and call.
    let fake = std::sync::Arc::new(FakeCapability::new(vec![tool("whoami")], results));
    let policy = std::sync::Arc::new(RevokeAfterListing {
        inner: SqlPolicyEngine::new(pool.clone()),
        resource: "capability:echo/whoami",
        seen: Default::default(),
    });
    let blocks = one_call_turn(&pool, p, "chan-r", policy, fake.clone(), "echo__whoami").await;
    assert!(
        blocks.iter().any(|b| b.to_string().contains("tool echo__whoami is no longer authorized for this principal")),
        "{blocks:?}"
    );
    assert_eq!(calls_of(&fake), 0, "a refused call never reaches the capability");
}

#[tokio::test]
async fn a_capability_level_grant_calls_are_audited_as_capability_slash_tool() {
    let (pool, _c) = test_pool().await;
    let p = insert_user(&pool, "audited").await;
    insert_channel(&pool, "chan-a2").await;
    seed_capability(&pool, "echo", "http://echo.test/mcp", &[]).await;
    grant(&pool, &p, "chan-a2", "capability:echo").await;
    let mut results = HashMap::new();
    results.insert(
        "echo".to_string(),
        CallResult { content: serde_json::json!([{"type": "text", "text": "hi"}]), is_error: false, structured_content: None },
    );
    let fake = std::sync::Arc::new(FakeCapability::new(vec![tool("echo")], results));
    one_call_turn(&pool, p, "chan-a2", std::sync::Arc::new(SqlPolicyEngine::new(pool.clone())), fake.clone(), "echo__echo").await;
    assert_eq!(calls_of(&fake), 1);
    let (n, via): (i64, Option<String>) = sqlx::query_as(
        "SELECT count(*), max(via) FROM authz_audit WHERE principal = $1 AND resource = 'capability:echo/echo' AND verdict = 'allow'",
    )
    .bind(p.0)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((n, via), (1, None), "one per-call row naming the tool; `via` unchanged (NULL)");
}

#[tokio::test]
async fn a_collision_between_two_capabilities_is_resolved_after_the_per_tool_filter() {
    // Capability `a` offering `b__c` and capability `a__b` offering `c` both qualify to `a__b__c`
    // (the setup of `two_capabilities_producing_the_same_qualified_name_both_lose_it`).
    let (pool, _c) = test_pool().await;
    let level = insert_user(&pool, "both").await;
    let per_tool = insert_user(&pool, "onlya").await;
    insert_channel(&pool, "chan-c2").await;
    seed_capability(&pool, "a", "http://a.test/mcp", &[]).await;
    seed_capability(&pool, "a__b", "http://ab.test/mcp", &[]).await;
    grant(&pool, &level, "chan-c2", "capability:a").await;
    grant(&pool, &level, "chan-c2", "capability:a__b").await;
    grant(&pool, &per_tool, "chan-c2", "capability:a/b__c").await;
    // `a__b` is reached in PerTool mode (a tool grant on a DIFFERENT tool), so it is dialled and its `c` is filtered out.
    grant(&pool, &per_tool, "chan-c2", "capability:a__b/other").await;
    let mut by_endpoint = HashMap::new();
    by_endpoint.insert("http://a.test/mcp".to_string(), vec![tool("b__c")]);
    by_endpoint.insert("http://ab.test/mcp".to_string(), vec![tool("c")]);
    let routing = RoutingCapability { by_endpoint };
    // A capability-level principal has both producers: offered by neither.
    let lvl = names_for(&pool, level, "chan-c2", &routing).await;
    assert!(!lvl.contains(&"a__b__c".to_string()), "{lvl:?}");
    // The per-tool principal holds `capability:a/b__c` and `capability:a__b/other`: BOTH capabilities are dialled, but `a__b`'s
    // `c` is not granted and is filtered BEFORE collision detection, so the single surviving producer is offered. Mutation that
    // must make this fail: run the per-tool filter after pass 2 (both producers would then collide and the name be dropped).
    let per = names_for(&pool, per_tool, "chan-c2", &routing).await;
    assert!(per.contains(&"a__b__c".to_string()), "{per:?}");
}
