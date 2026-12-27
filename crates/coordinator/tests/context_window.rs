//! Compaction in the turn loop (Task 5, docs/specs/2026-09-22-v2-context-window.md
//! §7): before every LLM call, the turn loop estimates the prompt size and,
//! once it crosses `context::threshold(window)`, folds older history into a
//! persisted summary and rebuilds from the database. `window` throughout
//! this file is 64_000 (`context::MIN_CONTEXT_WINDOW_TOKENS`), so
//! `threshold` is 48_000 -- small enough that a handful of scripted
//! `Usage` values can cross it directly, with no need to construct
//! character-sized fixtures.

use kubeclaw_broker::KeyRing;
use kubeclaw_coordinator::ids::{ConversationId, TurnId};
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
use kubeclaw_coordinator::llm::{
    CompletionRequest, CompletionStream, FakeLlm, LlmProvider, Message, Role, StreamEvent,
};
use kubeclaw_coordinator::turn::context::{CARRIED_SUMMARY_LINE, SUMMARIZE_SYSTEM_PROMPT, SUMMARIZE_TAG, SUMMARY_FRAME};
use kubeclaw_coordinator::turn::{
    run_turn, OutboundSink, TurnContext, TurnDeps, TOOL_CALL_FAILED_MESSAGE, TURN_ERROR_MESSAGE,
};
use kubeclaw_coordinator::{CallResult, FakeCapability, RouteOutcome};
use kubeclaw_store::conversation::{
    append_message, insert_summary_if_newer, load_or_create_conversation, retract_message,
};
use kubeclaw_store::PrincipalId;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

// ---------- fixtures (copied from turn_loop.rs -- this repo's convention
// is per-test-file fixtures, not a shared test-support crate) ----------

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

