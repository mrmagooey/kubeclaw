//! Hooks at turn-loop steps 7 and 10 (M2b Task 5): reserved `kubeclaw/`
//! MCP tools a capability may declare, called by the coordinator at fixed
//! points and hidden from the model. `on_turn_pre`/`on_turn_post` fail
//! open (a RAG outage degrades the answer, architecture §6.3);
//! `on_attachment` fails closed (a silently empty transcription is worse
//! than an error). Hooks are hidden from the model but NOT outside RBAC.

use kubeclaw_broker::KeyRing;
use kubeclaw_coordinator::ids::TurnId;
use kubeclaw_coordinator::jobs::FakeJobRunner;
use kubeclaw_coordinator::llm::FakeLlm;
use kubeclaw_coordinator::turn::hooks::{run_hooks, HookKind, MAX_INLINE_CONTENT_BYTES};
use kubeclaw_coordinator::turn::{OutboundSink, TurnContext, TurnDeps};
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
        native_identity: None,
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
        live_turns: Default::default(),
        turn_control: Default::default(),
        oidc: None,
        admin_oidc_audience: None,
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
            is_error: false,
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
    assert!(out.is_empty(), "a failed hook contributes no context");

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
            user_services: Default::default()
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
                is_error: false,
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
