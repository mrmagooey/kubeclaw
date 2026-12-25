//! Task 3 (docs/specs/2026-09-27-v2-attachments.md A5, A6, A8, A9, A10):
//! attachments threaded through a real turn against a real Postgres, a
//! FakeLlm, and a FakeCapability.
//!
//! Fixture conventions (policy, `TurnDeps`, `TurnContext`, capability
//! seeding) copied from `capability_hooks.rs` -- the only other test file
//! in this crate that already exercises `HookKind::OnAttachment` against a
//! real `SqlPolicyEngine` and a `FakeCapability`.

#![allow(dead_code, unused_imports)]
use futures::stream;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use kubeclaw_broker::KeyRing;
use kubeclaw_coordinator::ids::TurnId;
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
use kubeclaw_coordinator::llm::{CompletionRequest, CompletionStream, FakeLlm, StreamEvent};
use kubeclaw_coordinator::turn::{
    run_turn, AttachmentNotOwned, AudioTranscriptionUnavailable, OutboundSink, TurnContext,
    TurnDeps, TURN_ERROR_MESSAGE,
};
use kubeclaw_coordinator::{CallResult, FakeCapability, RouteOutcome};
use kubeclaw_proto::channel::AttachmentRef;
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::PrincipalId;
use sqlx::PgPool;
use uuid::Uuid;

// ---------- fixtures (this repo's convention: per-test-file, not shared;
// copied from capability_hooks.rs) ----------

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

async fn insert_tool(pool: &PgPool, name: &str, needs_workspace: bool) {
    sqlx::query(
        "INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace) \
         VALUES ($1, $2, $3, '{}'::jsonb, '{}', '{}'::jsonb, 30, $4)",
    )
    .bind(name)
    .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
    .bind(format!("test tool {name}"))
    .bind(needs_workspace)
    .execute(pool)
    .await
    .expect("insert tool_manifest");
}

fn test_ctx(
    conversation: kubeclaw_coordinator::ids::ConversationId,
    principal: PrincipalId,
    channel_instance: &str,
    turn_id: &str,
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
        turn_id: TurnId(turn_id.to_string()),
    }
}

/// Records `send_end`'s arguments so a test can assert on the turn's
/// terminal outcome without a live channel connection -- same role
/// `turn_loop.rs`'s own `RecordingSink` plays, trimmed to just the one
/// field this file's assertions need.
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

fn test_deps(
    pool: PgPool,
    llm: Arc<FakeLlm>,
    capabilities: Arc<dyn kubeclaw_coordinator::CapabilityClient>,
    keyring: Option<KeyRing>,
    sink: Arc<RecordingSink>,
) -> TurnDeps {
    test_deps_with_window(pool, llm, capabilities, keyring, sink, 200_000)
}

/// (fix round 3) Sibling to `test_deps` with a caller-chosen
/// `context_window_tokens` -- the IRREDUCIBLE_ERROR regression test needs
/// a small window so an over-budget caption is reachable without an
/// enormous string.
fn test_deps_with_window(
    pool: PgPool,
    llm: Arc<FakeLlm>,
    capabilities: Arc<dyn kubeclaw_coordinator::CapabilityClient>,
    keyring: Option<KeyRing>,
    sink: Arc<RecordingSink>,
    context_window_tokens: u32,
) -> TurnDeps {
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
        policy: Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool)),
        llm,
        jobs: Arc::new(FakeJobRunner::new(HashMap::new())),
        outbound: sink,
        builtins: vec![],
        capabilities,
        keyring,
        capability_token_ttl: std::time::Duration::from_secs(60),
        identity_token_max_bytes:
            kubeclaw_coordinator::principal_claims::DEFAULT_IDENTITY_TOKEN_MAX_BYTES,
        model: "test-model".to_string(),
        context_window_tokens,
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

fn attachment_ref(sha256: &str, mime: &str, size: u64) -> AttachmentRef {
    AttachmentRef {
        uri: format!("blob:sha256:{sha256}"),
        name: String::new(),
        mime: mime.to_string(),
        size,
        sha256: sha256.to_string(),
    }
}

fn text_reply(text: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta(text.to_string()),
        StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]
}

fn no_capabilities() -> Arc<dyn kubeclaw_coordinator::CapabilityClient> {
    Arc::new(FakeCapability::new(vec![], HashMap::new()))
}

// ---------- tests ----------

fn named_ref(sha: &str, name: &str) -> AttachmentRef {
    AttachmentRef {
        name: name.to_string(),
        ..attachment_ref(sha, "image/png", 3)
    }
}