async fn insert_tool(pool: &PgPool, name: &str) {
    sqlx::query(
        "INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace) \
         VALUES ($1, $2, $3, '{}'::jsonb, '{}', '{}'::jsonb, 30, false)",
    )
    .bind(name)
    .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
    .bind(format!("test tool {name}"))
    .execute(pool).await.expect("insert tool_manifest");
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

/// Grants `resource` to `principal` AND to `channel_instance`'s ceiling
/// (architecture §7 step 6: effective access is grants ∩ ceiling).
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

// ---------- turn-scripting helpers (task-5 brief) ----------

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

fn first_text(req: &CompletionRequest) -> String {
    req.messages[0]
        .content
        .as_str()
        .unwrap_or_default()
        .to_string()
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
    run_with(Duration::from_secs(10), deps, ctx, user_message).await
}

/// For the multi-pass compaction tests: up to 8 summariser calls and ~10 context reloads, which can exceed 10 s under a loaded
/// full-suite run. Still bounded.
async fn run_long(deps: &TurnDeps, ctx: TurnContext, user_message: &str) {
    run_with(Duration::from_secs(60), deps, ctx, user_message).await
}

async fn run_with(limit: Duration, deps: &TurnDeps, ctx: TurnContext, user_message: &str) {
    tokio::time::timeout(
        limit,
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

/// Sets up conversation B from test 1's scenario -- a first turn whose
/// usage (60_000) crosses the 48_000 threshold on the SECOND turn, folding
/// the first turn's user message into a persisted summary. Shared by tests
/// 2 and 3, which both start from "the turn right after a compaction".
async fn conversation_after_first_compaction(
    pool: &PgPool,
    chan: &str,
) -> (PrincipalId, ConversationId) {
    let (principal, conv) = setup_conv(pool, chan).await;
    let fake = Arc::new(FakeLlm::scripted(vec![
        reply("a", 60_000),
        summary("SUMMARY: earlier"),
        reply("b", 10),
    ]));
    let sink = Arc::new(RecordingSink::default());
    let deps = deps_with(pool, fake, sink);
    run(&deps, turn_ctx(conv, principal, chan, "t-1"), "one").await;
    run(&deps, turn_ctx(conv, principal, chan, "t-2"), "two").await;
    (principal, conv)
}

/// Mirrors `reference/fake-llm`'s `validate_wire_shape` (spec §9): every
/// `tool_result` block must pair with a `tool_use` block on the nearest
/// preceding assistant message, walking back over the run of Tool/User
/// rows in between (one parallel call's several results, or a message a
/// compaction cut left adjacent). A cut that ever split a `tool_use` from
/// its result -- the exact thing `context::safe_cuts` exists to forbid --
/// would show up here as an unpaired id.
fn assert_tool_results_are_paired(messages: &[Message]) {
    for (i, m) in messages.iter().enumerate() {
        if m.role != Role::Tool {
            continue;
        }
        let Some(blocks) = m.content.as_array() else {
            continue;
        };
        for block in blocks {
            if block["type"] != "tool_result" {
                continue;
            }
            let id = block["tool_use_id"]
                .as_str()
                .expect("tool_result block missing tool_use_id");
            let mut j = i;
            while j > 0 && messages[j - 1].role != Role::Assistant {
                j -= 1;
            }
            let paired = j > 0
                && messages[j - 1]
                    .content
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|b| b["type"] == "tool_use" && b["id"].as_str() == Some(id));
            assert!(
                paired,
                "message {i}: tool_result {id:?} has no matching tool_use on the nearest \
                 preceding assistant message"
            );
        }
    }
}

// ---------- tests ----------

#[tokio::test]
async fn below_the_threshold_nothing_is_folded_above_it_everything_old_is() {
    let (pool, _container) = test_pool().await;

    // Conversation A: usage (1_000, then 10) never approaches the 48_000
    // threshold, so nothing is ever compacted.
    {
        let (alice, conv) = setup_conv(&pool, "chan-a").await;
        // A direct, owned conversation: its history renders without speaker labels.
        sqlx::query("UPDATE conversation SET owner_principal = $1 WHERE id = $2")
            .bind(alice.0)
            .bind(conv.0)
            .execute(&pool)
            .await
            .unwrap();
        let direct = |turn: &str| {
            let mut c = turn_ctx(conv, alice, "chan-a", turn);
            c.origin.direct = true;
            c
        };
        let fake = Arc::new(FakeLlm::scripted(vec![reply("a", 1_000), reply("b", 10)]));
        let sink = Arc::new(RecordingSink::default());
        let deps = deps_with(&pool, fake.clone(), sink);
        run(&deps, direct("t-1"), "one").await;
        run(&deps, direct("t-2"), "two").await;

        assert_eq!(
            summary_count(&pool, conv).await,
            0,
            "under threshold: no compaction"
        );
        let last = fake.requests().last().cloned().expect("a request was sent");
        assert!(
            last.messages
                .iter()
                .any(|m| m.content.as_str() == Some("one")),
            "turn 1's user text must still be present when nothing was ever compacted"
        );
    }

    // Conversation B: usage crosses the threshold on turn 2, so turn 2 is
    // preceded by a scripted summarize call (compaction happens before the
    // main call, spec §7).
    {
        let (bob, conv) = setup_conv(&pool, "chan-b").await;
        let fake = Arc::new(FakeLlm::scripted(vec![
            reply("a", 60_000),
            summary("SUMMARY: earlier"),
            reply("b", 10),
        ]));
        let sink = Arc::new(RecordingSink::default());
        let deps = deps_with(&pool, fake.clone(), sink);
        run(&deps, turn_ctx(conv, bob, "chan-b", "t-1"), "one").await;
        run(&deps, turn_ctx(conv, bob, "chan-b", "t-2"), "two").await;

        assert_eq!(
            summary_count(&pool, conv).await,
            1,
            "over threshold on turn 2: exactly one compaction"
        );

        let reqs = fake.requests();
        let main_after_summarize = reqs.last().expect("a request was sent");
        assert!(
            first_text(main_after_summarize).starts_with(SUMMARY_FRAME),
            "the request after compaction must start with the framed summary"
        );
        assert!(
            !main_after_summarize
                .messages
                .iter()
                .any(|m| m.content.as_str() == Some("one")),
            "the folded user message must not appear verbatim any more"
        );

        let message_count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM message WHERE conversation_id = $1")
                .bind(conv.0)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            message_count, 4,
            "compaction must not delete the original rows"
        );

        let summarize_req = &reqs[1];
        assert_eq!(
            summarize_req.system.as_deref(),
            Some(SUMMARIZE_SYSTEM_PROMPT)
        );
        assert!(summarize_req.tools.is_empty());
    }
}

#[tokio::test]
async fn a_later_turn_below_the_threshold_still_starts_with_the_summary() {
    let (pool, _container) = test_pool().await;
    let (bob, conv) = conversation_after_first_compaction(&pool, "chan-b").await;

    // No summarize entry scripted: if the turn loop attempted a second
    // compaction, FakeLlm's queue would error rather than silently repeat
    // the last turn -- so this also proves there is no compaction loop.
    let fake = Arc::new(FakeLlm::scripted(vec![reply("c", 10)]));
    let sink = Arc::new(RecordingSink::default());
    let deps = deps_with(&pool, fake.clone(), sink.clone());
    run(&deps, turn_ctx(conv, bob, "chan-b", "t-3"), "three").await;

    // The turn must succeed via its single scripted main call -- not, say,
    // consume that one scripted reply as an accidental compaction response
    // and then fail for lack of a second (a stale anchor treating turn 1's
    // 60_000-token row as still valid would misfire exactly this way).
    let (_, error) = sink
        .ended
        .lock()
        .unwrap()
        .clone()
        .expect("send_end was called");
    assert_eq!(
        error, None,
        "a later turn below threshold must not attempt to compact"
    );
    assert_eq!(
        fake.requests().len(),
        1,
        "below threshold: exactly the one main call, no compaction attempt"
    );

    let req = &fake.requests()[0];
    assert!(
        first_text(req).starts_with(SUMMARY_FRAME),
        "a later turn, even below threshold, must still start with the framed summary"
    );
}

#[tokio::test]
async fn the_turn_after_a_compaction_does_not_compact_again() {
    let (pool, _container) = test_pool().await;
    let (bob, conv) = conversation_after_first_compaction(&pool, "chan-b").await;

    let fake = Arc::new(FakeLlm::scripted(vec![reply("c", 10)]));
    let sink = Arc::new(RecordingSink::default());
    let deps = deps_with(&pool, fake.clone(), sink.clone());
    run(&deps, turn_ctx(conv, bob, "chan-b", "t-3"), "three").await;

    assert_eq!(
        summary_count(&pool, conv).await,
        1,
        "the turn right after a compaction must not compact again"
    );
    // A wrongly-used stale anchor (the 60_000-token row from turn 1) would
    // have pushed the estimate back over threshold, attempting a second
    // compaction call before the main one -- so more than one request, or
    // an error (the fake had no summarize entry scripted), would show it.
    assert_eq!(
        fake.requests().len(),
        1,
        "the pre-compaction 60_000-token row must be ignored as an anchor"
    );
    let (_, error) = sink
        .ended
        .lock()
        .unwrap()
        .clone()
        .expect("send_end was called");
    assert_eq!(
        error, None,
        "must not error from an unexpected second compaction"
    );
}

#[tokio::test]
async fn compaction_mid_tool_loop_keeps_a_valid_shape() {
    let (pool, _container) = test_pool().await;
    let (mia, conv) = setup_conv(&pool, "chan-c").await;
    insert_tool(&pool, "echo_tool").await;
    grant(&pool, &mia, "chan-c", "tool:echo_tool").await;

    let mut canned = HashMap::new();
    canned.insert(
        "echo_tool".to_string(),
        JobResult::Ok(
            serde_json::json!({"content": [{"type": "text", "text": "echoed"}], "isError": false}),
        ),
    );
    let jobs = Arc::new(FakeJobRunner::new(canned));

    let fake = Arc::new(FakeLlm::scripted(vec![
        vec![
            StreamEvent::usage(1_000, None),
            StreamEvent::ToolCall {
                id: "c1".to_string(),
                name: "echo_tool".to_string(),
                arguments: serde_json::json!({}),
            },
            StreamEvent::End {
                stop_reason: "tool_use".into(),
            },
        ],
        vec![
            StreamEvent::usage(60_000, None),
            StreamEvent::ToolCall {
                id: "c2".to_string(),
                name: "echo_tool".to_string(),
                arguments: serde_json::json!({}),
            },
            StreamEvent::End {
                stop_reason: "tool_use".into(),
            },
        ],
        summary("S"),
        reply("done", 10),
    ]));
    let sink = Arc::new(RecordingSink::default());
    let mut deps = deps_with(&pool, fake.clone(), sink.clone());
    deps.jobs = jobs;
    run(&deps, turn_ctx(conv, mia, "chan-c", "t-1"), "go").await;

    let (text, error) = sink
        .ended
        .lock()
        .unwrap()
        .clone()
        .expect("send_end was called");
    assert_eq!(error, None);
    assert_eq!(text, "done");

    let reqs = fake.requests();
    let last = reqs.last().expect("a request was sent");
    assert!(
        first_text(last).starts_with(SUMMARY_FRAME),
        "the request iteration 3 sent must start with the framed summary"
    );
    assert_tool_results_are_paired(&last.messages);
}

/// True iff, in `req`, every id in `ids` (a parallel tool-call group) is
/// either fully present -- its `tool_use` block AND its `tool_result` block
/// both there -- or fully absent. A cut that split the group would show up
/// here as a `tool_use` with no matching `tool_result`, or vice versa, for
/// at least one id.
fn group_is_atomic(req: &CompletionRequest, ids: &[&str]) -> bool {
    let has_tool_use = |id: &str| {
        req.messages.iter().any(|m| {
            m.content
                .as_array()
                .into_iter()
                .flatten()
                .any(|b| b["type"] == "tool_use" && b["id"].as_str() == Some(id))
        })
    };
    let has_tool_result = |id: &str| {
        req.messages.iter().any(|m| {
            m.content
                .as_array()
                .into_iter()
                .flatten()
                .any(|b| b["type"] == "tool_result" && b["tool_use_id"].as_str() == Some(id))
        })
    };
    let all_present = ids
        .iter()
        .all(|&id| has_tool_use(id) && has_tool_result(id));
    let none_present = ids
        .iter()
        .all(|&id| !has_tool_use(id) && !has_tool_result(id));
    all_present || none_present
}

/// Spec §10: "a multi-tool group survives a cut intact". One assistant
/// message carries two `tool_use` blocks (a parallel group, `c1`/`c2`),
/// persisted as one assistant row followed by two tool rows. Turn 2's own
/// reply (60_000) crosses the threshold, so compaction fires AFTER the
/// group already exists, on the turn right after it.
///
/// `c1`'s own argument payload is 70_000 chars, deliberately: it makes the
/// assistant row carrying the group (uncapped by `render`, unlike a tool
/// result) alone push `render`ing everything from right after the group's
/// owning row (index 1) over the W/4 tail budget, while everything from
/// right after the group's LAST row (index 4) does not. That forces
/// `choose_cut` to actually walk past index 1 looking for the next fitting
/// cut -- exactly the situation where an unfiltered candidate list (this
/// test's mutation check temporarily makes `safe_cuts` return `1..len`)
/// would stop at index 2 or 3, INSIDE the group, splitting a `tool_use`
/// from its `tool_result`. With `safe_cuts` intact, indices 2 and 3 are
/// filtered out, so the search lands on 4 -- past the whole group -- and
/// the group is folded into the summary whole, never split.
#[tokio::test]
async fn a_multi_tool_group_survives_a_cut_intact() {
    let (pool, _container) = test_pool().await;
    let (mia, conv) = setup_conv(&pool, "chan-j").await;
    insert_tool(&pool, "tool_a").await;
    insert_tool(&pool, "tool_b").await;
    grant(&pool, &mia, "chan-j", "tool:tool_a").await;
    grant(&pool, &mia, "chan-j", "tool:tool_b").await;

    let mut canned = HashMap::new();
    canned.insert(
        "tool_a".to_string(),
        JobResult::Ok(
            serde_json::json!({"content": [{"type": "text", "text": "a-result"}], "isError": false}),
        ),
    );
    canned.insert(
        "tool_b".to_string(),
        JobResult::Ok(
            serde_json::json!({"content": [{"type": "text", "text": "b-result"}], "isError": false}),
        ),
    );
    let jobs = Arc::new(FakeJobRunner::new(canned));

    let big_arg = serde_json::json!({"data": "X".repeat(70_000)});
    let fake = Arc::new(FakeLlm::scripted(vec![
        // Turn 1, main call 1: one response, two parallel tool calls --
        // persisted as one assistant row with two tool_use blocks. c1's
        // argument is deliberately huge; see the test's doc comment.
        vec![
            StreamEvent::usage(1_000, None),
            StreamEvent::ToolCall {
                id: "c1".to_string(),
                name: "tool_a".to_string(),
                arguments: big_arg,
            },
            StreamEvent::ToolCall {
                id: "c2".to_string(),
                name: "tool_b".to_string(),
                arguments: serde_json::json!({}),
            },
            StreamEvent::End {
                stop_reason: "tool_use".into(),
            },
        ],
        // Turn 1, main call 2: both tool results are in, the model replies
        // with plain text and a 60_000 usage -- the anchor that crosses the
        // threshold on the NEXT turn, after the group is already persisted.
        reply("first-turn-done", 60_000),
        // Turn 2: over threshold before the main call, so compact() fires
        // first (a summarize call), then the main call once the estimate
        // is back under threshold.
        summary("SUMMARY: fold"),
        reply("done", 10),
    ]));
    let sink = Arc::new(RecordingSink::default());
    let mut deps = deps_with(&pool, fake.clone(), sink.clone());
    deps.jobs = jobs;
    run(&deps, turn_ctx(conv, mia, "chan-j", "t-1"), "go").await;
    run(&deps, turn_ctx(conv, mia, "chan-j", "t-2"), "again").await;

    let (text, error) = sink
        .ended
        .lock()
        .unwrap()
        .clone()
        .expect("send_end was called");
    assert_eq!(error, None, "the turn must complete, not error");
    assert_eq!(text, "done", "(c) the expected final text");

    assert_eq!(
        summary_count(&pool, conv).await,
        1,
        "exactly one compaction, triggered by turn 2's over-threshold anchor"
    );

    let reqs = fake.requests();
    let summarize_req = &reqs[2];
    let post_compaction_req = &reqs[3];
    assert_eq!(
        summarize_req.system.as_deref(),
        Some(SUMMARIZE_SYSTEM_PROMPT)
    );

    // (a) Neither request ever shows one half of the group without the
    // other.
    assert!(
        group_is_atomic(summarize_req, &["c1", "c2"]),
        "the summarize request must never split the group"
    );
    assert!(
        group_is_atomic(post_compaction_req, &["c1", "c2"]),
        "the post-compaction main request must never split the group"
    );
    // Not vacuous: the group is folded whole into the summarize request
    // (the huge c1 argument pushes the tail-from-just-after-the-group's-own
    // row over budget, so `choose_cut` walks past the whole group rather
    // than stopping inside it).
    let has_c1_tool_use = |req: &CompletionRequest| {
        req.messages.iter().any(|m| {
            m.content
                .as_array()
                .into_iter()
                .flatten()
                .any(|b| b["type"] == "tool_use" && b["id"].as_str() == Some("c1"))
        })
    };
    assert!(
        has_c1_tool_use(summarize_req),
        "the summarize request must actually carry the group, not vacuously lack it"
    );
    assert!(
        !has_c1_tool_use(post_compaction_req),
        "the group was folded into the summary, so it must not also still be in the tail"
    );

    // (b) Every tool_result in the post-compaction request pairs with a
    // tool_use on the nearest preceding assistant message (vacuously true
    // here, since the whole group -- tool_use and tool_results alike --
    // was folded away together; this still guards against a stray,
    // unpaired tool row slipping through).
    assert_tool_results_are_paired(&post_compaction_req.messages);
}

/// Positive control for the test above: the identical group, scripted with
/// no threshold crossing at all. No compaction, and the full group reaches
/// the request right after it, byte-present.
#[tokio::test]
async fn a_multi_tool_group_is_present_whole_when_never_compacted() {
    let (pool, _container) = test_pool().await;
    let (mia, conv) = setup_conv(&pool, "chan-k").await;
    insert_tool(&pool, "tool_a").await;
    insert_tool(&pool, "tool_b").await;
    grant(&pool, &mia, "chan-k", "tool:tool_a").await;
    grant(&pool, &mia, "chan-k", "tool:tool_b").await;

    let mut canned = HashMap::new();
    canned.insert(
        "tool_a".to_string(),
        JobResult::Ok(
            serde_json::json!({"content": [{"type": "text", "text": "a-result"}], "isError": false}),
        ),
    );
    canned.insert(
        "tool_b".to_string(),
        JobResult::Ok(
            serde_json::json!({"content": [{"type": "text", "text": "b-result"}], "isError": false}),
        ),
    );
    let jobs = Arc::new(FakeJobRunner::new(canned));

    let fake = Arc::new(FakeLlm::scripted(vec![
        vec![
            StreamEvent::usage(1_000, None),
            StreamEvent::ToolCall {
                id: "c1".to_string(),
                name: "tool_a".to_string(),
                arguments: serde_json::json!({}),
            },
            StreamEvent::ToolCall {
                id: "c2".to_string(),
                name: "tool_b".to_string(),
                arguments: serde_json::json!({}),
            },
            StreamEvent::End {
                stop_reason: "tool_use".into(),
            },
        ],
        // Well under threshold: no compaction anywhere in this test.
        reply("done", 10),
    ]));
    let sink = Arc::new(RecordingSink::default());
    let mut deps = deps_with(&pool, fake.clone(), sink.clone());
    deps.jobs = jobs;
    run(&deps, turn_ctx(conv, mia, "chan-k", "t-1"), "go").await;

    let (text, error) = sink
        .ended
        .lock()
        .unwrap()
        .clone()
        .expect("send_end was called");
    assert_eq!(error, None);
    assert_eq!(text, "done");

    assert_eq!(
        summary_count(&pool, conv).await,
        0,
        "under threshold: no compaction"
    );

    let reqs = fake.requests();
    let last = reqs.last().expect("a request was sent");
    assert!(
        group_is_atomic(last, &["c1", "c2"]),
        "the group must never be split"
    );
    assert!(
        last.messages.iter().any(|m| {
            m.content
                .as_array()
                .into_iter()
                .flatten()
                .any(|b| b["type"] == "tool_use" && b["id"].as_str() == Some("c1"))
        }),
        "the full group must actually be present when nothing was ever compacted"
    );
    assert_tool_results_are_paired(&last.messages);
}

/// A `JobRunner` `Err` used to end the turn after persisting synthetic results (follow-up #18); it is now a per-call
/// `isError` result (docs/specs/2026-10-30-v2-typed-tool-failures.md D8). The synthetic-result path remains for a DB error
/// persisting a real result (`a_real_result_that_cannot_be_persisted_gets_synthetic_error_results_for_every_pending_id`).
///
/// `tool_bad` has no canned result, so `FakeJobRunner::run` returns `Err` for it
/// (`crates/coordinator/src/jobs/fake.rs`); it goes FIRST so `tool_ok` (canned) proves the batch continues.
#[tokio::test]
async fn a_job_runner_err_is_a_per_call_result_and_the_turn_completes() {
    let (pool, _container) = test_pool().await;
    let (pat, conv) = setup_conv(&pool, "chan-orphan").await;
    insert_tool(&pool, "tool_ok").await;
    insert_tool(&pool, "tool_bad").await;
    grant(&pool, &pat, "chan-orphan", "tool:tool_ok").await;
    grant(&pool, &pat, "chan-orphan", "tool:tool_bad").await;

    let mut canned = HashMap::new();
    canned.insert(
        "tool_ok".to_string(),
        JobResult::Ok(
            serde_json::json!({"content": [{"type": "text", "text": "ok-result"}], "isError": false}),
        ),
    );
    let jobs = Arc::new(FakeJobRunner::new(canned));

    let fake = Arc::new(FakeLlm::scripted(vec![
        vec![
            StreamEvent::ToolCall {
                id: "c1".to_string(),
                name: "tool_bad".to_string(),
                arguments: serde_json::json!({}),
            },
            StreamEvent::ToolCall {
                id: "c2".to_string(),
                name: "tool_ok".to_string(),
                arguments: serde_json::json!({}),
            },
            StreamEvent::End {
                stop_reason: "tool_use".into(),
            },
        ],
        reply("recovered", 10),
    ]));
    let sink = Arc::new(RecordingSink::default());
    let mut deps = deps_with(&pool, fake.clone(), sink.clone());
    deps.jobs = jobs;
    run(&deps, turn_ctx(conv, pat, "chan-orphan", "t-1"), "go").await;

    let (text, error) = sink.ended.lock().unwrap().clone().expect("send_end was called");
    assert_eq!(error, None, "a JobRunner Err no longer ends the turn");
    assert_eq!(text, "recovered");
    let rows: Vec<serde_json::Value> = sqlx::query_scalar(
        "SELECT content FROM message WHERE conversation_id = $1 AND role = 'tool' ORDER BY id",
    )
    .bind(conv.0)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 2, "both c1 and c2 have a tool_result row");
    let (bad, ok) = (&rows[0][0], &rows[1][0]);
    assert_eq!((bad["tool_use_id"].as_str(), bad["is_error"].as_bool()), (Some("c1"), Some(true)));
    assert_eq!(
        bad["content"], "the tool could not be run",
        "the fixed per-call text, never FakeJobRunner's own 'no canned result' text"
    );
    assert_eq!((ok["tool_use_id"].as_str(), ok["is_error"].as_bool()), (Some("c2"), Some(false)));
    assert_eq!(ok["content"], "ok-result", "the other call's real result was persisted");
    assert_tool_results_are_paired(&fake.requests().last().expect("a request was sent").messages);
}

