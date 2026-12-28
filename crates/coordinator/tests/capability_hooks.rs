//! Hooks at turn-loop steps 7 and 10 (M2b Task 5): reserved `kubeclaw/`
//! MCP tools a capability may declare, called by the coordinator at fixed
//! points and hidden from the model. `on_turn_pre`/`on_turn_post` fail
//! open (a RAG outage degrades the answer, architecture §6.3);
//! `on_attachment` fails closed (a silently empty transcription is worse
//! than an error). Hooks are hidden from the model but NOT outside RBAC.

mod common;

use kubeclaw_broker::KeyRing;
use kubeclaw_coordinator::ids::TurnId;
use kubeclaw_coordinator::jobs::FakeJobRunner;
use kubeclaw_coordinator::llm::FakeLlm;
use kubeclaw_coordinator::turn::hooks::{
    injected_content, run_attachment_hooks, run_hooks, run_turn_post_hooks, run_turn_pre_hooks,
    AttachmentDescriptor, GuardDenied, HookFailed, HookKind, HookOutcome, MAX_INLINE_CONTENT_BYTES,
};
use kubeclaw_coordinator::turn::{AttachmentsTooLarge, OutboundSink, TurnContext, TurnDeps};
use kubeclaw_coordinator::{CallResult, FakeCapability, RouteOutcome};
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::PrincipalId;
use serde_json::json;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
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

async fn grant_role(
    pool: &PgPool,
    subject_kind: &str,
    subject_id: &str,
    verb: &str,
    resource: &str,
) {
    let role_id = Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
        .bind(role_id)
        .bind(format!("test-role-{role_id}"))
        .execute(pool)
        .await
        .expect("insert role");
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, $2, $3)")
        .bind(role_id)
        .bind(verb)
        .bind(resource)
        .execute(pool)
        .await
        .expect("insert role_permission");
    sqlx::query("INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, $2, $3)")
        .bind(role_id)
        .bind(subject_kind)
        .bind(subject_id)
        .execute(pool)
        .await
        .expect("insert role_binding");
}

/// Grants `resource` to `principal` AND to `channel_instance`'s ceiling --
/// effective access is grants ∩ ceiling (architecture §7 step 6).
async fn grant(pool: &PgPool, principal: &PrincipalId, channel_instance: &str, resource: &str) {
    grant_role(pool, "user", &principal.0.to_string(), "invoke", resource).await;
    grant_role(
        pool,
        "channel_instance",
        channel_instance,
        "invoke",
        resource,
    )
    .await;
}

