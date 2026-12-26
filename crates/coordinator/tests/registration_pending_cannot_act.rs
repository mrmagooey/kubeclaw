//! R11 sweep: a `"user".status = 'pending'` user (registration policy `approval` mode) can act nowhere.
//!
//! Classification of every status consumer (grep run 2026-10-27 against `crates/**/src`, re-run by Task 4):
//!
//! | Site | Test | Pending behaviour |
//! |---|---|---|
//! | `policy/src/sql.rs:338` `authorize` | `status = 'active'` | denied (fail closed) |
//! | `coordinator/src/turn/mod.rs:1837` `run_turn` | `status = 'active'` | `PrincipalDisabled` |
//! | `coordinator/src/channel/mod.rs` OIDC check | replaced by `registration::admit` | refused |
//! | `coordinator/src/auth/mod.rs` OIDC login | replaced by `registration::admit` | refused |
//! | `coordinator/src/auth/local.rs:98` | `(Some(id), true) if status == "active"` | generic failure |
//! | `coordinator/src/admin/mod.rs:863` session lookup | `status = 'active'` | 401 |
//! | `store/src/api_key.rs:199` | `u.status = 'active'` | `None` |
//! | `store/src/link_code.rs:290` | `status = 'active' AND kind = 'human'` | no match |
//! | `coordinator/src/identity_link.rs:301` | same | not eligible |
//! | `coordinator/src/secrets/chat.rs:435`, `secrets/resolve.rs:138` | `status = 'active'` | refused |
//! | `store/src/task.rs:941,963` | `NOT EXISTS .. status = 'active'` / `= 'active'` | job cancelled / not active |
//! | `store/src/conversation.rs:176,368` | `Some("active")` | `PrincipalInactive` / `OwnerInactive` |
//! | `coordinator/src/schedule/mod.rs:498` | `status = 'active'` | `Denied` |
//! | `coordinator/src/admin/conversation_routes.rs:179` | `status != "active"` | refused |
//! | `coordinator/src/gateway/mod.rs:743,785`, `gateway/exchange.rs:235,241` | `== "active"` / `!= "active"` (service principals; a pending row is always `kind = 'human'`) | refused if ever reached |
//! | `store/src/rbac.rs:354` last-admin count | `u.status = 'active'` | pending holders do not count (correct) |
//! | `store/src/principal_erase.rs:66`, `admin/user_routes.rs:378` | `!= "disabled"` => `NotDisabled` | unchanged by decision R11: a pending user must be rejected (disabled) before erase |
//! | `admin/validation.rs:625` | `Some("active") \| None`, `Some("disabled")`, `Some(other)` | pending falls into `other` (reports not active, never claims disabled) |
//! | `store/src/identity.rs:1484,1495` (`PrincipalAttributes.is_active`) | `status == "active"` | not active |
//! | `store/src/registry.rs:870` `workload_mapping` | returns the raw status | `exchange.rs` treats non-active as refused |
//!
//! The re-run found no negative "can act" test: every consumer is positive, so this file and its siblings are regression locks.
//! Each test below carries an active-user control so a refusal cannot be a fixture artefact.

mod common;

use kubeclaw_coordinator::ids::TurnId;
use kubeclaw_coordinator::jobs::FakeJobRunner;
use kubeclaw_coordinator::llm::FakeLlm;
use kubeclaw_coordinator::quota::ANONYMOUS_DENIED_MESSAGE;
use kubeclaw_coordinator::turn::{run_turn, OutboundSink, TurnContext, TurnDeps, TurnKind};
use kubeclaw_coordinator::{FakeCapability, RouteOutcome};
use kubeclaw_policy::{AuthzRequest, Decision, PolicyEngine, ResourceRef, SqlPolicyEngine, Verb};
use kubeclaw_store::conversation::{claim_or_load, load_or_create_conversation, Claimed};
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{grant_role, grant_role_verb, insert_local_user, insert_user};
use serde_json::Value;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