/// Coordinator follow-up #18, wedge guard: a DB failure persisting a REAL `tool_result` (injected with a trigger that
/// refuses real tool rows but lets the synthetic ones through) ends the turn AFTER the assistant row carrying every
/// `tool_use` block was persisted. Without `persist_synthetic_error_results` a later turn's `load_context` would hand the
/// LLM an unpaired `tool_use`, which the Anthropic API rejects: the conversation would be wedged permanently. (Originally
/// forced by a `JobRunner` `Err`, which is now a per-call result: see the test above.)
#[tokio::test]
async fn a_real_result_that_cannot_be_persisted_gets_synthetic_error_results_for_every_pending_id() {
    let (pool, _container) = test_pool().await;
    let (pat, conv) = setup_conv(&pool, "chan-orphan").await;
    insert_tool(&pool, "tool_ok").await;
    insert_tool(&pool, "tool_bad").await;
    grant(&pool, &pat, "chan-orphan", "tool:tool_ok").await;
    grant(&pool, &pat, "chan-orphan", "tool:tool_bad").await;

    let mut canned = HashMap::new();
    canned.insert(
        "tool_ok".to_string(),
        JobResult::Ok(
            serde_json::json!({"content": [{"type": "text", "text": "ok-result"}], "isError": false}),
        ),
    );
    // `tool_bad` is canned too: the turn-ending fault is injected at the DB instead (a JobRunner Err no longer ends it).
    canned.insert(
        "tool_bad".to_string(),
        JobResult::Ok(
            serde_json::json!({"content": [{"type": "text", "text": "bad-but-ok"}], "isError": false}),
        ),
    );
    let jobs = Arc::new(FakeJobRunner::new(canned));
    // Refuse every REAL tool row; let the synthetic rows through (they carry TOOL_CALL_FAILED_MESSAGE), so the guard's
    // own persist can succeed while the real insert fails.
    sqlx::query(
        "CREATE FUNCTION refuse_real_tool_row() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
         RAISE EXCEPTION 'injected tool-result persist fault'; END $$",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(&format!(
        "CREATE TRIGGER refuse_real_tool_row BEFORE INSERT ON message FOR EACH ROW \
         WHEN (NEW.role = 'tool' AND NEW.content::text NOT LIKE '%{TOOL_CALL_FAILED_MESSAGE}%') \
         EXECUTE FUNCTION refuse_real_tool_row()"
    ))
    .execute(&pool)
    .await
    .unwrap();

    let fake = Arc::new(FakeLlm::scripted(vec![
        vec![
            StreamEvent::ToolCall {
                id: "c1".to_string(),
                name: "tool_bad".to_string(),
                arguments: serde_json::json!({}),
            },
            StreamEvent::ToolCall {
                id: "c2".to_string(),
                name: "tool_ok".to_string(),
                arguments: serde_json::json!({}),
            },
            StreamEvent::End {
                stop_reason: "tool_use".into(),
            },
        ],
        // Turn 2's main call -- reached only if turn 1 left the
        // conversation in a state a later turn can still load and prompt
        // with, rather than permanently wedged.
        reply("recovered", 10),
    ]));
    let sink = Arc::new(RecordingSink::default());
    let mut deps = deps_with(&pool, fake.clone(), sink.clone());
    deps.jobs = jobs;
    run(&deps, turn_ctx(conv, pat, "chan-orphan", "t-1"), "go").await;

    let (_, error) = sink
        .ended
        .lock()
        .unwrap()
        .clone()
        .expect("send_end was called");
    assert_eq!(error.as_deref(), Some(TURN_ERROR_MESSAGE));

    // Both c1 (the call that actually failed) and c2 (never reached) must
    // now have a tool_result row, both synthetic errors, in the database.
    let rows: Vec<serde_json::Value> = sqlx::query_scalar(
        "SELECT content FROM message WHERE conversation_id = $1 AND role = 'tool' ORDER BY id",
    )
    .bind(conv.0)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 2, "both c1 and c2 must have a tool_result row");
    for (row, expected_id) in rows.iter().zip(["c1", "c2"]) {
        let block = &row[0];
        assert_eq!(block["type"], "tool_result");
        assert_eq!(block["tool_use_id"], expected_id);
        assert_eq!(block["is_error"], true);
        // Exact equality, not just "doesn't contain the internal error": the
        // model-visible text must be precisely the fixed generic message,
        // never `FakeJobRunner`'s own "no canned result for tool ..." text.
        assert_eq!(block["content"], TOOL_CALL_FAILED_MESSAGE);
    }

    // Turn 2 on the same conversation (the injected fault is lifted): its LLM request must satisfy the
    // pairing invariant `assert_tool_results_are_paired` enforces, and the
    // turn must actually complete -- not still be wedged.
    sqlx::query("DROP TRIGGER refuse_real_tool_row ON message").execute(&pool).await.unwrap();
    run(&deps, turn_ctx(conv, pat, "chan-orphan", "t-2"), "again").await;
    let (text, error) = sink
        .ended
        .lock()
        .unwrap()
        .clone()
        .expect("send_end was called");
    assert_eq!(error, None, "turn 2 must complete, not still be wedged");
    assert_eq!(text, "recovered");
    let reqs = fake.requests();
    assert_tool_results_are_paired(&reqs.last().expect("a request was sent").messages);
}