async fn seed_capability(pool: &PgPool, name: &str, endpoint: &str, hooks: &[&str]) {
    sqlx::query(
        "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks) \
         VALUES ($1, $2, $3, '{}', $4)",
    )
    .bind(name)
    .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
    .bind(endpoint)
    .bind(hooks)
    .execute(pool)
    .await
    .expect("insert capability_manifest");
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

/// `run_hooks` never calls the LLM, a Job, or the outbound sink -- these are
/// only present because `TurnDeps` bundles them for the whole turn loop.
fn test_deps(pool: PgPool, capabilities: Arc<FakeCapability>, keyring: KeyRing) -> TurnDeps {
    TurnDeps {
        services: Default::default(),
        usage: Default::default(),
        egress_tag_grace: Default::default(),
        background: std::sync::Arc::new(
            kubeclaw_coordinator::task::background::BackgroundJobs::new(
                kubeclaw_coordinator::config::BackgroundConfig::default(),
            ),
        ),
        pool: pool.clone(),
        policy: Arc::new(SqlPolicyEngine::new(pool)),
        llm: Arc::new(FakeLlm::scripted(vec![])),
        jobs: Arc::new(FakeJobRunner::new(HashMap::new())),
        outbound: Arc::new(NoopSink),
        builtins: vec![],
        capabilities,
        keyring: Some(keyring),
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
    }
}

fn working_capability(hook: &str) -> Arc<FakeCapability> {
    let mut results = HashMap::new();
    results.insert(
        hook.to_string(),
        CallResult {
            content: json!([{"type": "text", "text": "injected context"}]),
            is_error: false, structured_content: None,
        },
    );
    Arc::new(FakeCapability::new(vec![], results))
}

/// No canned result for `hook` -- `FakeCapability::call_tool` returns a hard
/// `Err`, the fake's analogue of a capability whose hook is broken.
fn erroring_capability() -> Arc<FakeCapability> {
    Arc::new(FakeCapability::new(vec![], HashMap::new()))
}

#[tokio::test]
async fn a_failing_on_turn_pre_hook_does_not_fail_the_turn() {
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
    let keyring = KeyRing::generate("test");

    let deps_erroring = test_deps(pool.clone(), erroring_capability(), keyring.clone());
    let out = run_hooks(&deps_erroring, &ctx, HookKind::OnTurnPre, json!({}))
        .await
        .expect("fail_open: a broken on_turn_pre must not fail the turn");
    assert!(
        injected_content(&out).is_empty(),
        "a failed hook contributes no context"
    );
    assert_eq!(out.len(), 1, "but it is recorded as called");
    assert_eq!(out[0].outcome, HookOutcome::TransportError);

    // Positive control: a WORKING on_turn_pre does contribute, so the
    // assertion above is not passing because hooks never run at all.
    let deps_working = test_deps(
        pool.clone(),
        working_capability("kubeclaw/on_turn_pre"),
        keyring,
    );
    let out2 = run_hooks(&deps_working, &ctx, HookKind::OnTurnPre, json!({}))
        .await
        .unwrap();
    assert_eq!(out2.len(), 1, "a working hook must inject its context");
}

#[tokio::test]
async fn a_failing_on_attachment_hook_fails_the_turn() {
    let (pool, _c) = test_pool().await;
    let principal = insert_user(&pool, "bob").await;
    insert_channel(&pool, "chan-b").await;
    seed_capability(
        &pool,
        "rag",
        "http://rag.test/mcp",
        &["kubeclaw/on_attachment"],
    )
    .await;
    grant(&pool, &principal, "chan-b", "capability:rag").await;
    let conv = load_or_create_conversation(&pool, "chan-b", "thread-1")
        .await
        .unwrap();
    let ctx = test_ctx(conv, principal, "chan-b");
    let keyring = KeyRing::generate("test");

    let deps_erroring = test_deps(pool.clone(), erroring_capability(), keyring.clone());
    let err = run_hooks(
        &deps_erroring,
        &ctx,
        HookKind::OnAttachment,
        json!({"audio": "..."}),
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("on_attachment"),
        "the error must name the hook: {err}"
    );

    // Positive control: the SAME capability, same payload, working -- proves
    // the failure is the hook's, not the harness's.
    let deps_working = test_deps(
        pool.clone(),
        working_capability("kubeclaw/on_attachment"),
        keyring,
    );
    let ok = run_hooks(
        &deps_working,
        &ctx,
        HookKind::OnAttachment,
        json!({"audio": "..."}),
    )
    .await
    .unwrap();
    assert_eq!(ok.len(), 1);
}

#[tokio::test]
async fn an_unauthorized_capabilitys_hooks_do_not_run() {
    let (pool, _c) = test_pool().await;
    let principal = insert_user(&pool, "carol").await;
    insert_channel(&pool, "chan-c").await;
    seed_capability(
        &pool,
        "rag",
        "http://rag.test/mcp",
        &["kubeclaw/on_turn_pre"],
    )
    .await;
    // Deliberately no `capability:rag` grant yet.
    let conv = load_or_create_conversation(&pool, "chan-c", "thread-1")
        .await
        .unwrap();
    let ctx = test_ctx(conv, principal, "chan-c");
    let keyring = KeyRing::generate("test");
    let deps = test_deps(
        pool.clone(),
        working_capability("kubeclaw/on_turn_pre"),
        keyring,
    );

    let out = run_hooks(&deps, &ctx, HookKind::OnTurnPre, json!({}))
        .await
        .unwrap();
    assert!(
        out.is_empty(),
        "a capability the principal cannot reach must not run hooks"
    );

    // Positive control: with the grant, it runs.
    grant(&pool, &principal, "chan-c", "capability:rag").await;
    let out2 = run_hooks(&deps, &ctx, HookKind::OnTurnPre, json!({}))
        .await
        .unwrap();
    assert_eq!(out2.len(), 1);
}

#[tokio::test]
async fn a_per_tool_principal_does_not_run_the_capabilitys_hooks() {
    let (pool, _c) = test_pool().await;
    let principal = insert_user(&pool, "pertool-hooks").await;
    insert_channel(&pool, "chan-t").await;
    seed_capability(&pool, "rag", "http://rag.test/mcp", &["kubeclaw/on_turn_pre"]).await;
    // G2: hooks are gated at capability level; a tool-level grant does not make the capability's hooks run.
    grant(&pool, &principal, "chan-t", "capability:rag/search").await;
    let conv = load_or_create_conversation(&pool, "chan-t", "thread-1").await.unwrap();
    let ctx = test_ctx(conv, principal, "chan-t");
    let fake = working_capability("kubeclaw/on_turn_pre");
    let deps = test_deps(pool.clone(), fake.clone(), KeyRing::generate("test"));
    let out = run_hooks(&deps, &ctx, HookKind::OnTurnPre, json!({})).await.unwrap();
    assert!(out.is_empty(), "a per-tool-only principal gets no hook call");
    assert!(fake.calls().is_empty(), "the capability was never dialled");
    // Positive control: the capability-level grant runs it.
    grant(&pool, &principal, "chan-t", "capability:rag").await;
    assert_eq!(run_hooks(&deps, &ctx, HookKind::OnTurnPre, json!({})).await.unwrap().len(), 1);
}

#[tokio::test]
async fn content_over_the_inline_ceiling_fails_the_attachment_hook() {
    let (pool, _c) = test_pool().await;
    let principal = insert_user(&pool, "dana").await;
    insert_channel(&pool, "chan-d").await;
    seed_capability(
        &pool,
        "rag",
        "http://rag.test/mcp",
        &["kubeclaw/on_attachment"],
    )
    .await;
    grant(&pool, &principal, "chan-d", "capability:rag").await;
    let conv = load_or_create_conversation(&pool, "chan-d", "thread-1")
        .await
        .unwrap();
    let ctx = test_ctx(conv, principal, "chan-d");
    let keyring = KeyRing::generate("test");
    let deps = test_deps(
        pool.clone(),
        working_capability("kubeclaw/on_attachment"),
        keyring,
    );

    let huge = "x".repeat(MAX_INLINE_CONTENT_BYTES + 1);
    let err = run_hooks(&deps, &ctx, HookKind::OnAttachment, json!({"data": huge}))
        .await
        .unwrap_err();
    assert!(
        err.to_string().to_lowercase().contains("too large"),
        "over-ceiling content must fail clearly rather than attempting the POST: {err}"
    );
    assert!(
        err.downcast_ref::<AttachmentsTooLarge>().is_some(),
        "an on_attachment ceiling hit is the typed error: {err}"
    );

    // Positive control: just UNDER the ceiling succeeds, so the assertion
    // above is about the ceiling and not about the hook being broken.
    let ok_payload = "x".repeat(1024);
    assert!(run_hooks(
        &deps,
        &ctx,
        HookKind::OnAttachment,
        json!({"data": ok_payload})
    )
    .await
    .is_ok());
}

#[tokio::test]
async fn a_hook_receives_an_identity_token_audience_bound_to_its_capability() {
    let (pool, _c) = test_pool().await;
    let principal = insert_user(&pool, "erin").await;
    insert_channel(&pool, "chan-e").await;
    seed_capability(
        &pool,
        "rag",
        "http://rag.test/mcp",
        &["kubeclaw/on_turn_pre"],
    )
    .await;
    grant(&pool, &principal, "chan-e", "capability:rag").await;
    let conv = load_or_create_conversation(&pool, "chan-e", "thread-1")
        .await
        .unwrap();
    let ctx = test_ctx(conv, principal, "chan-e");
    let keyring = KeyRing::generate("test");
    let fake = working_capability("kubeclaw/on_turn_pre");
    let deps = test_deps(pool.clone(), fake.clone(), keyring.clone());

    run_hooks(&deps, &ctx, HookKind::OnTurnPre, json!({}))
        .await
        .unwrap();

    let calls = fake.calls();
    let (_endpoint, token, tool) = &calls[0];
    assert_eq!(
        tool, "kubeclaw/on_turn_pre",
        "hooks are called by their reserved name"
    );
    let claims = keyring
        .verifying_only()
        .verify_identity(token, "rag")
        .unwrap();
    assert_eq!(claims.principal, ctx.principal.0.to_string());
}

#[tokio::test]
async fn a_hook_call_carries_the_turn_id_only() {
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
    let fake = working_capability("kubeclaw/on_turn_pre");
    let deps = test_deps(pool, fake.clone(), KeyRing::generate("test"));
    let out = run_hooks(&deps, &ctx, HookKind::OnTurnPre, json!({}))
        .await
        .unwrap();
    assert_eq!(out.len(), 1);
    let contexts = fake.contexts();
    assert_eq!(contexts.len(), 1);
    assert_eq!(contexts[0].0, "kubeclaw/on_turn_pre");
    assert_eq!(
        contexts[0].1,
        kubeclaw_coordinator::CallContext {
            turn_id: Some(ctx.turn_id.0.clone()),
            tool_use_id: None,
            max_response_bytes: None,
            agent_run_id: None,
            user_services: Default::default(),
            ..Default::default()
        }
    );
}

/// #130: a capability declaring the dotted spelling is called with the dotted name, for a turn hook and the fail-closed one.
#[tokio::test]
async fn a_dotted_declaration_is_called_with_the_dotted_name() {
    for (kind, dotted) in [
        (HookKind::OnTurnPre, "kubeclaw.on_turn_pre"),
        (HookKind::OnAttachment, "kubeclaw.on_attachment"),
    ] {
        let (pool, _c) = test_pool().await;
        let principal = insert_user(&pool, "alice").await;
        insert_channel(&pool, "chan-a").await;
        seed_capability(&pool, "rag", "http://rag.test/mcp", &[dotted]).await;
        grant(&pool, &principal, "chan-a", "capability:rag").await;
        let conv = load_or_create_conversation(&pool, "chan-a", "thread-1")
            .await
            .unwrap();
        let ctx = test_ctx(conv, principal, "chan-a");
        let fake = working_capability(dotted);
        let deps = test_deps(pool, fake.clone(), KeyRing::generate("test"));
        let out = run_hooks(&deps, &ctx, kind, json!({})).await.unwrap();
        assert_eq!(out.len(), 1, "{dotted}");
        let calls = fake.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].2, dotted, "called with the declared spelling");
    }
}

/// #130: a manifest stored with both spellings (the CLI seed path skips validation) is called once, with the dotted name.
#[tokio::test]
async fn a_seeded_both_spellings_manifest_is_called_once_with_the_dotted_name() {
    let (pool, _c) = test_pool().await;
    let principal = insert_user(&pool, "alice").await;
    insert_channel(&pool, "chan-a").await;
    seed_capability(
        &pool,
        "rag",
        "http://rag.test/mcp",
        &["kubeclaw/on_turn_pre", "kubeclaw.on_turn_pre"],
    )
    .await;
    grant(&pool, &principal, "chan-a", "capability:rag").await;
    let conv = load_or_create_conversation(&pool, "chan-a", "thread-1")
        .await
        .unwrap();
    let ctx = test_ctx(conv, principal, "chan-a");
    let mut results = HashMap::new();
    for n in ["kubeclaw/on_turn_pre", "kubeclaw.on_turn_pre"] {
        results.insert(
            n.to_string(),
            CallResult {
                content: json!([{"type": "text", "text": "x"}]),
                is_error: false, structured_content: None,
            },
        );
    }
    let fake = Arc::new(FakeCapability::new(vec![], results));
    let deps = test_deps(pool, fake.clone(), KeyRing::generate("test"));
    let out = run_hooks(&deps, &ctx, HookKind::OnTurnPre, json!({}))
        .await
        .unwrap();
    assert_eq!(out.len(), 1);
    let calls = fake.calls();
    assert_eq!(calls.len(), 1, "once, not once per spelling");
    assert_eq!(calls[0].2, "kubeclaw.on_turn_pre");
}