#[tokio::test]
async fn hostile_inbound_name_is_stored_sanitised_and_the_model_and_history_see_it() {
    let (pool, _c) = test_pool().await;
    let principal = insert_user(&pool, "alice").await;
    insert_channel(&pool, "chan-a").await;
    let conv = load_or_create_conversation(&pool, "chan-a", "thread-1")
        .await
        .unwrap();
    let cases: Vec<(String, Option<String>)> = vec![
        ("../../etc/passwd".into(), Some("passwd".into())),
        ("C:\\x\\y.txt".into(), Some("y.txt".into())),
        ("evil\u{202e}fdp.png".into(), Some("evilfdp.png".into())),
        ("\u{0}\u{1}".into(), None),
        ("a".repeat(500), Some("a".repeat(200))),
    ];
    let llm = Arc::new(FakeLlm::scripted(
        (0..cases.len() + 1).map(|_| text_reply("ok")).collect(),
    ));
    let sink = Arc::new(RecordingSink::default());
    let deps = test_deps(pool.clone(), llm.clone(), no_capabilities(), None, sink);
    for (i, (hostile, _want)) in cases.iter().enumerate() {
        let sha = format!("{i:064x}");
        kubeclaw_store::attachment::insert_blob(&pool, "chan-a", &sha, "image/png", 3, b"abc")
            .await
            .unwrap();
        let ctx = test_ctx(conv, principal, "chan-a", &format!("t-{i}"));
        run_turn(
            &deps,
            ctx,
            Some("look".to_string()),
            vec![named_ref(&sha, hostile)],
        )
        .await
        .unwrap();
    }
    let rows: Vec<serde_json::Value> = sqlx::query_scalar(
        "SELECT content FROM message WHERE conversation_id = $1 AND role = 'user' ORDER BY id",
    )
    .bind(conv.0)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), cases.len());
    for (row, (hostile, want)) in rows.iter().zip(&cases) {
        let block = row
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["type"] == "kubeclaw_attachment")
            .expect("attachment block");
        assert_eq!(
            block["name"].as_str().map(str::to_string),
            *want,
            "{hostile:?}"
        );
    }
    run_turn(
        &deps,
        test_ctx(conv, principal, "chan-a", "t-last"),
        Some("again".to_string()),
        Vec::new(),
    )
    .await
    .unwrap();
    let wire = serde_json::to_string(&llm.requests().last().unwrap().messages).unwrap();
    assert!(
        wire.contains("[attachment att_000000000000: passwd, image/png, 3 bytes]"),
        "{wire}"
    );
    assert!(
        wire.contains("[attachment att_000000000000: image/png, 3 bytes]"),
        "the unnameable one keeps the plain form: {wire}"
    );
    for raw in ["etc/passwd", "\u{202e}"] {
        assert!(
            !wire.contains(raw),
            "no raw hostile text reaches the model: {raw:?}"
        );
    }
}

#[tokio::test]
async fn a_wire_name_never_overrides_the_stored_blob_row() {
    let (pool, _c) = test_pool().await;
    let principal = insert_user(&pool, "alice").await;
    insert_channel(&pool, "chan-a").await;
    let conv = load_or_create_conversation(&pool, "chan-a", "thread-1")
        .await
        .unwrap();
    let sha = "9".repeat(64);
    kubeclaw_store::attachment::insert_blob(&pool, "chan-a", &sha, "image/png", 3, b"abc")
        .await
        .unwrap();
    let llm = Arc::new(FakeLlm::scripted(vec![text_reply("ok")]));
    let deps = test_deps(
        pool.clone(),
        llm,
        no_capabilities(),
        None,
        Arc::new(RecordingSink::default()),
    );
    let mut r = named_ref(&sha, "x.png");
    r.mime = "application/pdf".into();
    r.size = 999;
    run_turn(
        &deps,
        test_ctx(conv, principal, "chan-a", "t-1"),
        Some("hi".to_string()),
        vec![r],
    )
    .await
    .unwrap();
    let content: serde_json::Value = sqlx::query_scalar(
        "SELECT content FROM message WHERE conversation_id = $1 AND role = 'user'",
    )
    .bind(conv.0)
    .fetch_one(&pool)
    .await
    .unwrap();
    let block = content
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["type"] == "kubeclaw_attachment")
        .unwrap()
        .clone();
    assert_eq!(
        (
            block["mime"].as_str(),
            block["size"].as_i64(),
            block["name"].as_str()
        ),
        (Some("image/png"), Some(3), Some("x.png"))
    );
}