/// Fix-round addendum #2 (NUL scrubbing, `crates/store/src/conversation.rs`'s
/// `scrub_nul`): a tool result containing a raw NUL byte is exactly what
/// originally exposed and exercised the success-path persist-failure guard
/// below (PostgreSQL's jsonb input used to reject U+0000 outright at
/// INSERT). Now that `append_message` scrubs U+0000 to U+FFFD before every
/// INSERT, this scenario no longer fails at all: the turn completes
/// normally and the tool row holds the REAL text (NUL replaced), not a
/// synthetic error.
///
/// This removes the only deterministic integration trigger this suite had
/// for the success-path persist-failure guard (formerly exercised here as
/// `a_persist_failure_on_the_success_path_also_gets_a_synthetic_error_result`,
/// see git history). That guard is UNCHANGED and stays in place -- it
/// shares `persist_synthetic_error_results` with the `Err`-arm path
/// `a_real_result_that_cannot_be_persisted_gets_synthetic_error_results_for_every_pending_id`
/// above already exercises end-to-end, and it was itself mutation-verified
/// (removed, confirmed the prior version of this test failed for the right
/// reason, restored byte-identically) before NUL scrubbing closed off its
/// own trigger. It now has no known way to fail deterministically in an
/// integration test -- a genuinely different DB failure (pool exhaustion, a
/// different constraint) would be needed, and none of those are
/// deterministic on this harness (see the prior round's trigger-choice
/// writeup). Recorded in `docs/PROJECT-STATE.md` item 18.
#[tokio::test]
async fn a_tool_result_containing_nul_is_persisted_with_a_replacement_character() {
    let (pool, _container) = test_pool().await;
    let (pat, conv) = setup_conv(&pool, "chan-persist-fail").await;
    insert_tool(&pool, "tool_a").await;
    grant(&pool, &pat, "chan-persist-fail", "tool:tool_a").await;

    let mut canned = HashMap::new();
    canned.insert(
        "tool_a".to_string(),
        JobResult::Ok(serde_json::json!({
            "content": [{"type": "text", "text": "bad\u{0}data"}],
            "isError": false
        })),
    );
    let jobs = Arc::new(FakeJobRunner::new(canned));

    let fake = Arc::new(FakeLlm::scripted(vec![
        vec![
            StreamEvent::ToolCall {
                id: "c1".to_string(),
                name: "tool_a".to_string(),
                arguments: serde_json::json!({}),
            },
            StreamEvent::End {
                stop_reason: "tool_use".into(),
            },
        ],
        reply("done", 10),
    ]));
    let sink = Arc::new(RecordingSink::default());
    let mut deps = deps_with(&pool, fake.clone(), sink.clone());
    deps.jobs = jobs;
    run(&deps, turn_ctx(conv, pat, "chan-persist-fail", "t-1"), "go").await;

    let (text, error) = sink
        .ended
        .lock()
        .unwrap()
        .clone()
        .expect("send_end was called");
    assert_eq!(error, None, "the turn must complete, not error");
    assert_eq!(text, "done");

    let rows: Vec<serde_json::Value> = sqlx::query_scalar(
        "SELECT content FROM message WHERE conversation_id = $1 AND role = 'tool' ORDER BY id",
    )
    .bind(conv.0)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
    let block = &rows[0][0];
    assert_eq!(block["tool_use_id"], "c1");
    assert_eq!(
        block["is_error"], false,
        "the real result persisted -- not the synthetic error path"
    );
    assert_eq!(
        block["content"], "bad\u{FFFD}data",
        "the NUL byte must be replaced, not the text lost to a synthetic error"
    );
}

/// Positive control for the test above: the identical two-tool-call shape,
/// both canned to succeed. Neither result is a synthetic error -- the fix
/// must not touch the success path.
#[tokio::test]
async fn both_tools_canned_produce_real_not_synthetic_results() {
    let (pool, _container) = test_pool().await;
    let (pat, conv) = setup_conv(&pool, "chan-orphan-control").await;
    insert_tool(&pool, "tool_a").await;
    insert_tool(&pool, "tool_b").await;
    grant(&pool, &pat, "chan-orphan-control", "tool:tool_a").await;
    grant(&pool, &pat, "chan-orphan-control", "tool:tool_b").await;

    let mut canned = HashMap::new();
    canned.insert(
        "tool_a".to_string(),
        JobResult::Ok(
            serde_json::json!({"content": [{"type": "text", "text": "a-result"}], "isError": false}),
        ),
    );
    canned.insert(
        "tool_b".to_string(),
        JobResult::Ok(
            serde_json::json!({"content": [{"type": "text", "text": "b-result"}], "isError": false}),
        ),
    );
    let jobs = Arc::new(FakeJobRunner::new(canned));

    let fake = Arc::new(FakeLlm::scripted(vec![
        vec![
            StreamEvent::ToolCall {
                id: "c1".to_string(),
                name: "tool_a".to_string(),
                arguments: serde_json::json!({}),
            },
            StreamEvent::ToolCall {
                id: "c2".to_string(),
                name: "tool_b".to_string(),
                arguments: serde_json::json!({}),
            },
            StreamEvent::End {
                stop_reason: "tool_use".into(),
            },
        ],
        reply("done", 10),
    ]));
    let sink = Arc::new(RecordingSink::default());
    let mut deps = deps_with(&pool, fake.clone(), sink.clone());
    deps.jobs = jobs;
    run(
        &deps,
        turn_ctx(conv, pat, "chan-orphan-control", "t-1"),
        "go",
    )
    .await;

    let (_, error) = sink
        .ended
        .lock()
        .unwrap()
        .clone()
        .expect("send_end was called");
    assert_eq!(error, None);

    let rows: Vec<serde_json::Value> = sqlx::query_scalar(
        "SELECT content FROM message WHERE conversation_id = $1 AND role = 'tool' ORDER BY id",
    )
    .bind(conv.0)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0][0]["is_error"], false);
    assert_eq!(rows[0][0]["content"], "a-result");
    assert_eq!(rows[1][0]["is_error"], false);
    assert_eq!(rows[1][0]["content"], "b-result");
}

#[tokio::test]
async fn a_failed_summarize_call_is_a_turn_error_and_writes_no_summary() {
    let (pool, _container) = test_pool().await;
    let (nina, conv) = setup_conv(&pool, "chan-d").await;

    // No summarize entry after turn 1's reply: the compact call this
    // triggers on turn 2 finds the FakeLlm queue empty and errors.
    let fake = Arc::new(FakeLlm::scripted(vec![reply("a", 60_000)]));
    let sink = Arc::new(RecordingSink::default());
    let deps = deps_with(&pool, fake, sink.clone());
    run(&deps, turn_ctx(conv, nina, "chan-d", "t-1"), "one").await;
    run(&deps, turn_ctx(conv, nina, "chan-d", "t-2"), "two").await;

    let (_, error) = sink
        .ended
        .lock()
        .unwrap()
        .clone()
        .expect("send_end was called");
    assert_eq!(error.as_deref(), Some(TURN_ERROR_MESSAGE));
    assert_eq!(
        summary_count(&pool, conv).await,
        0,
        "a failed summarize call must leave no conversation_summary row"
    );
}