async fn set_status(pool: &PgPool, id: Uuid, status: &str) {
    sqlx::query(r#"UPDATE "user" SET status = $2 WHERE id = $1"#)
        .bind(id)
        .bind(status)
        .execute(pool)
        .await
        .unwrap();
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

fn turn_deps(pool: PgPool, llm: FakeLlm, sink: Arc<RecordingSink>) -> TurnDeps {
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
        llm: Arc::new(llm),
        jobs: Arc::new(FakeJobRunner::new(HashMap::new())),
        outbound: sink,
        builtins: vec![],
        capabilities: Arc::new(FakeCapability::new(vec![], HashMap::new())),
        keyring: None,
        capability_token_ttl: std::time::Duration::from_secs(60),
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


#[tokio::test]
async fn authorize_denies_a_pending_principal_that_holds_a_grant() {
    let (pool, _g) = test_pool().await;
    let u = insert_user(&pool, "p-authz", None, "active").await;
    grant_role(&pool, "user", &u.to_string(), "tool:echo").await;
    let engine = SqlPolicyEngine::new(pool.clone());
    let req = AuthzRequest {
        principal: PrincipalId(u),
        verb: Verb::Invoke,
        resource: ResourceRef("tool:echo".into()),
        channel: None,
        via: None,
        rationale: None,
        agent_run: None,
    };
    assert_eq!(engine.authorize(&req).await.unwrap(), Decision::Allow, "control: active + granted");
    set_status(&pool, u, "pending").await;
    assert!(matches!(engine.authorize(&req).await.unwrap(), Decision::Deny { .. }));
}

fn inbound_ctx(conv: kubeclaw_store::conversation::ConversationId, u: Uuid, turn: &str) -> TurnContext {
    TurnContext {
        started_via: None,
        kind: TurnKind::Inbound,
        native_identity: None,
        native_message_id: None,
        origin: Default::default(),
        conversation: conv,
        principal: PrincipalId(u),
        channel_instance: "chan-pending".into(),
        conversation_ref: "t1".into(),
        turn_id: TurnId(turn.into()),
    }
}

#[tokio::test]
async fn a_pending_principals_turn_is_refused_before_the_llm() {
    let (pool, _g) = test_pool().await;
    common::insert_channel(&pool, "chan-pending").await;
    let u = insert_user(&pool, "p-turn", None, "pending").await;
    let conv = load_or_create_conversation(&pool, "chan-pending", "t1").await.unwrap();
    // `scripted(vec![])` panics if the LLM is ever called.
    let sink = Arc::new(RecordingSink::default());
    let deps = turn_deps(pool.clone(), FakeLlm::scripted(vec![]), sink.clone());
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        run_turn(&deps, inbound_ctx(conv, u, "t-pending-1"), Some("hi".into()), Vec::new()),
    )
    .await
    .expect("no hang")
    .expect("run_turn");
    let (text, error) = sink.ended.lock().unwrap().clone().expect("send_end was called");
    assert_eq!(text, "");
    assert_eq!(error.as_deref(), Some(ANONYMOUS_DENIED_MESSAGE));

    // Active-user control: the identical turn once active reaches the LLM and replies.
    set_status(&pool, u, "active").await;
    let sink2 = Arc::new(RecordingSink::default());
    let llm = FakeLlm::scripted(vec![vec![
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("hello".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::End { stop_reason: "end_turn".to_string() },
    ]]);
    let deps2 = turn_deps(pool.clone(), llm, sink2.clone());
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        run_turn(&deps2, inbound_ctx(conv, u, "t-pending-2"), Some("hi".into()), Vec::new()),
    )
    .await
    .expect("no hang")
    .expect("run_turn");
    let (text2, error2) = sink2.ended.lock().unwrap().clone().expect("send_end was called");
    assert_eq!(text2, "hello");
    assert_eq!(error2, None);
}

#[tokio::test]
async fn a_pending_users_api_key_authenticates_nothing() {
    let (pool, _g) = test_pool().await;
    let u = insert_user(&pool, "p-key", None, "active").await;
    let kubeclaw_store::api_key::CreateOutcome::Created { plaintext, .. } =
        kubeclaw_store::api_key::create(&pool, u, "k", None).await.unwrap()
    else {
        panic!("key not created")
    };
    assert_eq!(kubeclaw_store::api_key::authenticate(&pool, &plaintext).await.unwrap(), Some(u), "control");
    set_status(&pool, u, "pending").await;
    assert_eq!(kubeclaw_store::api_key::authenticate(&pool, &plaintext).await.unwrap(), None);
}

#[tokio::test]
async fn a_pending_user_cannot_log_in_locally_or_keep_an_admin_session() {
    let (pool, _g) = test_pool().await;
    let u = insert_local_user(&pool, "p-login", "correct horse battery").await;
    grant_role_verb(&pool, "user", &u.to_string(), "admin", "admin:*").await;
    let addr = common::spawn_admin_server(pool.clone()).await;
    let client = reqwest::Client::new();
    let login = || async {
        client
            .post(format!("http://{addr}/v1/session"))
            .json(&serde_json::json!({"type": "local", "username": "p-login", "password": "correct horse battery"}))
            .send()
            .await
            .unwrap()
    };
    let token = login().await.json::<Value>().await.unwrap()["token"].as_str().unwrap().to_string();
    let whoami = |t: String| {
        let client = client.clone();
        async move {
            client.get(format!("http://{addr}/v1/session")).bearer_auth(t).send().await.unwrap().status()
        }
    };
    assert_eq!(whoami(token.clone()).await, 200, "control: the session works while active");
    set_status(&pool, u, "pending").await;
    assert_eq!(whoami(token).await, 401, "a live session dies when the status leaves 'active'");
    assert_eq!(login().await.status(), 401, "and a correct password no longer logs in");
}

#[tokio::test]
async fn a_pending_principal_cannot_claim_a_conversation_or_pass_the_task_check() {
    let (pool, _g) = test_pool().await;
    common::insert_channel(&pool, "chan-claim").await;
    let u = insert_user(&pool, "p-claim", None, "active").await;
    assert!(
        matches!(claim_or_load(&pool, "chan-claim", "c-active", u, true).await.unwrap(), Claimed::Owned(_)),
        "control"
    );
    assert!(kubeclaw_store::task::principal_is_active(&pool, PrincipalId(u)).await.unwrap(), "control");
    set_status(&pool, u, "pending").await;
    assert!(matches!(
        claim_or_load(&pool, "chan-claim", "c-pending", u, true).await.unwrap(),
        Claimed::PrincipalInactive
    ));
    assert!(!kubeclaw_store::task::principal_is_active(&pool, PrincipalId(u)).await.unwrap());
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM conversation WHERE conversation_ref = 'c-pending'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 0, "nothing was inserted (and the same query sees 'c-active', proven above)");
}
