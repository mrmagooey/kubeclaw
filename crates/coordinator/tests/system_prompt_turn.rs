//! The operator system prompt on the turn (docs/specs/2026-10-20-v2-system-prompt-and-turn-pre-args.md
//! §3.1/§3.2): the instance's prompt, else the deployment default, rides every main-loop request as
//! `system`; the compaction request keeps its own `SUMMARIZE_SYSTEM_PROMPT` and never the channel's.

use kubeclaw_coordinator::ids::{ConversationId, TurnId};
use kubeclaw_coordinator::jobs::FakeJobRunner;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::turn::context::SUMMARIZE_SYSTEM_PROMPT;
use kubeclaw_coordinator::turn::system_prompt::default_system_prompt_from_env;
use kubeclaw_coordinator::turn::{run_turn, OutboundSink, TurnContext, TurnDeps};
use kubeclaw_coordinator::{FakeCapability, RouteOutcome};
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::PrincipalId;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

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

#[derive(Default)]
struct RecordingSink {
    ended: Mutex<Option<(String, Option<String>)>>,
}

#[async_trait::async_trait]
impl OutboundSink for RecordingSink {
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
        text: &str,
        error: Option<String>,
        _rich: kubeclaw_coordinator::turn::OutboundRich,
    ) -> anyhow::Result<RouteOutcome> {
        *self.ended.lock().unwrap() = Some((text.to_string(), error));
        Ok(RouteOutcome::Delivered)
    }
}

fn reply(text: &str, usage: u32) -> Vec<StreamEvent> {
    vec![
        StreamEvent::usage(usage, None),
        StreamEvent::TextDelta(text.to_string()),
        StreamEvent::End {
            stop_reason: "end_turn".into(),
        },
    ]
}

fn summary(text: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta(text.to_string()),
        StreamEvent::End {
            stop_reason: "end_turn".into(),
        },
    ]
}

/// Every `TurnDeps` field this file's tests never vary, at a 64_000-token
/// window (threshold 48_000) -- the brief's chosen size, small enough that
/// scripted `Usage` values cross it directly. Individual tests override
/// `jobs`/`keyring`/`capabilities` by mutating the returned struct (its
/// fields are all `pub`), rather than parameterising this constructor for
/// cases most tests never need.
fn deps_with(pool: &PgPool, llm: Arc<FakeLlm>, outbound: Arc<RecordingSink>) -> TurnDeps {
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
        policy: Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool.clone())),
        llm,
        jobs: Arc::new(FakeJobRunner::new(HashMap::new())),
        outbound,
        builtins: vec![],
        capabilities: Arc::new(FakeCapability::new(vec![], HashMap::new())),
        keyring: None,
        capability_token_ttl: Duration::from_secs(60),
        identity_token_max_bytes:
            kubeclaw_coordinator::principal_claims::DEFAULT_IDENTITY_TOKEN_MAX_BYTES,
        model: "test-model".to_string(),
        context_window_tokens: 64_000,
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

fn turn_ctx(
    conv: ConversationId,
    principal: PrincipalId,
    chan: &str,
    turn_id: &str,
) -> TurnContext {
    TurnContext {
        started_via: None,
        kind: kubeclaw_coordinator::turn::TurnKind::Inbound,
        native_identity: None,
        native_message_id: None,
        origin: Default::default(),
        conversation: conv,
        principal,
        channel_instance: chan.to_string(),
        conversation_ref: "thread-1".to_string(),
        turn_id: TurnId(turn_id.to_string()),
    }
}

async fn setup_conv(pool: &PgPool, chan: &str) -> (PrincipalId, ConversationId) {
    let principal = insert_user(pool, chan).await;
    insert_channel(pool, chan).await;
    let conv = load_or_create_conversation(pool, chan, "thread-1")
        .await
        .expect("load_or_create_conversation");
    (principal, conv)
}

async fn run(deps: &TurnDeps, ctx: TurnContext, user_message: &str) {
    tokio::time::timeout(
        Duration::from_secs(10),
        run_turn(deps, ctx, Some(user_message.to_string()), Vec::new()),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn itself must not error -- failures surface via send_end");
}

async fn summary_count(pool: &PgPool, conv: ConversationId) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM conversation_summary WHERE conversation_id = $1")
        .bind(conv.0)
        .fetch_one(pool)
        .await
        .expect("count conversation_summary")
}

async fn set_prompt(pool: &PgPool, chan: &str, prompt: &str) {
    sqlx::query("UPDATE channel_instance SET system_prompt = $2 WHERE id = $1")
        .bind(chan)
        .bind(prompt)
        .execute(pool)
        .await
        .expect("set system_prompt");
}