#[tokio::test]
async fn an_oversized_tool_result_is_capped_in_the_request_but_stored_in_full() {
    let (pool, _container) = test_pool().await;
    let (owen, conv) = setup_conv(&pool, "chan-e").await;
    insert_tool(&pool, "big_tool").await;
    insert_tool(&pool, "small_tool").await;
    grant(&pool, &owen, "chan-e", "tool:big_tool").await;
    grant(&pool, &owen, "chan-e", "tool:small_tool").await;

    let big = "X".repeat(40_000);
    let small = "Y".repeat(1_000);
    let mut canned = HashMap::new();
    canned.insert(
        "big_tool".to_string(),
        JobResult::Ok(
            serde_json::json!({"content": [{"type": "text", "text": big}], "isError": false}),
        ),
    );
    canned.insert(
        "small_tool".to_string(),
        JobResult::Ok(
            serde_json::json!({"content": [{"type": "text", "text": small}], "isError": false}),
        ),
    );
    let jobs = Arc::new(FakeJobRunner::new(canned));

    let fake = Arc::new(FakeLlm::scripted(vec![
        vec![
            StreamEvent::ToolCall {
                id: "c1".to_string(),
                name: "big_tool".to_string(),
                arguments: serde_json::json!({}),
            },
            StreamEvent::End {
                stop_reason: "tool_use".into(),
            },
        ],
        vec![
            StreamEvent::ToolCall {
                id: "c2".to_string(),
                name: "small_tool".to_string(),
                arguments: serde_json::json!({}),
            },
            StreamEvent::End {
                stop_reason: "tool_use".into(),
            },
        ],
        reply("done", 10),
    ]));
    let sink = Arc::new(RecordingSink::default());
    let mut deps = deps_with(&pool, fake.clone(), sink.clone());
    deps.jobs = jobs;
    run(&deps, turn_ctx(conv, owen, "chan-e", "t-1"), "go").await;

    let (_, error) = sink
        .ended
        .lock()
        .unwrap()
        .clone()
        .expect("send_end was called");
    assert_eq!(error, None);

    let reqs = fake.requests();
    let after_big_tool = &reqs[1];
    let capped = after_big_tool.messages.iter().any(|m| {
        m.content.as_array().into_iter().flatten().any(|b| {
            b["type"] == "tool_result"
                && b["content"]
                    .as_str()
                    .is_some_and(|s| s.contains("chars elided"))
        })
    });
    assert!(
        capped,
        "an oversized tool result must be capped in the request"
    );

    let stored: serde_json::Value = sqlx::query_scalar(
        "SELECT content FROM message WHERE conversation_id = $1 AND role = 'tool' ORDER BY id ASC LIMIT 1",
    )
    .bind(conv.0)
    .fetch_one(&pool)
    .await
    .unwrap();
    let stored_text = stored[0]["content"].as_str().expect("tool_result content");
    assert_eq!(
        stored_text.chars().count(),
        40_000,
        "the full result must still be in the database"
    );
    assert_eq!(stored_text, big);

    // Control: the 1_000-char result, well under the 32_000-char budget,
    // reaches a later request byte-identical.
    let after_small_tool = &reqs[2];
    let small_untouched =
        after_small_tool.messages.iter().any(|m| {
            m.content.as_array().into_iter().flatten().any(|b| {
                b["type"] == "tool_result" && b["content"].as_str() == Some(small.as_str())
            })
        });
    assert!(
        small_untouched,
        "a result within budget must reach the request byte-identical"
    );
}

#[tokio::test]
async fn a_prompt_that_cannot_be_reduced_fails_without_calling_the_llm() {
    let (pool, _container) = test_pool().await;

    // A fresh conversation with a single user message: `choose_cut` has
    // nothing safe to cut (index 0 is never a valid cut -- "cutting
    // nothing is not a compaction"), so a hook injecting 200_000 chars of
    // context pushes the estimate over threshold with no way to reduce it.
    {
        let (pat, conv) = setup_conv(&pool, "chan-f").await;
        let keyring = KeyRing::generate("test");
        seed_capability(
            &pool,
            "rag",
            "http://rag.test/mcp",
            &["kubeclaw/on_turn_pre"],
        )
        .await;
        grant(&pool, &pat, "chan-f", "capability:rag").await;

        let mut results = HashMap::new();
        results.insert(
            "kubeclaw/on_turn_pre".to_string(),
            CallResult {
                content: serde_json::json!([{"type": "text", "text": "H".repeat(200_000)}]),
                is_error: false, structured_content: None,
            },
        );
        let capabilities = Arc::new(FakeCapability::new(vec![], results));

        let fake = Arc::new(FakeLlm::scripted(vec![]));
        let sink = Arc::new(RecordingSink::default());
        let mut deps = deps_with(&pool, fake.clone(), sink.clone());
        deps.keyring = Some(keyring);
        deps.capabilities = capabilities;
        run(&deps, turn_ctx(conv, pat, "chan-f", "t-1"), "hi").await;

        let (_, error) = sink
            .ended
            .lock()
            .unwrap()
            .clone()
            .expect("send_end was called");
        assert_eq!(error.as_deref(), Some(TURN_ERROR_MESSAGE));
        assert!(
            fake.requests().is_empty(),
            "an irreducible prompt must never reach the LLM"
        );
    }

    // Control: the same setup with a 1_000-char hook stays under threshold
    // and completes -- proving the failure above is about the hook's size,
    // not about hooks or a fresh conversation in general.
    {
        let (quinn, conv) = setup_conv(&pool, "chan-g").await;
        let keyring = KeyRing::generate("test");
        seed_capability(
            &pool,
            "rag2",
            "http://rag2.test/mcp",
            &["kubeclaw/on_turn_pre"],
        )
        .await;
        grant(&pool, &quinn, "chan-g", "capability:rag2").await;

        let mut results = HashMap::new();
        results.insert(
            "kubeclaw/on_turn_pre".to_string(),
            CallResult {
                content: serde_json::json!([{"type": "text", "text": "H".repeat(1_000)}]),
                is_error: false, structured_content: None,
            },
        );
        let capabilities = Arc::new(FakeCapability::new(vec![], results));

        let fake = Arc::new(FakeLlm::scripted(vec![reply("ok", 10)]));
        let sink = Arc::new(RecordingSink::default());
        let mut deps = deps_with(&pool, fake.clone(), sink.clone());
        deps.keyring = Some(keyring);
        deps.capabilities = capabilities;
        run(&deps, turn_ctx(conv, quinn, "chan-g", "t-1"), "hi").await;

        let (_, error) = sink
            .ended
            .lock()
            .unwrap()
            .clone()
            .expect("send_end was called");
        assert_eq!(
            error, None,
            "a small hook payload must not push the turn over threshold"
        );
    }

    // A third shape: a conversation with something safe to cut, so `compact` itself succeeds, but the 200_000-char hook alone keeps
    // the estimate over threshold. With multi-pass compaction (cap 8) the turn folds what it can: [u0, a0, hi] -> fold u0 (pass 1)
    // -> [a0, hi] -> fold a0 (pass 2) -> [hi] has no safe cut, so the NEXT pass fails inside `compact` before any LLM call. The
    // turn still fails, never calls the model with the oversized prompt, and persisted exactly the two successful summaries.
    {
        let (rae, conv) = setup_conv(&pool, "chan-i").await;
        append_message(&pool, conv, "user", &serde_json::json!("u0"), None)
            .await
            .unwrap();
        append_message(
            &pool,
            conv,
            "assistant",
            &serde_json::json!([{"type": "text", "text": "a0"}]),
            None,
        )
        .await
        .unwrap();

        let keyring = KeyRing::generate("test");
        seed_capability(
            &pool,
            "rag3",
            "http://rag3.test/mcp",
            &["kubeclaw/on_turn_pre"],
        )
        .await;
        grant(&pool, &rae, "chan-i", "capability:rag3").await;
        let mut results = HashMap::new();
        results.insert(
            "kubeclaw/on_turn_pre".to_string(),
            CallResult {
                content: serde_json::json!([{"type": "text", "text": "H".repeat(200_000)}]),
                is_error: false, structured_content: None,
            },
        );
        let capabilities = Arc::new(FakeCapability::new(vec![], results));

        // Only the two summarise calls are scripted; a main call would find an empty queue (and be recorded first).
        let fake = Arc::new(FakeLlm::scripted(vec![summary("S"), summary("S2")]));
        let sink = Arc::new(RecordingSink::default());
        let mut deps = deps_with(&pool, fake.clone(), sink.clone());
        deps.keyring = Some(keyring);
        deps.capabilities = capabilities;
        run(&deps, turn_ctx(conv, rae, "chan-i", "t-1"), "hi").await;

        let (_, error) = sink
            .ended
            .lock()
            .unwrap()
            .clone()
            .expect("send_end was called");
        assert_eq!(error.as_deref(), Some(TURN_ERROR_MESSAGE));
        assert_eq!(summary_count(&pool, conv).await, 2, "both successful passes persisted before the third found no safe cut");
        let reqs = fake.requests();
        assert_eq!(reqs.len(), 2, "two summariser calls and never the main call on a prompt already known to be oversized");
        assert!(
            reqs.iter().all(|r| r.system.as_deref().is_some_and(|s| s.starts_with(kubeclaw_coordinator::turn::context::SUMMARIZE_TAG))),
            "every request that reached the LLM was a summariser request"
        );
    }
}

#[tokio::test]
async fn a_racing_turns_stale_anchor_over_estimates_and_does_not_loop() {
    let (pool, _container) = test_pool().await;
    let (gwen, conv) = setup_conv(&pool, "chan-h").await;

    // Simulates two turns racing a compaction: `u1`/`a1` are turn A's rows,
    // already summarized; `a2` is turn B's assistant row, measured against
    // the pre-compaction prompt but landing in the database after A's
    // summary insert.
    let u1 = append_message(&pool, conv, "user", &serde_json::json!("u1"), None)
        .await
        .unwrap();
    append_message(
        &pool,
        conv,
        "assistant",
        &serde_json::json!([{"type": "text", "text": "a1"}]),
        Some(60_000),
    )
    .await
    .unwrap();
    let won = insert_summary_if_newer(&pool, conv, "SUMMARY: u1", u1, 1_000, &[], 0, None)
        .await
        .unwrap();
    assert!(won, "the first summary insert must win");
    append_message(
        &pool,
        conv,
        "assistant",
        &serde_json::json!([{"type": "text", "text": "a2"}]),
        Some(60_000),
    )
    .await
    .unwrap();

    let fake = Arc::new(FakeLlm::scripted(vec![summary("S2"), reply("ok", 10)]));
    let sink = Arc::new(RecordingSink::default());
    let deps = deps_with(&pool, fake, sink.clone());
    run(&deps, turn_ctx(conv, gwen, "chan-h", "t-1"), "go").await;

    let (_, error) = sink
        .ended
        .lock()
        .unwrap()
        .clone()
        .expect("send_end was called");
    assert_eq!(
        error, None,
        "the over-estimate must still let the turn succeed"
    );
    assert_eq!(
        summary_count(&pool, conv).await,
        2,
        "exactly one extra compaction"
    );

    // A following turn, with no summarize entry scripted, must not loop --
    // the anchor by now is this turn's own freshly measured assistant row.
    let fake2 = Arc::new(FakeLlm::scripted(vec![reply("ok2", 10)]));
    let sink2 = Arc::new(RecordingSink::default());
    let deps2 = deps_with(&pool, fake2, sink2.clone());
    run(&deps2, turn_ctx(conv, gwen, "chan-h", "t-2"), "go again").await;
    let (_, error2) = sink2
        .ended
        .lock()
        .unwrap()
        .clone()
        .expect("send_end was called");
    assert_eq!(error2, None, "no loop on the following turn");
}