// ---- per-capability budgets, filtered payloads, opt-in user message (#122 #123 #146) ----

async fn set_hook_config(pool: &PgPool, name: &str, cfg: serde_json::Value) {
    sqlx::query("UPDATE capability_manifest SET hook_config = $2 WHERE name = $1")
        .bind(name)
        .bind(cfg)
        .execute(pool)
        .await
        .expect("set hook_config");
}

fn ok_result(text: &str) -> CallResult {
    CallResult {
        content: json!([{"type": "text", "text": text}]),
        is_error: false, structured_content: None,
    }
}

fn one_result(hook: &str, r: CallResult) -> HashMap<String, CallResult> {
    HashMap::from([(hook.to_string(), r)])
}

fn desc(mime: &str, name: &str) -> AttachmentDescriptor {
    AttachmentDescriptor {
        mime: mime.to_string(),
        block: json!({"type": if mime.starts_with("audio/") {"audio"} else {"image"}, "data": "AAAA", "mimeType": mime, "name": name}),
        large: false,
    }
}

/// A pool, a granted principal on one channel, and a context; capabilities are seeded by the caller.
async fn setup(user: &str) -> (PgPool, kubeclaw_test_support::Guard, TurnContext, KeyRing) {
    let (pool, c) = test_pool().await;
    let principal = insert_user(&pool, user).await;
    insert_channel(&pool, "chan-a").await;
    let conv = load_or_create_conversation(&pool, "chan-a", "thread-1")
        .await
        .unwrap();
    let ctx = test_ctx(conv, principal, "chan-a");
    (pool, c, ctx, KeyRing::generate("test"))
}

async fn seed_granted(pool: &PgPool, ctx: &TurnContext, name: &str, endpoint: &str, hook: &str) {
    seed_capability(pool, name, endpoint, &[hook]).await;
    grant(
        pool,
        &ctx.principal,
        "chan-a",
        &format!("capability:{name}"),
    )
    .await;
}

/// A slow capability times out on ITS OWN budget; the fast one's result survives (fail-open), and the phase ends at the
/// largest budget rather than at the slowest capability.
#[tokio::test]
async fn a_fail_open_timeout_drops_only_the_slow_capability() {
    let (pool, _c, ctx, keyring) = setup("alice").await;
    seed_granted(
        &pool,
        &ctx,
        "fast",
        "http://fast.test/mcp",
        "kubeclaw.on_turn_pre",
    )
    .await;
    seed_granted(
        &pool,
        &ctx,
        "slow",
        "http://slow.test/mcp",
        "kubeclaw.on_turn_pre",
    )
    .await;
    set_hook_config(
        &pool,
        "slow",
        json!({"kubeclaw.on_turn_pre": {"budget_secs": 1}}),
    )
    .await;
    let fake = Arc::new(
        FakeCapability::new(
            vec![],
            one_result("kubeclaw.on_turn_pre", ok_result("hello")),
        )
        .with_delay("http://slow.test/mcp", Duration::from_secs(20)),
    );
    let deps = test_deps(pool, fake, keyring);
    let started = std::time::Instant::now();
    let out = run_hooks(&deps, &ctx, HookKind::OnTurnPre, json!({}))
        .await
        .unwrap();
    let took = started.elapsed();
    // Names sort fast < slow.
    assert_eq!(out.len(), 2);
    assert_eq!(
        (out[0].capability.as_str(), out[0].outcome),
        ("fast", HookOutcome::Ok)
    );
    assert_eq!(
        (out[1].capability.as_str(), out[1].outcome),
        ("slow", HookOutcome::Timeout)
    );
    assert_eq!(injected_content(&out).len(), 1, "the fast result is kept");
    assert!(
        took >= Duration::from_secs(1) && took < Duration::from_secs(8),
        "ended at the 1 s budget, not the 10 s default: {took:?}"
    );
}

/// The phase lasts as long as the LARGEST budget among the called capabilities, not the sum or the default.
#[tokio::test]
async fn the_phase_ends_at_the_largest_budget() {
    let (pool, _c, ctx, keyring) = setup("alice").await;
    seed_granted(
        &pool,
        &ctx,
        "a",
        "http://a.test/mcp",
        "kubeclaw/on_turn_pre",
    )
    .await;
    seed_granted(
        &pool,
        &ctx,
        "b",
        "http://b.test/mcp",
        "kubeclaw/on_turn_pre",
    )
    .await;
    set_hook_config(
        &pool,
        "a",
        json!({"kubeclaw/on_turn_pre": {"budget_secs": 1}}),
    )
    .await;
    set_hook_config(
        &pool,
        "b",
        json!({"kubeclaw/on_turn_pre": {"budget_secs": 3}}),
    )
    .await;
    let fake = Arc::new(
        FakeCapability::new(vec![], one_result("kubeclaw/on_turn_pre", ok_result("x")))
            .with_delay("http://a.test/mcp", Duration::from_secs(30))
            .with_delay("http://b.test/mcp", Duration::from_secs(30)),
    );
    let deps = test_deps(pool, fake, keyring);
    let started = std::time::Instant::now();
    let out = run_hooks(&deps, &ctx, HookKind::OnTurnPre, json!({}))
        .await
        .unwrap();
    let took = started.elapsed();
    assert!(out.iter().all(|r| r.outcome == HookOutcome::Timeout));
    assert!(
        took >= Duration::from_secs(3) && took < Duration::from_secs(6),
        "{took:?}"
    );
}

/// The fail-closed hook fails the turn if any called capability times out.
#[tokio::test]
async fn a_fail_closed_timeout_fails_the_turn_and_names_the_declared_spelling() {
    let (pool, _c, ctx, keyring) = setup("alice").await;
    seed_granted(
        &pool,
        &ctx,
        "stt",
        "http://stt.test/mcp",
        "kubeclaw.on_attachment",
    )
    .await;
    set_hook_config(
        &pool,
        "stt",
        json!({"kubeclaw.on_attachment": {"budget_secs": 1}}),
    )
    .await;
    let fake = Arc::new(
        FakeCapability::new(vec![], one_result("kubeclaw.on_attachment", ok_result("x")))
            .with_delay("http://stt.test/mcp", Duration::from_secs(20)),
    );
    let deps = test_deps(pool, fake, keyring);
    let err = run_attachment_hooks(&deps, &ctx, &[desc("audio/wav", "a.wav")])
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("timed out") && msg.contains("kubeclaw.on_attachment"),
        "{msg}"
    );
    assert!(
        err.downcast_ref::<HookFailed>().is_none(),
        "a timeout is generic to the user"
    );
}