/// The `system` of every request the fake saw, in order.
fn systems(fake: &FakeLlm) -> Vec<Option<String>> {
    fake.requests().into_iter().map(|r| r.system).collect()
}

#[tokio::test]
async fn an_instance_prompt_is_sent_as_system_on_every_request() {
    let (pool, _c) = test_pool().await;
    let (p, conv) = setup_conv(&pool, "chan-a").await;
    set_prompt(&pool, "chan-a", "be terse").await;
    let fake = Arc::new(FakeLlm::scripted(vec![reply("a", 10), reply("b", 10)]));
    // A default exists too; the instance's wins.
    let mut deps = deps_with(&pool, fake.clone(), Arc::new(RecordingSink::default()));
    deps.default_system_prompt = Some("the default".to_string());
    run(&deps, turn_ctx(conv, p, "chan-a", "t-1"), "one").await;
    run(&deps, turn_ctx(conv, p, "chan-a", "t-2"), "two").await;
    assert_eq!(
        systems(&fake),
        vec![Some("be terse".to_string()), Some("be terse".to_string())]
    );
}

#[tokio::test]
async fn with_no_instance_prompt_the_deployment_default_is_sent() {
    let (pool, _c) = test_pool().await;
    let (p, conv) = setup_conv(&pool, "chan-a").await;
    let fake = Arc::new(FakeLlm::scripted(vec![reply("a", 10)]));
    let mut deps = deps_with(&pool, fake.clone(), Arc::new(RecordingSink::default()));
    deps.default_system_prompt = Some("the default".to_string());
    run(&deps, turn_ctx(conv, p, "chan-a", "t-1"), "one").await;
    assert_eq!(systems(&fake), vec![Some("the default".to_string())]);
}

#[tokio::test]
async fn with_neither_no_system_is_sent() {
    let (pool, _c) = test_pool().await;
    let (p, conv) = setup_conv(&pool, "chan-a").await;
    let fake = Arc::new(FakeLlm::scripted(vec![reply("a", 10)]));
    let deps = deps_with(&pool, fake.clone(), Arc::new(RecordingSink::default()));
    run(&deps, turn_ctx(conv, p, "chan-a", "t-1"), "one").await;
    assert_eq!(systems(&fake), vec![None]);
}

#[tokio::test]
async fn compaction_carries_only_its_own_prompt_and_the_main_call_keeps_the_channel_prompt() {
    let (pool, _c) = test_pool().await;
    let (p, conv) = setup_conv(&pool, "chan-a").await;
    set_prompt(&pool, "chan-a", "channel secret prompt").await;
    // Turn 1 reports 60_000 input tokens, over the 48_000 threshold: turn 2 compacts first.
    let fake = Arc::new(FakeLlm::scripted(vec![
        reply("a", 60_000),
        summary("SUMMARY: earlier"),
        reply("b", 10),
    ]));
    let deps = deps_with(&pool, fake.clone(), Arc::new(RecordingSink::default()));
    run(&deps, turn_ctx(conv, p, "chan-a", "t-1"), "one").await;
    run(&deps, turn_ctx(conv, p, "chan-a", "t-2"), "two").await;
    assert_eq!(summary_count(&pool, conv).await, 1, "turn 2 compacted");
    assert_eq!(
        systems(&fake),
        vec![
            Some("channel secret prompt".to_string()),
            Some(SUMMARIZE_SYSTEM_PROMPT.to_string()),
            Some("channel secret prompt".to_string()),
        ]
    );
}

#[test]
fn startup_refuses_an_oversized_default_and_reads_a_sane_one() {
    let env = |v: Option<String>| {
        move |k: &str| {
            (k == "KUBECLAW_DEFAULT_SYSTEM_PROMPT")
                .then(|| v.clone())
                .flatten()
        }
    };
    let err = default_system_prompt_from_env(env(Some("a".repeat(32769)))).unwrap_err();
    assert_eq!(
        err.to_string(),
        "KUBECLAW_DEFAULT_SYSTEM_PROMPT is longer than 32768 bytes"
    );
    assert_eq!(default_system_prompt_from_env(env(None)).unwrap(), None);
    assert_eq!(
        default_system_prompt_from_env(env(Some("  ".into()))).unwrap(),
        None
    );
    assert_eq!(
        default_system_prompt_from_env(env(Some("hello".into())))
            .unwrap()
            .as_deref(),
        Some("hello")
    );
}