#[test]
fn the_coordinator_refuses_to_start_below_the_minimum_window() {
    let bin = env!("CARGO_BIN_EXE_kubeclaw-coordinator");

    // Below the minimum: the window check is the first thing `run_server`
    // does, before any env var `CoordinatorConfig` reads or DB connection,
    // so this must exit near-instantly regardless of what else this
    // process's environment happens to have set.
    let low = std::process::Command::new(bin)
        .env("KUBECLAW_CONTEXT_WINDOW_TOKENS", "63999")
        .output()
        .expect("spawn coordinator");
    assert!(!low.status.success());
    assert!(String::from_utf8_lossy(&low.stderr).contains("KUBECLAW_CONTEXT_WINDOW_TOKENS"));

    // Control: at the minimum it gets past the window check. It may still
    // exit later for lack of a database (or, in an environment that
    // happens to have one configured, run further still) -- but never
    // because of the window. `run_server` is not guaranteed to exit on its
    // own here, so this is bounded with a kill rather than a blocking
    // `.output()`.
    let mut child = std::process::Command::new(bin)
        .env("KUBECLAW_CONTEXT_WINDOW_TOKENS", "64000")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn coordinator");
    std::thread::sleep(Duration::from_secs(3));
    let _ = child.kill();
    let output = child
        .wait_with_output()
        .expect("collect coordinator output");
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("KUBECLAW_CONTEXT_WINDOW_TOKENS"),
        "a window at the minimum must never fail on the window check"
    );
}

/// `KUBECLAW_MAX_OUTPUT_TOKENS` and `KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES` are parsed right after the window, before any DB work, so a bad
/// value exits near-instantly with a message naming the variable (docs/specs/2026-10-29-v2-small-interface-items.md B2, C2).
#[test]
fn the_coordinator_refuses_to_start_on_an_unusable_output_limit_or_large_attachment_limit() {
    let bin = env!("CARGO_BIN_EXE_kubeclaw-coordinator");
    let run = |envs: &[(&str, &str)]| {
        let o = std::process::Command::new(bin)
            .env_remove("KUBECLAW_MAX_OUTPUT_TOKENS")
            .env_remove("KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES")
            .env_remove("KUBECLAW_CONTEXT_WINDOW_TOKENS")
            .envs(envs.iter().copied())
            .output()
            .expect("spawn coordinator");
        (o.status.success(), String::from_utf8_lossy(&o.stderr).to_string())
    };
    for (envs, needle) in [
        (vec![("KUBECLAW_MAX_OUTPUT_TOKENS", "255")], "KUBECLAW_MAX_OUTPUT_TOKENS=255 is below the minimum of 256"),
        (vec![("KUBECLAW_MAX_OUTPUT_TOKENS", "abc")], "KUBECLAW_MAX_OUTPUT_TOKENS"),
        (
            // a quarter of the minimum window is 16000: 20000 names BOTH variables
            vec![("KUBECLAW_CONTEXT_WINDOW_TOKENS", "64000"), ("KUBECLAW_MAX_OUTPUT_TOKENS", "20000")],
            "a quarter of KUBECLAW_CONTEXT_WINDOW_TOKENS=64000",
        ),
        (vec![("KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES", "5242879")], "KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES=5242879 is below the minimum"),
        (vec![("KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES", "67108865")], "KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES=67108865 is above the maximum"),
        (vec![("KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES", "lots")], "KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES"),
    ] {
        let (ok, stderr) = run(&envs);
        assert!(!ok, "{envs:?} must not start");
        assert!(stderr.contains(needle), "{envs:?}: wanted {needle:?} in {stderr}");
    }
    // Control: both at their boundary values get past the parse (the process may still exit later for lack of a database; it never
    // names these variables). Bounded with a kill, as in the window test above.
    let mut child = std::process::Command::new(bin)
        .env("KUBECLAW_MAX_OUTPUT_TOKENS", "50000")
        .env("KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES", "67108864")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn coordinator");
    std::thread::sleep(Duration::from_secs(3));
    let still_running = matches!(child.try_wait(), Ok(None));
    let _ = child.kill();
    let output = child.wait_with_output().expect("collect coordinator output");
    let stderr = String::from_utf8_lossy(&output.stderr);
    // Without a database env the binary exits at the next startup step (`KUBECLAW_DATABASE_URL must be set`), which is itself proof it
    // got past the parse; with one configured it is still running. Either way the control saw the binary run PAST the two parses.
    assert!(
        still_running || stderr.contains("KUBECLAW_DATABASE_URL must be set"),
        "the binary must get past the parse (still running, or failing at the database step), else this control proves nothing: {stderr}"
    );
    assert!(
        !stderr.contains("KUBECLAW_MAX_OUTPUT_TOKENS") && !stderr.contains("KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES"),
        "boundary values must never fail their own check: {stderr}"
    );
}

/// F14 (docs/specs/2026-09-24-v2-m2d-findings.md): a row `render` elides
/// AND whose containing exchange is folded past the cut ends up in
/// `conversation_summary.retained_message_ids`, AND in the framed
/// summary's own retained-ids line on the very next prompt. `c1`'s
/// argument is deliberately huge (mirrors `a_multi_tool_group_survives_a_
/// cut_intact`'s own engineering above): it inflates the ASSISTANT row
/// carrying the tool_use (never capped by render) enough that keeping
/// everything from right after it (`choose_cut`'s first candidate) would
/// blow the W/4 tail budget, forcing the cut past the whole exchange --
/// which is exactly what makes the oversized tool_result's own elided id
/// land BEFORE the cut, not in the kept tail.
#[tokio::test]
async fn compaction_over_an_elided_row_retains_its_id_and_a_control_with_no_elided_row_retains_nothing(
) {
    let (pool, _container) = test_pool().await;

    // Control FIRST: an ordinary compaction with nothing ever elided.
    {
        let (bob, conv) = setup_conv(&pool, "chan-retain-control").await;
        let fake = Arc::new(FakeLlm::scripted(vec![
            reply("a", 60_000),
            summary("SUMMARY: earlier"),
            reply("b", 10),
        ]));
        let sink = Arc::new(RecordingSink::default());
        let deps = deps_with(&pool, fake.clone(), sink);
        run(
            &deps,
            turn_ctx(conv, bob, "chan-retain-control", "t-1"),
            "one",
        )
        .await;
        run(
            &deps,
            turn_ctx(conv, bob, "chan-retain-control", "t-2"),
            "two",
        )
        .await;

        let retained: Vec<i64> = sqlx::query_scalar(
            "SELECT retained_message_ids FROM conversation_summary s \
             JOIN conversation c ON c.id = s.conversation_id \
             WHERE c.conversation_ref = 'thread-1' AND c.channel_instance_id = $1",
        )
        .bind("chan-retain-control")
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(retained.is_empty(), "nothing was ever elided");

        let reqs = fake.requests();
        let after = reqs.last().unwrap();
        assert!(
            !first_text(after).contains("Full content retained"),
            "no retained line with nothing to retain"
        );
    }

    let (mia, conv) = setup_conv(&pool, "chan-retain").await;
    insert_tool(&pool, "big_tool").await;
    grant(&pool, &mia, "chan-retain", "tool:big_tool").await;

    let mut canned = HashMap::new();
    let oversized = "R".repeat(40_000);
    canned.insert(
        "big_tool".to_string(),
        JobResult::Ok(
            serde_json::json!({"content": [{"type": "text", "text": oversized}], "isError": false}),
        ),
    );
    let jobs = Arc::new(FakeJobRunner::new(canned));

    let big_arg = serde_json::json!({"data": "X".repeat(70_000)});
    let fake = Arc::new(FakeLlm::scripted(vec![
        vec![
            StreamEvent::usage(1_000, None),
            StreamEvent::ToolCall {
                id: "c1".to_string(),
                name: "big_tool".to_string(),
                arguments: big_arg,
            },
            StreamEvent::End {
                stop_reason: "tool_use".into(),
            },
        ],
        reply("first-turn-done", 60_000),
        summary("SUMMARY: fold"),
        reply("done", 10),
    ]));
    let sink = Arc::new(RecordingSink::default());
    let mut deps = deps_with(&pool, fake.clone(), sink.clone());
    deps.jobs = jobs;
    run(&deps, turn_ctx(conv, mia, "chan-retain", "t-1"), "go").await;
    run(&deps, turn_ctx(conv, mia, "chan-retain", "t-2"), "again").await;

    let (_, error) = sink
        .ended
        .lock()
        .unwrap()
        .clone()
        .expect("send_end was called");
    assert_eq!(error, None);

    let tool_row_id: i64 = sqlx::query_scalar(
        "SELECT m.id FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.conversation_ref = 'thread-1' AND c.channel_instance_id = $1 AND m.role = 'tool'",
    )
    .bind("chan-retain")
    .fetch_one(&pool)
    .await
    .unwrap();

    let retained: Vec<i64> = sqlx::query_scalar(
        "SELECT retained_message_ids FROM conversation_summary s \
         JOIN conversation c ON c.id = s.conversation_id \
         WHERE c.conversation_ref = 'thread-1' AND c.channel_instance_id = $1",
    )
    .bind("chan-retain")
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        retained,
        vec![tool_row_id],
        "the elided tool row, folded past the cut, must be retained"
    );

    let reqs = fake.requests();
    let after_compaction = reqs.last().unwrap();
    let text = first_text(after_compaction);
    assert!(
        text.contains(&format!(
            "Full content retained (not shown) for messages: {tool_row_id}"
        )),
        "the retained line must name the row: {text}"
    );
}