/// Each capability receives only the attachments its filter accepts; one with none is not called; `received_audio` follows.
#[tokio::test]
async fn on_attachment_payloads_are_built_per_capability_from_its_mime_filter() {
    let (pool, _c, ctx, keyring) = setup("alice").await;
    let hook = "kubeclaw.on_attachment";
    seed_granted(&pool, &ctx, "all", "http://all.test/mcp", hook).await;
    seed_granted(&pool, &ctx, "audio", "http://audio.test/mcp", hook).await;
    seed_granted(&pool, &ctx, "pdfonly", "http://pdf.test/mcp", hook).await;
    set_hook_config(&pool, "audio", json!({hook: {"mime": ["audio/*"]}})).await;
    set_hook_config(&pool, "pdfonly", json!({hook: {"mime": ["image/gif"]}})).await;
    let fake = Arc::new(FakeCapability::new(
        vec![],
        one_result(hook, ok_result("x")),
    ));
    let deps = test_deps(pool, fake.clone(), keyring);
    let with_index = |mut d: AttachmentDescriptor, i: usize| {
        d.block["index"] = json!(i);
        d
    };
    let atts = [
        with_index(desc("image/png", "i.png"), 0),
        with_index(desc("audio/wav", "a.wav"), 1),
    ];
    let out = run_attachment_hooks(&deps, &ctx, &atts).await.unwrap();
    let names: Vec<_> = out
        .iter()
        .map(|r| (r.capability.as_str(), r.received_audio, r.hook))
        .collect();
    assert_eq!(
        names,
        vec![("all", true, hook), ("audio", true, hook)],
        "pdfonly is not called"
    );
    let args = fake.arguments();
    assert_eq!(args.len(), 2);
    let blocks = |ep: &str| -> Vec<String> {
        args.iter().find(|(e, _)| e == ep).unwrap().1["attachments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["mimeType"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(
        blocks("http://all.test/mcp"),
        vec!["image/png", "audio/wav"]
    );
    assert_eq!(blocks("http://audio.test/mcp"), vec!["audio/wav"]);
    // Pass-through only: the filter does not rewrite a block's `index` (the real builder's indexes are pinned by the
    // `attachment_descriptors` unit tests in turn/mod.rs).
    let audio_args = &args
        .iter()
        .find(|(e, _)| e == "http://audio.test/mcp")
        .unwrap()
        .1;
    assert_eq!(audio_args["attachments"][0]["index"], 1);

    // An image-only message: the audio-filtered capability is not called and records no audio.
    let out = run_attachment_hooks(&deps, &ctx, &[desc("image/png", "i.png")])
        .await
        .unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(
        (out[0].capability.as_str(), out[0].received_audio),
        ("all", false)
    );
}

/// The 8 MiB check is on what a capability receives: a narrow filter is not failed for bytes it never gets.
#[tokio::test]
async fn the_oversize_check_is_per_capability_payload() {
    let (pool, _c, ctx, keyring) = setup("alice").await;
    let hook = "kubeclaw/on_attachment";
    seed_granted(&pool, &ctx, "audio", "http://audio.test/mcp", hook).await;
    set_hook_config(&pool, "audio", json!({hook: {"mime": ["audio/*"]}})).await;
    let fake = Arc::new(FakeCapability::new(
        vec![],
        one_result(hook, ok_result("x")),
    ));
    let deps = test_deps(pool.clone(), fake, keyring);
    let mut huge = desc("image/png", "big.png");
    huge.block["data"] = json!("x".repeat(MAX_INLINE_CONTENT_BYTES + 1));
    let atts = [huge, desc("audio/wav", "a.wav")];
    let out = run_attachment_hooks(&deps, &ctx, &atts).await.unwrap();
    assert_eq!(
        out.len(),
        1,
        "the audio-only capability never receives the huge image"
    );

    // A capability with no filter DOES receive it, and the fail-closed hook fails with the typed, static error.
    seed_granted(&pool, &ctx, "wide", "http://wide.test/mcp", hook).await;
    let err = run_attachment_hooks(&deps, &ctx, &atts).await.unwrap_err();
    assert!(err.downcast_ref::<AttachmentsTooLarge>().is_some(), "{err}");
    assert_eq!(
        err.to_string(),
        "the attachments in this message are too large to send to a capability together; send them in separate messages"
    );
}

/// Records carry the result `_meta` (via `call_tool_with_meta`) and the content.
#[tokio::test]
async fn records_carry_content_meta_and_outcome() {
    let (pool, _c, ctx, keyring) = setup("alice").await;
    let hook = "kubeclaw.on_turn_pre";
    seed_granted(&pool, &ctx, "rag", "http://rag.test/mcp", hook).await;
    let fake = Arc::new(
        FakeCapability::new(vec![], one_result(hook, ok_result("ctx")))
            .with_meta(hook, json!({"k": 1})),
    );
    let deps = test_deps(pool, fake, keyring);
    let out = run_hooks(&deps, &ctx, HookKind::OnTurnPre, json!({}))
        .await
        .unwrap();
    assert_eq!(out.len(), 1);
    let r = &out[0];
    assert_eq!(r.capability, "rag");
    assert_eq!(r.hook, hook);
    assert!(!r.received_audio);
    assert_eq!(r.content, json!([{"type": "text", "text": "ctx"}]));
    assert_eq!(r.meta, Some(json!({"k": 1})));
    assert_eq!(r.outcome, HookOutcome::Ok);
}

async fn on_attachment_is_error(meta: Option<serde_json::Value>) -> anyhow::Error {
    let (pool, _c, ctx, keyring) = setup("alice").await;
    let hook = "kubeclaw.on_attachment";
    seed_granted(&pool, &ctx, "capability-echo", "http://echo.test/mcp", hook).await;
    let mut fake = FakeCapability::new(
        vec![],
        one_result(
            hook,
            CallResult {
                content: json!([{"type":"text","text":"internal detail"}]),
                is_error: true, structured_content: None,
            },
        ),
    );
    if let Some(m) = meta {
        fake = fake.with_meta(hook, m);
    }
    let deps = test_deps(pool, Arc::new(fake), keyring);
    run_attachment_hooks(&deps, &ctx, &[desc("audio/wav", "a.wav")])
        .await
        .unwrap_err()
}

#[tokio::test]
async fn a_fail_closed_is_error_with_a_user_message_becomes_hook_failed() {
    let err = on_attachment_is_error(Some(
        json!({"kubeclaw/user_message": "  File\u{202E} too\n\n big\u{200B}  "}),
    ))
    .await;
    let h = err.downcast_ref::<HookFailed>().expect("typed HookFailed");
    assert_eq!(h.capability, "capability-echo");
    assert_eq!(h.user_message, "File too big");
    assert_eq!(h.wire_text(), "capability-echo: File too big");
    assert!(
        !err.to_string().contains("File"),
        "Display (the log text) carries no capability-authored text"
    );
}

#[tokio::test]
async fn a_non_string_blank_or_absent_user_message_stays_generic() {
    for meta in [
        Some(json!({"kubeclaw/user_message": 42})),
        Some(json!({"kubeclaw/user_message": "  \u{200B}\u{202E} \n"})),
        Some(json!({"kubeclaw/user_message": null})),
        Some(json!({"other": "x"})),
        None,
    ] {
        let err = on_attachment_is_error(meta.clone()).await;
        assert!(err.downcast_ref::<HookFailed>().is_none(), "{meta:?}");
        assert!(err.to_string().contains("isError"), "{err}");
    }
}

#[tokio::test]
async fn the_user_message_is_capped_at_300_characters() {
    let err = on_attachment_is_error(Some(
        json!({"kubeclaw/user_message": "\u{e9}".repeat(1000)}),
    ))
    .await;
    assert_eq!(
        err.downcast_ref::<HookFailed>()
            .unwrap()
            .user_message
            .chars()
            .count(),
        300
    );
}

/// A fail-open hook's isError never produces a user-visible message, whatever its `_meta` says.
#[tokio::test]
async fn a_fail_open_is_error_never_surfaces_a_user_message() {
    let (pool, _c, ctx, keyring) = setup("alice").await;
    let hook = "kubeclaw.on_turn_pre";
    seed_granted(&pool, &ctx, "rag", "http://rag.test/mcp", hook).await;
    let fake = FakeCapability::new(
        vec![],
        one_result(
            hook,
            CallResult {
                content: json!([]),
                is_error: true, structured_content: None,
            },
        ),
    )
    .with_meta(hook, json!({"kubeclaw/user_message": "hi"}));
    let deps = test_deps(pool, Arc::new(fake), keyring);
    let out = run_hooks(&deps, &ctx, HookKind::OnTurnPre, json!({}))
        .await
        .unwrap();
    assert_eq!(out[0].outcome, HookOutcome::IsError);
    assert!(injected_content(&out).is_empty());
}

/// A fail-open hook with an over-ceiling payload is skipped (never dialled, never fatal). Fail-open kinds carry one
/// fixed payload, so every capability is over together; per-capability sizing only differs for on_attachment, which
/// fails closed (see the_oversize_check_is_per_capability_payload).
#[tokio::test]
async fn a_fail_open_oversize_payload_is_skipped_not_fatal() {
    let (pool, _c, ctx, keyring) = setup("alice").await;
    let hook = "kubeclaw.on_turn_pre";
    seed_granted(&pool, &ctx, "a-ok", "http://ok.test/mcp", hook).await;
    seed_granted(&pool, &ctx, "b-big", "http://big.test/mcp", hook).await;
    let fake = Arc::new(FakeCapability::new(
        vec![],
        one_result(hook, ok_result("x")),
    ));
    let deps = test_deps(pool, fake.clone(), keyring);
    let huge = json!({"data": "x".repeat(MAX_INLINE_CONTENT_BYTES + 1)});
    let out = run_hooks(&deps, &ctx, HookKind::OnTurnPre, huge)
        .await
        .unwrap();
    assert!(out.is_empty());
    assert!(fake.calls().is_empty());
}

// ---- on_turn_pre arguments (turn_kind, first_turn, opt-in text) ----

mod turn_pre_args {
    use super::*;
    use kubeclaw_coordinator::llm::StreamEvent;
    use kubeclaw_coordinator::turn::{run_turn, TurnKind};
    use std::sync::Mutex;

    const HOOK: &str = "kubeclaw/on_turn_pre";

    fn reply() -> Vec<StreamEvent> {
        vec![
            StreamEvent::usage(10, None),
            StreamEvent::TextDelta("ok".to_string()),
            StreamEvent::End {
                stop_reason: "end_turn".into(),
            },
        ]
    }

    /// One principal on `chan-a` with the named capabilities granted, each declaring `on_turn_pre`, and `include_text`
    /// opted in for the names in `with_text`.
    async fn world(
        pool: &PgPool,
        caps: &[&str],
        with_text: &[&str],
    ) -> (PrincipalId, kubeclaw_coordinator::ids::ConversationId) {
        let principal = insert_user(pool, "alice").await;
        insert_channel(pool, "chan-a").await;
        for name in caps {
            seed_capability(pool, name, &format!("http://{name}.test/mcp"), &[HOOK]).await;
            grant(pool, &principal, "chan-a", &format!("capability:{name}")).await;
            if with_text.contains(name) {
                set_hook_config(pool, name, json!({HOOK: {"include_text": true}})).await;
            }
        }
        let conv = load_or_create_conversation(pool, "chan-a", "thread-1")
            .await
            .unwrap();
        (principal, conv)
    }

    fn deps_for(pool: &PgPool, fake: Arc<FakeCapability>, replies: usize) -> TurnDeps {
        let mut d = test_deps(pool.clone(), fake, KeyRing::generate("test"));
        d.llm = Arc::new(FakeLlm::scripted((0..replies).map(|_| reply()).collect()));
        d
    }

    fn ctx(
        conv: kubeclaw_coordinator::ids::ConversationId,
        p: PrincipalId,
        kind: TurnKind,
        n: u32,
    ) -> TurnContext {
        let mut c = test_ctx(conv, p, "chan-a");
        c.kind = kind;
        c.turn_id = TurnId(format!("t-{n}"));
        c
    }

    async fn run(deps: &TurnDeps, ctx: TurnContext, text: &str) {
        run_turn(deps, ctx, Some(text.to_string()), Vec::new())
            .await
            .expect("run_turn");
    }

    fn args_of(fake: &FakeCapability, endpoint: &str) -> Vec<serde_json::Value> {
        fake.arguments()
            .into_iter()
            .filter(|(e, _)| e == endpoint)
            .map(|(_, a)| a)
            .collect()
    }

    fn fake() -> Arc<FakeCapability> {
        working_capability(HOOK)
    }

    #[tokio::test]
    async fn first_inbound_turn_then_a_later_one_without_text_when_not_opted_in() {
        let (pool, _c) = test_pool().await;
        let (p, conv) = world(&pool, &["rag"], &[]).await;
        let fake = fake();
        let deps = deps_for(&pool, fake.clone(), 2);
        run(&deps, ctx(conv, p, TurnKind::Inbound, 1), "hello").await;
        run(&deps, ctx(conv, p, TurnKind::Inbound, 2), "again").await;
        assert_eq!(
            args_of(&fake, "http://rag.test/mcp"),
            vec![
                json!({"turn_kind": "inbound", "first_turn": true}),
                json!({"turn_kind": "inbound", "first_turn": false}),
            ],
            "the user row exists before first_turn is computed; no text without the opt-in"
        );
    }

    #[tokio::test]
    async fn only_the_opted_in_row_gets_text_when_two_rows_share_a_turn() {
        let (pool, _c) = test_pool().await;
        let (p, conv) = world(&pool, &["aaa", "zzz"], &["aaa"]).await;
        let fake = fake();
        let deps = deps_for(&pool, fake.clone(), 1);
        run(&deps, ctx(conv, p, TurnKind::Inbound, 1), "secret words").await;
        assert_eq!(
            args_of(&fake, "http://aaa.test/mcp"),
            vec![json!({"turn_kind": "inbound", "first_turn": true, "text": "secret words"})]
        );
        assert_eq!(
            args_of(&fake, "http://zzz.test/mcp"),
            vec![json!({"turn_kind": "inbound", "first_turn": true})],
            "a row without include_text never sees the text"
        );
    }

    #[tokio::test]
    async fn an_empty_inbound_text_is_sent_as_an_empty_string() {
        let (pool, _c) = test_pool().await;
        let (p, conv) = world(&pool, &["rag"], &["rag"]).await;
        let fake = fake();
        let deps = deps_for(&pool, fake.clone(), 1);
        run(&deps, ctx(conv, p, TurnKind::Inbound, 1), "").await;
        assert_eq!(
            args_of(&fake, "http://rag.test/mcp"),
            vec![json!({"turn_kind": "inbound", "first_turn": true, "text": ""})]
        );
    }

    #[tokio::test]
    async fn a_scheduled_turn_reports_its_kind_and_the_payload_as_text() {
        // Built directly (kind: Scheduled, user_message = the payload), the shape `schedule::run_scheduled` hands run_turn.
        let (pool, _c) = test_pool().await;
        let (p, conv) = world(&pool, &["rag"], &["rag"]).await;
        let fake = fake();
        let deps = deps_for(&pool, fake.clone(), 1);
        run(&deps, ctx(conv, p, TurnKind::Scheduled, 1), "daily digest").await;
        assert_eq!(
            args_of(&fake, "http://rag.test/mcp"),
            vec![json!({"turn_kind": "scheduled", "first_turn": true, "text": "daily digest"})]
        );
    }

    #[tokio::test]
    async fn a_task_result_turn_is_never_first_and_never_carries_text() {
        let (pool, _c) = test_pool().await;
        let (p, conv) = world(&pool, &["rag"], &["rag"]).await;
        let fake = fake();
        let deps = deps_for(&pool, fake.clone(), 1);
        // A fresh conversation WITH a user row: only the kind makes first_turn false and text absent.
        run(&deps, ctx(conv, p, TurnKind::TaskResult, 1), "result body").await;
        assert_eq!(
            args_of(&fake, "http://rag.test/mcp"),
            vec![json!({"turn_kind": "task_result", "first_turn": false})]
        );
        // And with no user message at all (the real follow-up shape).
        let deps2 = deps_for(&pool, fake.clone(), 1);
        run_turn(
            &deps2,
            ctx(conv, p, TurnKind::TaskResult, 2),
            None,
            Vec::new(),
        )
        .await
        .expect("run_turn");
        assert_eq!(
            args_of(&fake, "http://rag.test/mcp")[1],
            json!({"turn_kind": "task_result", "first_turn": false})
        );
    }

    #[derive(Clone, Default)]
    struct Logs(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Logs {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logs {
        type Writer = Logs;
        fn make_writer(&'a self) -> Logs {
            self.clone()
        }
    }
    fn capture() -> (Logs, tracing::subscriber::DefaultGuard) {
        let logs = Logs::default();
        let sub = tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .finish();
        let guard = tracing::subscriber::set_default(sub);
        (logs, guard)
    }
    fn text_of(l: &Logs) -> String {
        String::from_utf8_lossy(&l.0.lock().unwrap()).into_owned()
    }

    #[tokio::test]
    async fn an_oversized_text_skips_that_capability_warns_and_the_turn_completes() {
        let (pool, _c) = test_pool().await;
        let (p, conv) = world(&pool, &["rag"], &["rag"]).await;
        let fake = fake();
        let deps = deps_for(&pool, fake.clone(), 1);
        let (logs, _g) = capture();
        let big = "x".repeat(MAX_INLINE_CONTENT_BYTES + 1);
        run(&deps, ctx(conv, p, TurnKind::Inbound, 1), &big).await;
        assert!(
            args_of(&fake, "http://rag.test/mcp").is_empty(),
            "the over-ceiling payload is never sent"
        );
        let out = text_of(&logs);
        assert!(
            out.contains("WARN") && out.contains("'rag'"),
            "a WARN names the capability: {out}"
        );
    }

    #[tokio::test]
    async fn a_failing_on_turn_pre_hook_warns_naming_the_capability_and_the_turn_completes() {
        let (pool, _c) = test_pool().await;
        let (p, conv) = world(&pool, &["rag"], &[]).await;
        let deps = deps_for(&pool, erroring_capability(), 1);
        let (logs, _g) = capture();
        run(&deps, ctx(conv, p, TurnKind::Inbound, 1), "hi").await;
        let out = text_of(&logs);
        assert!(
            out.contains("WARN") && out.contains("'rag'"),
            "a WARN names the capability: {out}"
        );
    }
}

// ---- on_turn_post arguments (turn_kind, outcome, opt-in text and reply) ----

mod turn_post_args {
    use super::*;
    use kubeclaw_coordinator::llm::StreamEvent;
    use kubeclaw_coordinator::turn::control::{Admission, Canceller, Owner, SlotKey};
    use kubeclaw_coordinator::turn::{run_turn, TurnKind};
    use std::sync::Mutex;

    const HOOK: &str = "kubeclaw/on_turn_post";

    fn reply() -> Vec<StreamEvent> {
        vec![
            StreamEvent::usage(10, None),
            StreamEvent::TextDelta("ok".to_string()),
            StreamEvent::End {
                stop_reason: "end_turn".into(),
            },
        ]
    }

    /// One principal on `chan-a` with each `(name, hook_config)` capability granted and declaring `on_turn_post`.
    async fn world(
        pool: &PgPool,
        caps: &[(&str, Option<serde_json::Value>)],
    ) -> (PrincipalId, kubeclaw_coordinator::ids::ConversationId) {
        let principal = insert_user(pool, "alice").await;
        insert_channel(pool, "chan-a").await;
        for (name, cfg) in caps {
            seed_capability(pool, name, &format!("http://{name}.test/mcp"), &[HOOK]).await;
            grant(pool, &principal, "chan-a", &format!("capability:{name}")).await;
            if let Some(cfg) = cfg {
                set_hook_config(pool, name, cfg.clone()).await;
            }
        }
        let conv = load_or_create_conversation(pool, "chan-a", "thread-1")
            .await
            .unwrap();
        (principal, conv)
    }

    fn opted_in() -> Option<serde_json::Value> {
        Some(json!({HOOK: {"include_text": true}}))
    }

    fn deps_for(pool: &PgPool, fake: Arc<FakeCapability>, replies: usize) -> TurnDeps {
        let mut d = test_deps(pool.clone(), fake, KeyRing::generate("test"));
        d.llm = Arc::new(FakeLlm::scripted((0..replies).map(|_| reply()).collect()));
        d
    }

    fn ctx(
        conv: kubeclaw_coordinator::ids::ConversationId,
        p: PrincipalId,
        kind: TurnKind,
    ) -> TurnContext {
        let mut c = test_ctx(conv, p, "chan-a");
        c.kind = kind;
        c
    }

    fn args_of(fake: &FakeCapability, endpoint: &str) -> Vec<serde_json::Value> {
        fake.arguments()
            .into_iter()
            .filter(|(e, _)| e == endpoint)
            .map(|(_, a)| a)
            .collect()
    }

    #[tokio::test]
    async fn only_the_opted_in_row_gets_text_and_reply_on_a_completed_turn() {
        let (pool, _c) = test_pool().await;
        let (p, conv) = world(
            &pool,
            &[
                ("aaa", opted_in()),
                ("bbb", None),
                // Opted in on on_turn_pre only: says nothing about on_turn_post.
                (
                    "ccc",
                    Some(json!({"kubeclaw/on_turn_pre": {"include_text": true}})),
                ),
            ],
        )
        .await;
        let fake = working_capability(HOOK);
        let deps = deps_for(&pool, fake.clone(), 1);
        run_turn(
            &deps,
            ctx(conv, p, TurnKind::Inbound),
            Some("question".into()),
            Vec::new(),
        )
        .await
        .expect("run_turn");
        assert_eq!(
            args_of(&fake, "http://aaa.test/mcp"),
            vec![
                json!({"turn_kind": "inbound", "outcome": "completed", "text": "question", "reply": "ok"})
            ]
        );
        let bare = json!({"turn_kind": "inbound", "outcome": "completed"});
        assert_eq!(args_of(&fake, "http://bbb.test/mcp"), vec![bare.clone()]);
        assert_eq!(args_of(&fake, "http://ccc.test/mcp"), vec![bare]);
    }

    #[tokio::test]
    async fn a_task_result_turn_carries_a_reply_but_no_text() {
        let (pool, _c) = test_pool().await;
        let (p, conv) = world(&pool, &[("rag", opted_in())]).await;
        let fake = working_capability(HOOK);
        let deps = deps_for(&pool, fake.clone(), 1);
        run_turn(
            &deps,
            ctx(conv, p, TurnKind::TaskResult),
            Some("result body".into()),
            Vec::new(),
        )
        .await
        .expect("run_turn");
        assert_eq!(
            args_of(&fake, "http://rag.test/mcp"),
            vec![json!({"turn_kind": "task_result", "outcome": "completed", "reply": "ok"})]
        );
    }

    #[tokio::test]
    async fn a_provider_error_is_failed_with_no_reply() {
        let (pool, _c) = test_pool().await;
        let (p, conv) = world(&pool, &[("rag", opted_in())]).await;
        let fake = working_capability(HOOK);
        // No scripted reply: the fake LLM's loud Err is the turn's failure.
        let deps = deps_for(&pool, fake.clone(), 0);
        run_turn(
            &deps,
            ctx(conv, p, TurnKind::Inbound),
            Some("hi".into()),
            Vec::new(),
        )
        .await
        .expect("run_turn");
        assert_eq!(
            args_of(&fake, "http://rag.test/mcp"),
            vec![json!({"turn_kind": "inbound", "outcome": "failed", "text": "hi"})]
        );
    }

    #[tokio::test]
    async fn a_cancelled_turn_is_cancelled_with_no_reply() {
        let (pool, _c) = test_pool().await;
        let (p, conv) = world(&pool, &[("rag", opted_in())]).await;
        let fake = working_capability(HOOK);
        let deps = deps_for(&pool, fake.clone(), 1);
        let c = ctx(conv, p, TurnKind::Inbound);
        // A turn is only cancellable while it holds a slot; a cancel recorded before the end is always honoured.
        let _slot = deps
            .turn_control
            .try_start(
                SlotKey::new("chan-a", "thread-1"),
                Admission {
                    turn_id: c.turn_id.0.clone(),
                    owner: Owner::new(p, ""),
                    idempotency_key: None,
                },
            )
            .expect("idle");
        deps.turn_control
            .cancel_turn(&c.turn_id.0, Canceller::Principal(p));
        run_turn(&deps, c, Some("hi".into()), Vec::new())
            .await
            .expect("run_turn");
        assert_eq!(
            args_of(&fake, "http://rag.test/mcp"),
            vec![json!({"turn_kind": "inbound", "outcome": "cancelled", "text": "hi"})]
        );
    }

    #[derive(Clone, Default)]
    struct Logs(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Logs {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logs {
        type Writer = Logs;
        fn make_writer(&'a self) -> Logs {
            self.clone()
        }
    }

    #[tokio::test]
    async fn an_oversized_text_skips_the_post_call_warns_and_the_turn_is_unchanged() {
        let (pool, _c) = test_pool().await;
        let (p, conv) = world(&pool, &[("rag", opted_in()), ("zzz", None)]).await;
        let fake = working_capability(HOOK);
        let deps = deps_for(&pool, fake.clone(), 1);
        let logs = Logs::default();
        let sub = tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .finish();
        let _g = tracing::subscriber::set_default(sub);
        let big = "x".repeat(MAX_INLINE_CONTENT_BYTES + 1);
        let out = run_turn(
            &deps,
            ctx(conv, p, TurnKind::Inbound),
            Some(big),
            Vec::new(),
        )
        .await
        .expect("run_turn");
        assert!(
            matches!(out, RouteOutcome::Delivered),
            "the turn's outcome is unchanged"
        );
        assert!(
            args_of(&fake, "http://rag.test/mcp").is_empty(),
            "the over-ceiling call is never made"
        );
        assert_eq!(
            args_of(&fake, "http://zzz.test/mcp"),
            vec![json!({"turn_kind": "inbound", "outcome": "completed"})],
            "a capability that did not opt in is not affected"
        );
        let text = String::from_utf8_lossy(&logs.0.lock().unwrap()).into_owned();
        assert!(
            text.contains("WARN") && text.contains("'rag'"),
            "a WARN names the capability: {text}"
        );
    }
}

// ---- guard hooks (spec 3.3-3.4, 5, 8): on_turn_pre verdicts, per-row policy, audit ----

fn answer(content: serde_json::Value, is_error: bool) -> CallResult {
    CallResult { content, is_error, structured_content: None }
}

async fn guard_audit_rows(
    pool: &PgPool,
) -> Vec<(
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
)> {
    sqlx::query_as("SELECT resource, verb, verdict, reason, turn_id, via FROM authz_audit WHERE resource LIKE 'guard:%' ORDER BY id")
        .fetch_all(pool).await.unwrap()
}

/// Seeds `guard_a`/`guard_b`-style capabilities that all declare `kubeclaw.on_turn_pre`, granted to alice on chan-g.
async fn pre_world(names: &[&str]) -> (PgPool, kubeclaw_test_support::Guard, TurnContext) {
    let (pool, g) = test_pool().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, "chan-g").await;
    for n in names {
        seed_capability(
            &pool,
            n,
            &format!("http://{n}.test/mcp"),
            &["kubeclaw.on_turn_pre"],
        )
        .await;
        grant(&pool, &alice, "chan-g", &format!("capability:{n}")).await;
    }
    let conv = load_or_create_conversation(&pool, "chan-g", "thread-1")
        .await
        .unwrap();
    let ctx = test_ctx(conv, alice, "chan-g");
    (pool, g, ctx)
}

// Tests (each states its mutation target in a comment as the file's other tests do).
#[tokio::test]
async fn on_turn_pre_deny_is_honoured_under_both_policies_and_audited() {
    for policy in ["open", "closed"] {
        let (pool, _g, ctx) = pre_world(&["ga"]).await;
        set_hook_config(
            &pool,
            "ga",
            json!({"kubeclaw.on_turn_pre": {"on_error": policy}}),
        )
        .await;
        let fake = Arc::new(FakeCapability::new(vec![], HashMap::from([("kubeclaw.on_turn_pre".to_string(), answer(json!([]), true))]))
            .with_meta("kubeclaw.on_turn_pre", json!({"kubeclaw/verdict": "deny", "kubeclaw/user_message": "  not\u{202e} today "})));
        let deps = test_deps(pool.clone(), fake, KeyRing::generate("t"));
        let err = run_turn_pre_hooks(
            &deps,
            &ctx,
            json!({"turn_kind": "inbound", "first_turn": true}),
            Some("hi".into()),
        )
        .await
        .unwrap_err();
        let denied = err
            .downcast_ref::<GuardDenied>()
            .unwrap_or_else(|| panic!("{policy}: {err:?}"));
        assert_eq!(denied.wire_text(), "ga: not today", "{policy}");
        let rows = guard_audit_rows(&pool).await;
        assert_eq!(
            rows,
            vec![(
                "guard:ga".into(),
                "invoke".into(),
                "deny".into(),
                "turn_denied".into(),
                Some("t-1".into()),
                Some("channel:chan-g".into())
            )],
            "{policy}"
        );
    }
}

#[tokio::test]
async fn on_turn_pre_closed_failure_ends_the_turn_open_failure_continues_and_replace_is_a_failure()
{
    // erroring capability = transport error
    for (cfg, replace, expect_err) in [
        (
            json!({"kubeclaw.on_turn_pre": {"on_error": "closed"}}),
            false,
            true,
        ),
        (json!({}), false, false), // default open
        (
            json!({"kubeclaw.on_turn_pre": {"on_error": "open"}}),
            false,
            false,
        ),
        (
            json!({"kubeclaw.on_turn_pre": {"on_error": "closed"}}),
            true,
            true,
        ), // verdict replace is a Failure
        (
            json!({"kubeclaw.on_turn_pre": {"on_error": "open"}}),
            true,
            false,
        ),
    ] {
        let (pool, _g, ctx) = pre_world(&["ga"]).await;
        set_hook_config(&pool, "ga", cfg.clone()).await;
        let fake: Arc<FakeCapability> = if replace {
            Arc::new(
                FakeCapability::new(
                    vec![],
                    HashMap::from([(
                        "kubeclaw.on_turn_pre".to_string(),
                        answer(json!([{"type":"text","text":"[r]"}]), false),
                    )]),
                )
                .with_meta(
                    "kubeclaw.on_turn_pre",
                    json!({"kubeclaw/verdict": "replace"}),
                ),
            )
        } else {
            erroring_capability()
        };
        let deps = test_deps(pool.clone(), fake, KeyRing::generate("t"));
        let r = run_turn_pre_hooks(
            &deps,
            &ctx,
            json!({"turn_kind": "inbound", "first_turn": true}),
            None,
        )
        .await;
        match (r, expect_err) {
            (Err(e), true) => {
                let f = e
                    .downcast_ref::<kubeclaw_coordinator::turn::hooks::HookFailed>()
                    .expect("HookFailed");
                assert_eq!(f.wire_text(), "ga: guard unavailable", "{cfg}");
                assert_eq!(guard_audit_rows(&pool).await[0].3, "turn_guard_failed");
            }
            (Ok(records), false) => {
                assert_eq!(records.len(), 1, "{cfg}");
                assert!(
                    injected_content(&records).is_empty(),
                    "a failed guard contributes no context"
                );
                assert!(
                    guard_audit_rows(&pool).await.is_empty(),
                    "open failure writes no row: {cfg}"
                );
            }
            (other, _) => panic!("{cfg} replace={replace}: {other:?}"),
        }
    }
}

#[tokio::test]
async fn on_turn_pre_guards_are_examined_in_name_order_and_a_deny_outranks_a_closed_failure() {
    // seeded in the opposite order of their names
    let (pool, _g, ctx) = pre_world(&["gz", "gb", "ga"]).await;
    for n in ["ga", "gz"] {
        set_hook_config(
            &pool,
            n,
            json!({"kubeclaw.on_turn_pre": {"on_error": "closed"}}),
        )
        .await;
    }
    // ga: transport error (no canned result at its endpoint); gb and gz: deny with different messages
    let deny = |m: &str| {
        (
            answer(json!([]), false),
            Some(json!({"kubeclaw/verdict": "deny", "kubeclaw/user_message": m})),
        )
    };
    let (r1, m1) = deny("from gb");
    let (r2, m2) = deny("from gz");
    let fake = Arc::new(
        FakeCapability::new(vec![], HashMap::new())
            .with_endpoint_answer("http://gb.test/mcp", "kubeclaw.on_turn_pre", r1, m1)
            .with_endpoint_answer("http://gz.test/mcp", "kubeclaw.on_turn_pre", r2, m2),
    );
    let deps = test_deps(pool.clone(), fake.clone(), KeyRing::generate("t"));
    let err = run_turn_pre_hooks(
        &deps,
        &ctx,
        json!({"turn_kind": "inbound", "first_turn": true}),
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(
        err.downcast_ref::<GuardDenied>().unwrap().wire_text(),
        "gb: from gb",
        "first denier by NAME, not registration order"
    );
    assert_eq!(
        fake.calls().len(),
        3,
        "a veto does not cancel peers: all three were in flight"
    );
    let reasons: Vec<(String, String)> = guard_audit_rows(&pool)
        .await
        .into_iter()
        .map(|r| (r.0, r.3))
        .collect();
    assert_eq!(
        reasons,
        vec![
            ("guard:ga".into(), "turn_guard_failed".into()),
            ("guard:gb".into(), "turn_denied".into()),
            ("guard:gz".into(), "turn_denied".into()),
        ]
    );
}

#[tokio::test]
async fn a_guard_for_an_ungranted_principal_is_not_called_and_cannot_deny() {
    let (pool, _g) = test_pool().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, "chan-g").await;
    seed_capability(&pool, "ga", "http://ga.test/mcp", &["kubeclaw.on_turn_pre"]).await; // NO grant
    let conv = load_or_create_conversation(&pool, "chan-g", "thread-1")
        .await
        .unwrap();
    let ctx = test_ctx(conv, alice, "chan-g");
    let fake = Arc::new(
        FakeCapability::new(vec![], HashMap::new()).with_endpoint_answer(
            "http://ga.test/mcp",
            "kubeclaw.on_turn_pre",
            answer(json!([]), false),
            Some(json!({"kubeclaw/verdict": "deny"})),
        ),
    );
    let deps = test_deps(pool.clone(), fake.clone(), KeyRing::generate("t"));
    let records = run_turn_pre_hooks(
        &deps,
        &ctx,
        json!({"turn_kind": "inbound", "first_turn": true}),
        Some("x".into()),
    )
    .await
    .unwrap();
    assert!(records.is_empty() && fake.calls().is_empty());
    assert!(guard_audit_rows(&pool).await.is_empty());
}

#[tokio::test]
async fn a_verdict_on_on_attachment_and_on_turn_post_changes_nothing() {
    // spec 3.3: on these hooks a verdict is ignored (logged at debug); existing behaviour is unchanged
    let (pool, _g, ctx) = pre_world(&["ga"]).await;
    sqlx::query("UPDATE capability_manifest SET hooks = $2 WHERE name = $1")
        .bind("ga")
        .bind(vec![
            "kubeclaw.on_attachment".to_string(),
            "kubeclaw.on_turn_post".to_string(),
        ])
        .execute(&pool)
        .await
        .unwrap();
    let atts = vec![AttachmentDescriptor {
        mime: "image/png".into(),
        block: json!({"type": "image", "data": "AA==", "mimeType": "image/png", "index": 0}),
        large: false,
    }];
    let with = |is_error: bool, verdict: &str| {
        Arc::new(
            FakeCapability::new(vec![], HashMap::new())
                .with_endpoint_answer(
                    "http://ga.test/mcp",
                    "kubeclaw.on_attachment",
                    CallResult {
                        content: json!([{"type":"text","text":"ctx"}]),
                        is_error, structured_content: None,
                    },
                    Some(json!({"kubeclaw/verdict": verdict})),
                )
                .with_endpoint_answer(
                    "http://ga.test/mcp",
                    "kubeclaw.on_turn_post",
                    CallResult {
                        content: json!([]),
                        is_error: false, structured_content: None,
                    },
                    Some(json!({"kubeclaw/verdict": verdict})),
                ),
        )
    };
    // Ok + deny on on_attachment: still a success contributing its text (no veto)
    let deps = test_deps(pool.clone(), with(false, "deny"), KeyRing::generate("t"));
    let recs = run_attachment_hooks(&deps, &ctx, &atts)
        .await
        .expect("a verdict on on_attachment is ignored");
    assert_eq!(injected_content(&recs).len(), 1);
    // isError + deny on on_attachment: still fails closed (the verdict does not rescue or change it)
    let deps = test_deps(pool.clone(), with(true, "deny"), KeyRing::generate("t"));
    assert!(run_attachment_hooks(&deps, &ctx, &atts).await.is_err());
    // on_turn_post with a replace verdict: result discarded as ever, no error, no audit row
    let deps = test_deps(pool.clone(), with(false, "replace"), KeyRing::generate("t"));
    run_turn_post_hooks(
        &deps,
        &ctx,
        json!({"turn_kind": "inbound", "outcome": "completed"}),
        None,
        None,
        None,
    )
    .await
    .expect("ignored");
    assert!(guard_audit_rows(&pool).await.is_empty());
}

#[tokio::test]
async fn an_oversize_on_turn_pre_payload_follows_the_rows_policy() {
    // include_text row + a text over 8 MiB: a CLOSED row becomes a NotCalled record (ends the turn); an OPEN row is warned and skipped, no record
    for (policy, ends) in [("closed", true), ("open", false)] {
        let (pool, _g, ctx) = pre_world(&["ga"]).await;
        set_hook_config(
            &pool,
            "ga",
            json!({"kubeclaw.on_turn_pre": {"on_error": policy, "include_text": true}}),
        )
        .await;
        let deps = test_deps(
            pool.clone(),
            working_capability("kubeclaw.on_turn_pre"),
            KeyRing::generate("t"),
        );
        let big = "x".repeat(MAX_INLINE_CONTENT_BYTES + 1);
        let r = run_turn_pre_hooks(
            &deps,
            &ctx,
            json!({"turn_kind": "inbound", "first_turn": true}),
            Some(big),
        )
        .await;
        assert_eq!(r.is_err(), ends, "{policy}");
        let rows = guard_audit_rows(&pool).await;
        if ends {
            let f = r
                .unwrap_err()
                .downcast::<HookFailed>()
                .unwrap_or_else(|e| panic!("{policy}: {e:?}"));
            assert!(f.guard, "{policy}");
            assert_eq!(f.wire_text(), "ga: guard unavailable");
            assert_eq!(rows.len(), 1, "{policy}");
            assert_eq!(rows[0].3, "turn_guard_failed");
        } else {
            assert!(
                r.unwrap().is_empty(),
                "an open row is skipped without a record"
            );
            assert!(rows.is_empty(), "open failure writes no row");
        }
    }
}

#[tokio::test]
async fn the_guard_audit_write_is_best_effort_and_never_alters_the_verdict() {
    let log = common::shared_log_buf(); // process-wide capturing subscriber (tests/common/mod.rs); add `mod common;` at the top of this file
    let (pool, _g, ctx) = pre_world(&["ga"]).await;
    // make ONLY guard rows fail to insert (other authz_audit writers, e.g. authorize(), keep working)
    sqlx::query(
        "ALTER TABLE authz_audit ADD CONSTRAINT no_guard_rows CHECK (resource NOT LIKE 'guard:%')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let fake = Arc::new(
        FakeCapability::new(vec![], HashMap::new()).with_endpoint_answer(
            "http://ga.test/mcp",
            "kubeclaw.on_turn_pre",
            answer(json!([]), false),
            Some(json!({"kubeclaw/verdict": "deny", "kubeclaw/user_message": "TOP-SECRET-MSG"})),
        ),
    );
    let deps = test_deps(pool.clone(), fake, KeyRing::generate("t"));
    let err = run_turn_pre_hooks(
        &deps,
        &ctx,
        json!({"turn_kind": "inbound", "first_turn": true}),
        Some("TOP-SECRET-TEXT".into()),
    )
    .await
    .unwrap_err();
    assert!(
        err.downcast_ref::<GuardDenied>().is_some(),
        "the veto stands although the audit insert failed"
    );
    // The global subscriber logs INFO and above only, so this covers that range; enough, as guard content is never logged above debug.
    let logs = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
    assert!(
        logs.lines()
            .any(|l| l.contains("ERROR") && l.contains("guard audit insert failed")),
        "{logs}"
    );
    assert!(
        !logs.contains("TOP-SECRET-MSG") && !logs.contains("TOP-SECRET-TEXT"),
        "no capability-authored or user text above debug"
    );
}