/// F14 control: a row `render` elides but which is STILL IN THE KEPT TAIL
/// after `choose_cut` (never folded away, because the tail as a whole
/// still fits W/4 with room to spare) must NOT appear in
/// `retained_message_ids` yet -- only rows the summary actually covers do.
#[tokio::test]
async fn an_elided_row_still_in_the_kept_tail_is_not_yet_retained() {
    let (pool, _container) = test_pool().await;
    let (nia, conv) = setup_conv(&pool, "chan-retain-tail").await;
    insert_tool(&pool, "big_tool").await;
    grant(&pool, &nia, "chan-retain-tail", "tool:big_tool").await;

    let mut canned = HashMap::new();
    let oversized = "R".repeat(40_000);
    canned.insert(
        "big_tool".to_string(),
        JobResult::Ok(
            serde_json::json!({"content": [{"type": "text", "text": oversized}], "isError": false}),
        ),
    );
    let jobs = Arc::new(FakeJobRunner::new(canned));

    let fake = Arc::new(FakeLlm::scripted(vec![
        // Turn 1: a small-usage exchange that puts an oversized tool
        // result into history WITHOUT crossing the compaction threshold.
        vec![
            StreamEvent::usage(100, None),
            StreamEvent::ToolCall {
                id: "c1".to_string(),
                name: "big_tool".to_string(),
                arguments: serde_json::json!({}),
            },
            StreamEvent::End {
                stop_reason: "tool_use".into(),
            },
        ],
        reply("first-turn-done", 100),
        // Turn 2: crosses threshold, so turn 3's `build_prompt` compacts.
        reply("second-turn-done", 60_000),
        summary("SUMMARY: fold"),
        reply("third-done", 10),
    ]));
    let sink = Arc::new(RecordingSink::default());
    let mut deps = deps_with(&pool, fake.clone(), sink.clone());
    deps.jobs = jobs;
    run(&deps, turn_ctx(conv, nia, "chan-retain-tail", "t-1"), "one").await;
    run(&deps, turn_ctx(conv, nia, "chan-retain-tail", "t-2"), "two").await;
    run(
        &deps,
        turn_ctx(conv, nia, "chan-retain-tail", "t-3"),
        "three",
    )
    .await;

    let (_, error) = sink
        .ended
        .lock()
        .unwrap()
        .clone()
        .expect("send_end was called");
    assert_eq!(error, None);

    assert_eq!(
        summary_count(&pool, conv).await,
        1,
        "exactly one compaction, triggered by turn 2's usage"
    );

    let tool_row_id: i64 = sqlx::query_scalar(
        "SELECT m.id FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.conversation_ref = 'thread-1' AND c.channel_instance_id = $1 AND m.role = 'tool'",
    )
    .bind("chan-retain-tail")
    .fetch_one(&pool)
    .await
    .unwrap();

    let retained: Vec<i64> = sqlx::query_scalar(
        "SELECT retained_message_ids FROM conversation_summary s \
         JOIN conversation c ON c.id = s.conversation_id \
         WHERE c.conversation_ref = 'thread-1' AND c.channel_instance_id = $1",
    )
    .bind("chan-retain-tail")
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        !retained.contains(&tool_row_id),
        "a row still in the kept tail (render-capped on every prompt regardless) \
         must not be listed as retained yet: {retained:?}"
    );
}

/// F14: a second compaction keeps the union, never drops the first
/// compaction's retained ids.
#[tokio::test]
async fn a_second_compaction_keeps_the_union_of_retained_ids() {
    let (pool, _container) = test_pool().await;
    let (theo, conv) = setup_conv(&pool, "chan-retain-union").await;
    insert_tool(&pool, "big_tool_a").await;
    insert_tool(&pool, "big_tool_b").await;
    grant(&pool, &theo, "chan-retain-union", "tool:big_tool_a").await;
    grant(&pool, &theo, "chan-retain-union", "tool:big_tool_b").await;

    let mut canned = HashMap::new();
    canned.insert(
        "big_tool_a".to_string(),
        JobResult::Ok(
            serde_json::json!({"content": [{"type": "text", "text": "A".repeat(40_000)}], "isError": false}),
        ),
    );
    canned.insert(
        "big_tool_b".to_string(),
        JobResult::Ok(
            serde_json::json!({"content": [{"type": "text", "text": "B".repeat(40_000)}], "isError": false}),
        ),
    );
    let jobs = Arc::new(FakeJobRunner::new(canned));

    let big_arg = || serde_json::json!({"data": "X".repeat(70_000)});
    let fake = Arc::new(FakeLlm::scripted(vec![
        // First compaction, folding big_tool_a's result.
        vec![
            StreamEvent::usage(1_000, None),
            StreamEvent::ToolCall {
                id: "ca".to_string(),
                name: "big_tool_a".to_string(),
                arguments: big_arg(),
            },
            StreamEvent::End {
                stop_reason: "tool_use".into(),
            },
        ],
        reply("a-done", 60_000),
        summary("SUMMARY: fold-a"),
        reply("mid", 10),
        // Second compaction, folding big_tool_b's result.
        vec![
            StreamEvent::usage(1_000, None),
            StreamEvent::ToolCall {
                id: "cb".to_string(),
                name: "big_tool_b".to_string(),
                arguments: big_arg(),
            },
            StreamEvent::End {
                stop_reason: "tool_use".into(),
            },
        ],
        reply("b-done", 60_000),
        summary("SUMMARY: fold-b"),
        reply("done", 10),
    ]));
    let sink = Arc::new(RecordingSink::default());
    let mut deps = deps_with(&pool, fake.clone(), sink.clone());
    deps.jobs = jobs;
    run(
        &deps,
        turn_ctx(conv, theo, "chan-retain-union", "t-1"),
        "go-a",
    )
    .await;
    run(
        &deps,
        turn_ctx(conv, theo, "chan-retain-union", "t-2"),
        "mid",
    )
    .await;
    run(
        &deps,
        turn_ctx(conv, theo, "chan-retain-union", "t-3"),
        "go-b",
    )
    .await;
    run(
        &deps,
        turn_ctx(conv, theo, "chan-retain-union", "t-4"),
        "next",
    )
    .await;

    let (_, error) = sink
        .ended
        .lock()
        .unwrap()
        .clone()
        .expect("send_end was called");
    assert_eq!(error, None);
    assert_eq!(summary_count(&pool, conv).await, 2);

    let tool_row_ids: Vec<i64> = sqlx::query_scalar(
        "SELECT m.id FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.conversation_ref = 'thread-1' AND c.channel_instance_id = $1 AND m.role = 'tool' \
         ORDER BY m.id",
    )
    .bind("chan-retain-union")
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(tool_row_ids.len(), 2, "both oversized tool rows exist");

    let latest_retained: Vec<i64> = sqlx::query_scalar(
        "SELECT retained_message_ids FROM conversation_summary s \
         JOIN conversation c ON c.id = s.conversation_id \
         WHERE c.conversation_ref = 'thread-1' AND c.channel_instance_id = $1 \
         ORDER BY covers_through_message_id DESC LIMIT 1",
    )
    .bind("chan-retain-union")
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        latest_retained, tool_row_ids,
        "the second compaction's retained set must be the UNION, both rows present"
    );
}

// ---------- multi-pass compaction (docs/specs/2026-10-30-v2-conversation-context.md section 10) ----------

/// A user row of exactly 20 000 chars (5 001 tokens) starting with `marker`, with the adapter's native id `nid`.
async fn big_row(pool: &PgPool, conv: ConversationId, marker: &str, nid: &str) -> i64 {
    let text = format!("{marker}{}", "x".repeat(20_000 - marker.len()));
    sqlx::query_scalar(
        "INSERT INTO message (conversation_id, role, content, native_message_id) VALUES ($1, 'user', $2, $3) RETURNING id",
    )
    .bind(conv.0)
    .bind(serde_json::json!(text))
    .bind(nid)
    .fetch_one(pool)
    .await
    .unwrap()
}

fn is_summarise(req: &CompletionRequest) -> bool {
    req.system.as_deref().is_some_and(|s| s.starts_with(SUMMARIZE_TAG))
}

fn request_tokens(req: &CompletionRequest) -> u64 {
    req.messages.iter().map(|m| kubeclaw_coordinator::turn::context::tokens_of(&m.content)).sum()
}

async fn covers(pool: &PgPool, conv: ConversationId) -> Vec<i64> {
    sqlx::query_scalar("SELECT covers_through_message_id FROM conversation_summary WHERE conversation_id = $1 ORDER BY id")
        .bind(conv.0)
        .fetch_all(pool)
        .await
        .unwrap()
}

/// THE wedge: a long conversation whose latest summary was just deleted by a retraction. Every summariser request stays within W/2,
/// the cut strictly advances, and the turn reaches its main call.
#[tokio::test]
async fn after_summary_deletion_a_long_conversation_converges_over_multiple_passes() {
    let (pool, _c) = test_pool().await;
    let (principal, conv) = setup_conv(&pool, "chan-m").await;
    let mut ids = Vec::new();
    for i in 0..24 {
        ids.push(big_row(&pool, conv, &format!("row{i:02}-"), &format!("m{i}")).await);
    }
    // a summary over the whole history, then a retraction of row 5 deletes it: no summary, 24 unsummarised rows (~115 000 tokens)
    assert!(insert_summary_if_newer(&pool, conv, "S0", ids[23], 1, &[], 0, None).await.unwrap());
    retract_message(&pool, "chan-m", "thread-1", "m5").await.unwrap();
    assert_eq!(summary_count(&pool, conv).await, 0, "the retraction deleted the covering summary");

    let fake = Arc::new(FakeLlm::scripted(vec![summary("S1"), summary("S2"), summary("S3"), reply("done", 10)]));
    let sink = Arc::new(RecordingSink::default());
    let deps = deps_with(&pool, fake.clone(), sink.clone());
    run_long(&deps, turn_ctx(conv, principal, "chan-m", "t-1"), "go").await;

    let (text, error) = sink.ended.lock().unwrap().clone().expect("send_end was called");
    assert_eq!((text.as_str(), error), ("done", None), "the turn reached its main call: no wedge");
    let reqs = fake.requests();
    assert_eq!(reqs.len(), 4, "three summariser passes and the main call");
    for (i, r) in reqs[..3].iter().enumerate() {
        assert!(is_summarise(r), "request {i} is a summariser request");
        assert!(request_tokens(r) <= 32_000, "request {i}: {} tokens exceeds W/2", request_tokens(r));
    }
    assert!(!is_summarise(&reqs[3]), "the last request is the turn's own");
    let c = covers(&pool, conv).await;
    assert_eq!(c.len(), 3);
    assert!(c.windows(2).all(|w| w[0] < w[1]), "covers_through strictly increases: {c:?}");
    assert!(
        reqs[1].messages[0].content.as_str().unwrap().strip_prefix(CARRIED_SUMMARY_LINE).is_some_and(|t| t.starts_with(SUMMARY_FRAME)) && first_text(&reqs[1]).contains("S1"),
        "each pass starts from the previous pass's summary"
    );
    assert!(
        reqs[0].messages.iter().any(|m| m.content.to_string().contains("[message retracted by the sender]")),
        "row 5 sits inside pass 1's input (rows 0-5 are the first six) as the placeholder, never its text"
    );
}

/// 60 big rows need 9 passes at 6 rows per pass: the turn stops at 8 with the irreducible error, every successful pass persisted
/// its summary, and the NEXT turn resumes and finishes.
#[tokio::test]
async fn a_conversation_that_exhausts_eight_passes_errors_and_the_next_turn_resumes() {
    let (pool, _c) = test_pool().await;
    let (principal, conv) = setup_conv(&pool, "chan-c").await;
    for i in 0..60 {
        big_row(&pool, conv, &format!("row{i:02}-"), &format!("m{i}")).await;
    }
    let fake = Arc::new(FakeLlm::scripted((1..=8).map(|i| summary(&format!("S{i}"))).collect()));
    let sink = Arc::new(RecordingSink::default());
    let deps = deps_with(&pool, fake.clone(), sink.clone());
    run_long(&deps, turn_ctx(conv, principal, "chan-c", "t-1"), "go").await;
    let (_, error) = sink.ended.lock().unwrap().clone().expect("send_end was called");
    assert_eq!(error.as_deref(), Some(TURN_ERROR_MESSAGE), "the cap ends the turn with the existing irreducible error");
    let reqs = fake.requests();
    assert_eq!(reqs.len(), 8, "exactly the cap, and no main call: a 9th pass never calls the summariser");
    assert!(reqs.iter().all(is_summarise));
    assert_eq!(summary_count(&pool, conv).await, 8, "every successful pass persisted its summary");

    let fake2 = Arc::new(FakeLlm::scripted(vec![summary("S9"), reply("resumed", 10)]));
    let sink2 = Arc::new(RecordingSink::default());
    let deps2 = deps_with(&pool, fake2.clone(), sink2.clone());
    run_long(&deps2, turn_ctx(conv, principal, "chan-c", "t-2"), "go again").await;
    let (text, error) = sink2.ended.lock().unwrap().clone().expect("send_end was called");
    assert_eq!((text.as_str(), error), ("resumed", None), "the next turn resumes where this one stopped");
    assert_eq!(fake2.requests().len(), 2, "one more summariser pass and the main call");
    assert_eq!(summary_count(&pool, conv).await, 9);
}

/// Retracts one row (a different one each time) on every summariser call, BEFORE delegating: the summary the pass then computes is
/// stale (it was built from the pre-retraction text).
struct RetractDuringSummarise {
    inner: FakeLlm,
    pool: PgPool,
    calls: std::sync::atomic::AtomicUsize,
    /// how many summariser calls (from the first) retract a row
    retract_first: usize,
}

#[async_trait::async_trait]
impl LlmProvider for RetractDuringSummarise {
    async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        if is_summarise(&req) {
            let k = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if k < self.retract_first {
                retract_message(&self.pool, "chan-r", "thread-1", &format!("m{}", 3 + k)).await?;
            }
        }
        self.inner.complete(req).await
    }
}

#[tokio::test]
async fn a_pass_lost_to_a_retraction_is_discarded_and_counts_against_the_cap() {
    let (pool, _c) = test_pool().await;
    let (principal, conv) = setup_conv(&pool, "chan-r").await;
    for i in 0..24 {
        let marker = if i == 3 { "SECRET-3-".to_string() } else { format!("row{i:02}-") };
        big_row(&pool, conv, &marker, &format!("m{i}")).await;
    }
    let llm = Arc::new(RetractDuringSummarise {
        inner: FakeLlm::scripted(vec![summary("S1-stale"), summary("S1"), summary("S2"), summary("S3"), reply("done", 10)]),
        pool: pool.clone(),
        calls: Default::default(),
        retract_first: 1,
    });
    let sink = Arc::new(RecordingSink::default());
    let mut deps = deps_with(&pool, Arc::new(FakeLlm::scripted(vec![])), sink.clone());
    deps.llm = llm.clone();
    run_long(&deps, turn_ctx(conv, principal, "chan-r", "t-1"), "go").await;
    let (text, error) = sink.ended.lock().unwrap().clone().expect("send_end was called");
    assert_eq!((text.as_str(), error), ("done", None));
    let reqs = llm.inner.requests();
    assert_eq!(reqs.len(), 5, "pass 1 (lost), then three winning passes, then the main call");
    assert!(first_text_all(&reqs[0]).contains("SECRET-3-"), "pass 1 summarised the pre-retraction text");
    assert!(
        !reqs[1].messages.iter().any(|m| m.content.to_string().contains("SECRET-3-")),
        "pass 2 was rebuilt from the reloaded context: the retracted text is gone"
    );
    assert!(reqs[1].messages.iter().any(|m| m.content.to_string().contains("[message retracted by the sender]")));
    assert_eq!(summary_count(&pool, conv).await, 3, "the stale pass-1 summary was discarded, never persisted");
    let epoch: i32 = sqlx::query_scalar("SELECT retraction_epoch FROM conversation WHERE id = $1").bind(conv.0).fetch_one(&pool).await.unwrap();
    assert_eq!(epoch, 1);
    let stored: Vec<String> = sqlx::query_scalar("SELECT content FROM conversation_summary WHERE conversation_id = $1 ORDER BY id").bind(conv.0).fetch_all(&pool).await.unwrap();
    assert!(!stored.contains(&"S1-stale".to_string()), "{stored:?}");
}

fn first_text_all(req: &CompletionRequest) -> String {
    req.messages.iter().map(|m| m.content.to_string()).collect::<Vec<_>>().join("\n")
}

/// A retraction landing during EVERY pass loses every pass: 8 summariser calls, nothing persisted, the turn ends at the cap. The
/// next turn (no more retractions) converges. Bounded, as spec 17 accepts.
#[tokio::test]
async fn a_stream_of_retractions_that_loses_every_pass_ends_the_turn_at_the_cap() {
    let (pool, _c) = test_pool().await;
    let (principal, conv) = setup_conv(&pool, "chan-r").await;
    for i in 0..24 {
        big_row(&pool, conv, &format!("row{i:02}-"), &format!("m{i}")).await;
    }
    let llm = Arc::new(RetractDuringSummarise {
        inner: FakeLlm::scripted((1..=8).map(|i| summary(&format!("S{i}"))).collect()),
        pool: pool.clone(),
        calls: Default::default(),
        retract_first: 8,
    });
    let sink = Arc::new(RecordingSink::default());
    let mut deps = deps_with(&pool, Arc::new(FakeLlm::scripted(vec![])), sink.clone());
    deps.llm = llm.clone();
    run_long(&deps, turn_ctx(conv, principal, "chan-r", "t-1"), "go").await;
    let (_, error) = sink.ended.lock().unwrap().clone().expect("send_end was called");
    assert_eq!(error.as_deref(), Some(TURN_ERROR_MESSAGE));
    assert_eq!(llm.inner.requests().len(), 8, "8 passes, all lost");
    assert_eq!(summary_count(&pool, conv).await, 0, "nothing stale was persisted");
    // Positive control: with the stream stopped the same conversation converges. Rows m3..m10 are placeholders by now (tiny), so the
    // remaining history is 16 big rows + 8 tiny ones + two "go" rows: pass 1 folds rows 0..13 (3 big + 8 placeholders of 9 tokens + 3 big = 30 078 tokens,
    // one more big row would make 35 079 > 31 992), leaving 10 big rows (50 010 > 48 000); pass 2 folds 6 more, leaving 4 (20 004).
    // So EXACTLY two summariser requests and the main call are consumed.
    let fake = Arc::new(FakeLlm::scripted(vec![summary("A"), summary("B"), reply("done", 10)]));
    let sink2 = Arc::new(RecordingSink::default());
    run_long(&deps_with(&pool, fake.clone(), sink2.clone()), turn_ctx(conv, principal, "chan-r", "t-2"), "go").await;
    assert_eq!(sink2.ended.lock().unwrap().clone().unwrap(), ("done".to_string(), None));
    let reqs = fake.requests();
    assert_eq!(reqs.len(), 3, "two passes and the main call");
    assert!(is_summarise(&reqs[0]) && is_summarise(&reqs[1]) && !is_summarise(&reqs[2]));
    assert_eq!(summary_count(&pool, conv).await, 2);
    assert!(reqs[0].messages.iter().any(|m| m.content.to_string().contains("[message retracted by the sender]")), "the placeholders are inside pass 1's input");
}
