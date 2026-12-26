use futures::stream;
use kubeclaw_broker::KeyRing;
use kubeclaw_coordinator::ids::TurnId;
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
use kubeclaw_coordinator::llm::{
    AnthropicProvider, CompletionRequest, CompletionStream, FakeLlm, LlmProvider, StreamEvent,
};
use kubeclaw_coordinator::turn::tools::BuiltinTool;
use kubeclaw_coordinator::turn::{
    run_turn, OutboundSink, TurnContext, TurnDeps, TURN_ERROR_MESSAGE,
};
use kubeclaw_coordinator::FakeCapability;
use kubeclaw_coordinator::RouteOutcome;
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::PrincipalId;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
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

#[derive(Default)]
struct RecordingSink {
    chunks: Mutex<Vec<String>>,
    ended: Mutex<Option<(String, Option<String>)>>,
    /// `(turn_id, conversation_ref)` recorded by `send_start`, or `None` if
    /// it was never called -- added for the `send_start`-before-`send_end`
    /// regression test below; every pre-existing test in this
    /// file ignores this field.
    started: Mutex<Option<(String, String)>>,
    /// Push-only record of which `send_*` method fired, in call order --
    /// `"start"`/`"chunk"`/`"end"` -- so a test can assert not just THAT
    /// `send_start` was called, but that it came strictly before
    /// `send_end`.
    call_order: Mutex<Vec<&'static str>>,
}

#[async_trait::async_trait]
impl OutboundSink for RecordingSink {
    fn bind_turn(&self, _turn_id: &str, _instance_id: &str) {}
    async fn send_start(&self, turn_id: &str, conversation_ref: &str) -> anyhow::Result<()> {
        *self.started.lock().unwrap() = Some((turn_id.to_string(), conversation_ref.to_string()));
        self.call_order.lock().unwrap().push("start");
        Ok(())
    }
    async fn send_chunk(&self, _turn_id: &str, text_delta: &str) -> anyhow::Result<()> {
        self.chunks.lock().unwrap().push(text_delta.to_string());
        self.call_order.lock().unwrap().push("chunk");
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
        self.call_order.lock().unwrap().push("end");
        // Simulates a live, connected channel -- these tests assert on what
        // was recorded, not on routing, so `Delivered` is the simplest
        // outcome that keeps this a faithful stand-in.
        Ok(RouteOutcome::Delivered)
    }
}

/// Wraps a real `LlmProvider` and records the tool names each request
/// carried, without needing `CompletionRequest` to be `Clone`.
struct CapturingLlm<L> {
    inner: L,
    seen_tool_names: Mutex<Vec<Vec<String>>>,
}

#[async_trait::async_trait]
impl<L: LlmProvider + Send + Sync> LlmProvider for CapturingLlm<L> {
    async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        let names = req.tools.iter().map(|t| t.name.clone()).collect();
        self.seen_tool_names.lock().unwrap().push(names);
        self.inner.complete(req).await
    }

    fn supports_images(&self) -> bool {
        self.inner.supports_images()
    }

    fn supports_document(&self, mime: &str) -> bool {
        self.inner.supports_document(mime)
    }
}

#[derive(Default)]
struct FakeBuiltin {
    seen_group_sizes: Mutex<Vec<usize>>,
}

#[async_trait::async_trait]
impl BuiltinTool for FakeBuiltin {
    fn name(&self) -> &'static str {
        "kubeclaw/fake_builtin"
    }
    fn description(&self) -> &'static str {
        "a fake coordinator built-in for tests"
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    async fn call(
        &self,
        _ctx: &TurnContext,
        _arguments: serde_json::Value,
        meta: kubeclaw_coordinator::turn::tools::CallMeta,
    ) -> anyhow::Result<serde_json::Value> {
        self.seen_group_sizes.lock().unwrap().push(meta.group_size);
        Ok(
            serde_json::json!({"content": [{"type": "text", "text": "builtin ran"}], "isError": false}),
        )
    }
}

#[tokio::test]
async fn run_turn_streams_a_tool_using_reply_and_only_shows_the_model_authorized_tools() {
    let (pool, _container) = test_pool().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, "chan-a").await;
    insert_tool(&pool, "echo_tool").await;
    insert_tool(&pool, "secret_tool").await; // alice is never granted this one

    // Alice may invoke echo_tool and the fake builtin; the channel ceiling
    // matches her grant exactly (never wider than needed for this test).
    grant_role(
        &pool,
        "user",
        &alice.0.to_string(),
        "invoke",
        "tool:echo_tool",
    )
    .await;
    grant_role(
        &pool,
        "user",
        &alice.0.to_string(),
        "invoke",
        "tool:kubeclaw/fake_builtin",
    )
    .await;
    grant_role(
        &pool,
        "channel_instance",
        "chan-a",
        "invoke",
        "tool:echo_tool",
    )
    .await;
    grant_role(
        &pool,
        "channel_instance",
        "chan-a",
        "invoke",
        "tool:kubeclaw/fake_builtin",
    )
    .await;

    let conv = load_or_create_conversation(&pool, "chan-a", "thread-1")
        .await
        .expect("load_or_create");

    let mut canned = HashMap::new();
    canned.insert(
        "echo_tool".to_string(),
        JobResult::Ok(
            serde_json::json!({"content": [{"type": "text", "text": "echoed"}], "isError": false}),
        ),
    );
    let jobs = Arc::new(FakeJobRunner::new(canned));

    let llm = FakeLlm::scripted(vec![
        vec![
            StreamEvent::ToolCall {
                id: "call-1".to_string(),
                name: "echo_tool".to_string(),
                arguments: serde_json::json!({"x": 1}),
            },
            StreamEvent::End {
                stop_reason: "tool_use".to_string(),
            },
        ],
        vec![
            StreamEvent::TextDelta("hello ".to_string()),
            StreamEvent::TextDelta("world".to_string()),
            StreamEvent::End {
                stop_reason: "end_turn".to_string(),
            },
        ],
    ]);
    let capturing = Arc::new(CapturingLlm {
        inner: llm,
        seen_tool_names: Mutex::new(Vec::new()),
    });

    let sink = Arc::new(RecordingSink::default());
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
        policy: Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool.clone())),
        llm: capturing.clone(),
        jobs,
        outbound: sink.clone(),
        builtins: vec![Arc::new(FakeBuiltin::default())],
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
    };
    let ctx = TurnContext {
        started_via: None,
        kind: kubeclaw_coordinator::turn::TurnKind::Inbound,
        native_identity: None,
        native_message_id: None,
        origin: Default::default(),
        conversation: conv,
        principal: alice,
        channel_instance: "chan-a".to_string(),
        conversation_ref: "thread-1".to_string(),
        turn_id: TurnId("t-1".to_string()),
    };

    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        run_turn(&deps, ctx, Some("hi".to_string()), Vec::new()),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn");

    // Positive + negative control on step 6: echo_tool and the builtin were
    // offered to the model; secret_tool -- never granted -- was not.
    {
        let seen = capturing.seen_tool_names.lock().unwrap();
        assert!(
            seen[0].contains(&"echo_tool".to_string()),
            "granted registry tool must be visible"
        );
        assert!(
            seen[0].contains(&"kubeclaw/fake_builtin".to_string()),
            "granted builtin must be visible alongside registry tools"
        );
        assert!(
            !seen[0].contains(&"secret_tool".to_string()),
            "ungranted tool must be invisible to the model"
        );
    }

    let (final_text, error) = sink
        .ended
        .lock()
        .unwrap()
        .clone()
        .expect("send_end was called");
    assert_eq!(final_text, "hello world");
    assert_eq!(error, None);
    assert_eq!(sink.chunks.lock().unwrap().join(""), "hello world");

    let history = kubeclaw_store::conversation::load_context(&pool, conv)
        .await
        .expect("history")
        .messages;
    assert!(
        history.len() >= 3,
        "user, assistant(tool_call), tool result, assistant(text) all persisted"
    );
}

/// Regression test: `run_turn_body` used to call
/// `OutboundSink::send_start` only once the prompt was built (step 8),
/// well after the quota check (step 5). `run_turn`'s own wrapper sends a
/// terminal `OutboundEnd` on every exit path, success or `?`-propagated
/// error alike -- so a quota-denied turn (here, the anonymous fail-closed
/// rule `anonymous.rs`'s own
/// `anonymous_is_denied_when_no_quota_bucket_exists` exercises via
/// `check_and_consume` directly) produced an `OutboundEnd` with NO matching
/// `OutboundStart`. Every real channel adapter's own `turn_id ->
/// conversation_ref` binding is populated ONLY from `OutboundStart`
/// (`reference/channel-matrix`'s `TurnRooms`, `reference/channel-irc`'s
/// `TurnTargets`), so that `OutboundEnd` was logged "no known target" and
/// silently dropped -- discovered live proving the IRC channel's e2e
/// negative case, where an unlinked user's not-permitted refusal never
/// reached the channel at all.
///
/// Unlike `anonymous.rs`'s own coverage (which calls `check_and_consume`
/// and renders `AnonymousQuotaDenied`/`TURN_ERROR_MESSAGE` in isolation),
/// this drives a REAL turn through `run_turn` end to end with a recording
/// sink, so it is the ordering of `send_start` vs `send_end` -- not just
/// their rendered text -- that is under test.
#[tokio::test]
async fn a_quota_denied_turn_still_gets_an_outbound_start_before_its_terminal_end() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-anon").await;

    let conv = load_or_create_conversation(&pool, "chan-anon", "thread-1")
        .await
        .expect("load_or_create");

    // Never actually called: the quota check must deny (and send_end) the
    // turn before step 8 ever reaches the LLM. An empty script makes any
    // unexpected call fail loudly rather than silently succeeding.
    let llm = FakeLlm::scripted(vec![]);
    let sink = Arc::new(RecordingSink::default());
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
        policy: Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool.clone())),
        llm: Arc::new(llm),
        jobs: Arc::new(FakeJobRunner::new(HashMap::new())),
        outbound: sink.clone(),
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
    };
    let ctx = TurnContext {
        started_via: None,
        kind: kubeclaw_coordinator::turn::TurnKind::Inbound,
        native_identity: None,
        native_message_id: None,
        origin: Default::default(),
        conversation: conv,
        // Anonymous, with no quota_bucket row provisioned anywhere for it
        // (neither principal- nor channel-scoped) -- `check_and_consume`'s
        // fail-closed carve-out for `ANONYMOUS_PRINCIPAL` (architecture
        // §4.2) denies this turn before step 6 ever runs.
        principal: PrincipalId(kubeclaw_store::ANONYMOUS_PRINCIPAL),
        channel_instance: "chan-anon".to_string(),
        conversation_ref: "thread-1".to_string(),
        turn_id: TurnId("t-anon".to_string()),
    };

    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        run_turn(&deps, ctx, Some("hi".to_string()), Vec::new()),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn");

    assert_eq!(
        sink.call_order.lock().unwrap().as_slice(),
        ["start", "end"],
        "send_start must be recorded, and strictly before send_end, even on a quota-denied turn"
    );
    let started = sink
        .started
        .lock()
        .unwrap()
        .clone()
        .expect("send_start must have been called at all");
    assert_eq!(
        started,
        ("t-anon".to_string(), "thread-1".to_string()),
        "send_start must carry this turn's own turn_id and conversation_ref"
    );

    let (final_text, error) = sink
        .ended
        .lock()
        .unwrap()
        .clone()
        .expect("send_end was called");
    assert_eq!(final_text, "");
    let error = error.expect("a quota-denied turn's OutboundEnd must carry an error");
    assert_eq!(
        error,
        kubeclaw_coordinator::turn::AnonymousQuotaDenied.to_string(),
        "the delivered error must be the anonymous-denied message, not a generic one"
    );
}

/// An `LlmProvider` that revokes a grant as a *side effect* of producing its
/// first response, simulating "grants changed mid-conversation" without
/// needing two real wall-clock turns. Proves step 9 re-authorizes rather
/// than trusting step 6's already-computed visible list.
// ponytail: `run_turn`'s agentic loop (correctly, per architecture spec §7
// step 8-9) keeps calling the LLM until a response carries no tool calls --
// the same discipline `FakeLlm::scripted` enforces with a bounded queue that
// errors loudly once exhausted, rather than silently repeating the last
// turn. A hand-rolled `LlmProvider` that ignores that discipline and always
// returns the same `ToolCall` regardless of how many times it's called
// makes the loop spin forever once the tool call starts being denied at
// step 9 -- not a loop bug, a fixture bug. `fired` makes this fixture fire
// exactly once (revoke + tool call), then terminate the turn on every
// subsequent call, matching what a real model would do after seeing an
// error tool result.
struct RevokingLlm {
    pool: PgPool,
    revoke_role_id: Uuid,
    fired: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl LlmProvider for RevokingLlm {
    async fn complete(&self, _req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        if self.fired.swap(true, std::sync::atomic::Ordering::SeqCst) {
            let events = vec![
                Ok(StreamEvent::TextDelta("done".to_string())),
                Ok(StreamEvent::End {
                    stop_reason: "end_turn".to_string(),
                }),
            ];
            return Ok(Box::pin(stream::iter(events)));
        }
        sqlx::query("DELETE FROM role_binding WHERE role_id = $1")
            .bind(self.revoke_role_id)
            .execute(&self.pool)
            .await
            .expect("revoke the grant mid-turn");
        let events = vec![
            Ok(StreamEvent::ToolCall {
                id: "call-1".to_string(),
                name: "echo_tool".to_string(),
                arguments: serde_json::json!({}),
            }),
            Ok(StreamEvent::End {
                stop_reason: "tool_use".to_string(),
            }),
        ];
        Ok(Box::pin(stream::iter(events)))
    }
}

#[tokio::test]
async fn run_turn_denies_a_tool_revoked_between_visibility_and_invocation() {
    let (pool, _container) = test_pool().await;
    let bob = insert_user(&pool, "bob").await;
    insert_channel(&pool, "chan-b").await;
    insert_tool(&pool, "echo_tool").await;

    let role_id = Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, 'revocable')")
        .bind(role_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', 'tool:echo_tool')").bind(role_id).execute(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
    )
    .bind(role_id)
    .bind(bob.0.to_string())
    .execute(&pool)
    .await
    .unwrap();
    grant_role(
        &pool,
        "channel_instance",
        "chan-b",
        "invoke",
        "tool:echo_tool",
    )
    .await;

    let conv = load_or_create_conversation(&pool, "chan-b", "thread-1")
        .await
        .unwrap();

    let mut canned = HashMap::new();
    canned.insert(
        "echo_tool".to_string(),
        JobResult::Ok(serde_json::json!({"content": [], "isError": false})),
    );
    let jobs = Arc::new(FakeJobRunner::new(canned));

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
        policy: Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool.clone())),
        llm: Arc::new(RevokingLlm {
            pool: pool.clone(),
            revoke_role_id: role_id,
            fired: std::sync::atomic::AtomicBool::new(false),
        }),
        jobs,
        outbound: Arc::new(RecordingSink::default()),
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
    };
    let ctx = TurnContext {
        started_via: None,
        kind: kubeclaw_coordinator::turn::TurnKind::Inbound,
        native_identity: None,
        native_message_id: None,
        origin: Default::default(),
        conversation: conv,
        principal: bob,
        channel_instance: "chan-b".to_string(),
        conversation_ref: "thread-1".to_string(),
        turn_id: TurnId("t-2".to_string()),
    };

    // Sanity/positive control: at the moment the turn starts, bob really is
    // authorized -- the interesting behaviour is that this stops being true
    // partway through, not that he was never authorized at all.
    assert!(kubeclaw_coordinator::turn::tools::authorize_tool(
        deps.policy.as_ref(),
        &ctx,
        "echo_tool",
        None,
    )
    .await
    .unwrap());

    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        run_turn(&deps, ctx, Some("go".to_string()), Vec::new()),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn");

    let history = kubeclaw_store::conversation::load_context(&pool, conv)
        .await
        .unwrap()
        .messages;
    let tool_result = history
        .iter()
        .rev()
        .find(|m| matches!(m.role, kubeclaw_store::conversation::Role::Tool))
        .expect("a tool-result message was persisted");
    // Anthropic wire shape (Task 10 fix): tool_result content is a
    // single-element array `[{"type":"tool_result", ..., "is_error":...}]`,
    // not the old ad-hoc `{"result": {"isError": ...}}` object.
    let is_error = tool_result
        .content
        .get(0)
        .and_then(|b| b.get("is_error"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    assert!(
        is_error,
        "a tool revoked mid-turn must surface as isError, not run"
    );

    let deny_count: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE principal = $1 AND resource = 'tool:echo_tool' AND verdict = 'deny'")
        .bind(bob.0).fetch_one(&pool).await.unwrap();
    assert_eq!(
        deny_count, 1,
        "re-authorization at step 9 must write its own deny audit row"
    );
}

/// A model that *always* requests the same tool, no matter how many times
/// it is called or what the tool result was. Simulates a runaway/adversarial
/// model driving the agentic loop forever. Nothing else in `run_turn` would
/// stop this -- quota is checked once per turn (step 5) and is opt-in per
/// principal anyway, and a denied/errored tool result is just another
/// message the model gets to react to at step 8 -- so this is what
/// `MAX_TURN_ITERATIONS` exists to bound.
struct LoopingLlm;

#[async_trait::async_trait]
impl LlmProvider for LoopingLlm {
    async fn complete(&self, _req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        let events = vec![
            Ok(StreamEvent::ToolCall {
                id: "call-loop".to_string(),
                name: "loop_tool".to_string(),
                arguments: serde_json::json!({}),
            }),
            Ok(StreamEvent::End {
                stop_reason: "tool_use".to_string(),
            }),
        ];
        Ok(Box::pin(stream::iter(events)))
    }
}

#[tokio::test]
async fn run_turn_terminates_with_a_turn_error_instead_of_looping_forever() {
    let (pool, _container) = test_pool().await;
    let dana = insert_user(&pool, "dana").await;
    insert_channel(&pool, "chan-d").await;
    insert_tool(&pool, "loop_tool").await;
    grant_role(
        &pool,
        "user",
        &dana.0.to_string(),
        "invoke",
        "tool:loop_tool",
    )
    .await;
    grant_role(
        &pool,
        "channel_instance",
        "chan-d",
        "invoke",
        "tool:loop_tool",
    )
    .await;

    let conv = load_or_create_conversation(&pool, "chan-d", "thread-1")
        .await
        .unwrap();

    let mut canned = HashMap::new();
    canned.insert(
        "loop_tool".to_string(),
        JobResult::Ok(serde_json::json!({"content": [], "isError": false})),
    );
    let jobs = Arc::new(FakeJobRunner::new(canned));

    let capturing = Arc::new(CapturingLlm {
        inner: LoopingLlm,
        seen_tool_names: Mutex::new(Vec::new()),
    });

    let sink = Arc::new(RecordingSink::default());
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
        policy: Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool.clone())),
        llm: capturing.clone(),
        jobs,
        outbound: sink.clone(),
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
    };
    let ctx = TurnContext {
        started_via: None,
        kind: kubeclaw_coordinator::turn::TurnKind::Inbound,
        native_identity: None,
        native_message_id: None,
        origin: Default::default(),
        conversation: conv,
        principal: dana,
        channel_instance: "chan-d".to_string(),
        conversation_ref: "thread-1".to_string(),
        turn_id: TurnId("t-4".to_string()),
    };

    // The bound is what makes this test finish at all -- if it regresses
    // back to unbounded, this either times out or hangs, not just fails an
    // assertion.
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        run_turn(&deps, ctx, Some("loop please".to_string()), Vec::new()),
    )
    .await
    .expect("run_turn must terminate, not hang, once the model never stops calling tools")
    .expect("run_turn itself must not error -- the failure surfaces via send_end");

    let (_, error) = sink
        .ended
        .lock()
        .unwrap()
        .clone()
        .expect("send_end was called");
    // Fix D: the wire only ever gets the fixed generic message, never the
    // internal error text (which here would have named MAX_TURN_ITERATIONS
    // and "LLM/tool round trips" -- internal detail with no business
    // reaching an external channel).
    assert_eq!(
        error.as_deref(),
        Some(TURN_ERROR_MESSAGE),
        "an unbounded tool-call loop must surface as a turn error, but only the fixed generic message, got {error:?}"
    );

    // Positive control: the loop actually ran up to the bound (not zero,
    // not some unrelated early exit) before being cut off.
    assert_eq!(
        capturing.seen_tool_names.lock().unwrap().len(),
        kubeclaw_coordinator::turn::MAX_TURN_ITERATIONS,
        "must call the LLM exactly MAX_TURN_ITERATIONS times, no more and no fewer"
    );
}

/// An `LlmProvider` that always fails, simulating an upstream LLM outage.
struct FailingLlm;

#[async_trait::async_trait]
impl LlmProvider for FailingLlm {
    async fn complete(&self, _req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        Err(anyhow::anyhow!("upstream LLM unavailable (simulated 503)"))
    }
}

#[tokio::test]
async fn run_turn_sends_a_terminal_outbound_end_when_the_llm_call_itself_fails() {
    let (pool, _container) = test_pool().await;
    let erin = insert_user(&pool, "erin").await;
    insert_channel(&pool, "chan-e").await;
    grant_role(&pool, "user", &erin.0.to_string(), "invoke", "tool:*").await;
    grant_role(&pool, "channel_instance", "chan-e", "invoke", "tool:*").await;

    let conv = load_or_create_conversation(&pool, "chan-e", "thread-1")
        .await
        .unwrap();

    let sink = Arc::new(RecordingSink::default());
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
        policy: Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool.clone())),
        llm: Arc::new(FailingLlm),
        jobs: Arc::new(FakeJobRunner::new(HashMap::new())),
        outbound: sink.clone(),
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
    };
    let ctx = TurnContext {
        started_via: None,
        kind: kubeclaw_coordinator::turn::TurnKind::Inbound,
        native_identity: None,
        native_message_id: None,
        origin: Default::default(),
        conversation: conv,
        principal: erin,
        channel_instance: "chan-e".to_string(),
        conversation_ref: "thread-1".to_string(),
        turn_id: TurnId("t-5".to_string()),
    };

    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        run_turn(&deps, ctx, Some("hello".to_string()), Vec::new()),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn itself must not error -- the LLM failure surfaces via send_end, not `?`");

    // Positive control alongside the negative: send_end really was called
    // (not just "never panicked"), and it carries the fixed generic
    // message (Fix D) -- never the LLM's own error text ("upstream LLM
    // unavailable (simulated 503)"), which is internal detail with no
    // business reaching an external channel.
    let (text, error) = sink
        .ended
        .lock()
        .unwrap()
        .clone()
        .expect("send_end must be called even when the LLM call itself errors");
    assert_eq!(text, "", "no partial text was ever produced");
    assert_eq!(
        error.as_deref(),
        Some(TURN_ERROR_MESSAGE),
        "the terminal error must be the fixed generic message, not the LLM's own failure reason, got {error:?}"
    );
}

/// Builds a full deps/ctx pair against a real `AnthropicProvider` pointed at
/// `broker_uri` instead of a real broker -- shared by the two retry tests
/// below, which differ only in what the mock server does.
async fn deps_and_ctx_with_anthropic_provider(
    pool: &PgPool,
    broker_uri: &str,
    channel_instance: &str,
    turn_id: &str,
) -> (TurnDeps, TurnContext, Arc<RecordingSink>) {
    let user = insert_user(pool, &format!("{channel_instance}-user")).await;
    insert_channel(pool, channel_instance).await;
    grant_role(pool, "user", &user.0.to_string(), "invoke", "tool:*").await;
    grant_role(
        pool,
        "channel_instance",
        channel_instance,
        "invoke",
        "tool:*",
    )
    .await;

    let conv = load_or_create_conversation(pool, channel_instance, "thread-1")
        .await
        .unwrap();

    let sink = Arc::new(RecordingSink::default());
    let llm = Arc::new(
        AnthropicProvider::new(broker_uri.to_string()).with_keyring(KeyRing::generate("k1")),
    );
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
        policy: Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool.clone())),
        llm,
        jobs: Arc::new(FakeJobRunner::new(HashMap::new())),
        outbound: sink.clone(),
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
    };
    let ctx = TurnContext {
        started_via: None,
        kind: kubeclaw_coordinator::turn::TurnKind::Inbound,
        native_identity: None,
        native_message_id: None,
        origin: Default::default(),
        conversation: conv,
        principal: user,
        channel_instance: channel_instance.to_string(),
        conversation_ref: "thread-1".to_string(),
        turn_id: TurnId(turn_id.to_string()),
    };
    (deps, ctx, sink)
}

/// A turn-loop-level proof, through a REAL `AnthropicProvider` (not
/// `FakeLlm`), that `AnthropicProvider::complete`'s bounded retry
/// (architecture spec §7.2) lets a turn recover from a transient 429
/// instead of surfacing it as a turn error -- the mock server plays the
/// broker's role, same as `anthropic.rs`'s own `broker_tests`, but this
/// exercises the retry through the whole turn loop, not just `complete()`
/// in isolation.
#[tokio::test]
async fn run_turn_completes_normally_after_a_transient_429_from_the_llm() {
    let (pool, _container) = test_pool().await;
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/anthropic/v1/messages"))
        .respond_with(wiremock::ResponseTemplate::new(429))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    let body = concat!(
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":",
        "{\"type\":\"text_delta\",\"text\":\"hi after retry\"}}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n"
    );
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/anthropic/v1/messages"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(&server)
        .await;

    let (deps, ctx, sink) =
        deps_and_ctx_with_anthropic_provider(&pool, &server.uri(), "chan-retry-ok", "t-retry-ok")
            .await;

    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        run_turn(&deps, ctx, Some("hello".to_string()), Vec::new()),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn itself must not error");

    let (text, error) = sink
        .ended
        .lock()
        .unwrap()
        .clone()
        .expect("send_end must be called");
    assert!(
        error.is_none(),
        "a turn whose LLM call recovers via retry must not end in a turn error, got {error:?}"
    );
    assert_eq!(
        text, "hi after retry",
        "the turn must complete with the reply the retried request actually got"
    );
}

/// The other side of the same retry: when every attempt fails (the mock
/// never recovers), the turn loop's existing "turn error to the channel"
/// path (already proven by `run_turn_sends_a_terminal_outbound_end_when_the_llm_call_itself_fails`
/// above, for a provider that fails without any HTTP status at all) still
/// fires once `AnthropicProvider::complete` exhausts its retries and
/// returns `Err` -- proving the retry's exhaustion path composes with that
/// pre-existing guarantee rather than bypassing it.
#[tokio::test]
async fn run_turn_sends_a_terminal_error_when_the_llm_retries_are_exhausted() {
    let (pool, _container) = test_pool().await;
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/anthropic/v1/messages"))
        .respond_with(wiremock::ResponseTemplate::new(529))
        .mount(&server)
        .await;

    let (deps, ctx, sink) = deps_and_ctx_with_anthropic_provider(
        &pool,
        &server.uri(),
        "chan-retry-exhausted",
        "t-retry-exhausted",
    )
    .await;

    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        run_turn(&deps, ctx, Some("hello".to_string()), Vec::new()),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn itself must not error -- the LLM failure surfaces via send_end, not `?`");

    let (text, error) = sink
        .ended
        .lock()
        .unwrap()
        .clone()
        .expect("send_end must be called even when every retry is exhausted");
    assert_eq!(text, "", "no partial text was ever produced");
    assert_eq!(
        error.as_deref(),
        Some(TURN_ERROR_MESSAGE),
        "an LLM outage that outlasts every retry must still end in the fixed generic turn \
         error, got {error:?}"
    );
}

/// F3 (docs/specs/2026-09-24-v2-m2d-findings.md): `group_size` is the
/// number of `tool_use` blocks in the assistant message being dispatched,
/// across EVERY tool source in the batch, not just builtins. A solo call
/// sees 1; the fake builtin batched alongside a registry tool call sees 2.
#[tokio::test]
async fn a_builtin_calls_meta_group_size_matches_the_batchs_tool_use_count() {
    let (pool, _container) = test_pool().await;
    let alice = insert_user(&pool, "carol").await;
    insert_channel(&pool, "chan-meta").await;
    insert_tool(&pool, "echo_tool").await;
    grant_role(
        &pool,
        "user",
        &alice.0.to_string(),
        "invoke",
        "tool:echo_tool",
    )
    .await;
    grant_role(
        &pool,
        "user",
        &alice.0.to_string(),
        "invoke",
        "tool:kubeclaw/fake_builtin",
    )
    .await;
    grant_role(
        &pool,
        "channel_instance",
        "chan-meta",
        "invoke",
        "tool:echo_tool",
    )
    .await;
    grant_role(
        &pool,
        "channel_instance",
        "chan-meta",
        "invoke",
        "tool:kubeclaw/fake_builtin",
    )
    .await;

    let conv = load_or_create_conversation(&pool, "chan-meta", "thread-1")
        .await
        .expect("load_or_create");

    let mut canned = HashMap::new();
    canned.insert(
        "echo_tool".to_string(),
        JobResult::Ok(
            serde_json::json!({"content": [{"type": "text", "text": "echoed"}], "isError": false}),
        ),
    );
    let jobs = Arc::new(FakeJobRunner::new(canned));

    let fake_builtin = Arc::new(FakeBuiltin::default());
    let llm = FakeLlm::scripted(vec![
        // Turn 1: the builtin called alone -- group_size must be 1.
        vec![
            StreamEvent::ToolCall {
                id: "solo".to_string(),
                name: "kubeclaw/fake_builtin".to_string(),
                arguments: serde_json::json!({}),
            },
            StreamEvent::End {
                stop_reason: "tool_use".to_string(),
            },
        ],
        vec![
            StreamEvent::TextDelta("one-done".to_string()),
            StreamEvent::End {
                stop_reason: "end_turn".to_string(),
            },
        ],
        // Turn 2: the builtin batched with a registry tool call --
        // group_size must be 2 for BOTH ids in the batch, even though only
        // the builtin actually records it.
        vec![
            StreamEvent::ToolCall {
                id: "b1".to_string(),
                name: "kubeclaw/fake_builtin".to_string(),
                arguments: serde_json::json!({}),
            },
            StreamEvent::ToolCall {
                id: "b2".to_string(),
                name: "echo_tool".to_string(),
                arguments: serde_json::json!({}),
            },
            StreamEvent::End {
                stop_reason: "tool_use".to_string(),
            },
        ],
        vec![
            StreamEvent::TextDelta("two-done".to_string()),
            StreamEvent::End {
                stop_reason: "end_turn".to_string(),
            },
        ],
    ]);

    let sink = Arc::new(RecordingSink::default());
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
        policy: Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool.clone())),
        llm: Arc::new(llm),
        jobs,
        outbound: sink.clone(),
        builtins: vec![fake_builtin.clone()],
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
    };

    for (n, turn_id) in [("first", "t-1"), ("second", "t-2")] {
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            run_turn(
                &deps,
                TurnContext {
                    started_via: None,
                    kind: kubeclaw_coordinator::turn::TurnKind::Inbound,
                    native_identity: None,
                    native_message_id: None,
                    origin: Default::default(),
                    conversation: conv,
                    principal: alice,
                    channel_instance: "chan-meta".to_string(),
                    conversation_ref: "thread-1".to_string(),
                    turn_id: TurnId(turn_id.to_string()),
                },
                Some(n.to_string()),
                Vec::new(),
            ),
        )
        .await
        .expect("run_turn must not hang")
        .expect("run_turn");
    }

    assert_eq!(
        *fake_builtin.seen_group_sizes.lock().unwrap(),
        vec![1, 2],
        "solo call saw group_size 1, batched call saw group_size 2"
    );
}

/// Architecture spec §7.2's "Job timeout / OOM" failure mode: "Tool error to
/// the model with stderr tail; Job reaped". `crates/coordinator/src/jobs/
/// k8s.rs`'s `interpret_completion` is unit-tested directly against the
/// exact `OOMKilled` Pod-status shape a live cluster produces; this test
/// covers the wiring `k8s.rs` unit tests can't reach on their own -- that
/// whatever `JobResult::Error` the real runner would produce for an
/// OOM-killed container reaches the model as an `isError: true`
/// `tool_result` naming the memory kill, is persisted that way, and that the
/// turn continues past it to a normal completion rather than aborting into
/// `TURN_ERROR_MESSAGE`. `FakeJobRunner` is canned with exactly the shape
/// `interpret_completion` produces for that case (exit_code 137, stderr_tail
/// naming `OOMKilled`) -- the same "stand in for whatever the real runner
/// returns" role it already plays in every other test in this file.
#[tokio::test]
async fn run_turn_surfaces_an_oom_killed_tool_as_a_tool_result_error_and_continues() {
    let (pool, _container) = test_pool().await;
    let frank = insert_user(&pool, "frank").await;
    insert_channel(&pool, "chan-f").await;
    insert_tool(&pool, "oom_tool").await;
    grant_role(
        &pool,
        "user",
        &frank.0.to_string(),
        "invoke",
        "tool:oom_tool",
    )
    .await;
    grant_role(
        &pool,
        "channel_instance",
        "chan-f",
        "invoke",
        "tool:oom_tool",
    )
    .await;

    let conv = load_or_create_conversation(&pool, "chan-f", "thread-1")
        .await
        .expect("load_or_create");

    let mut canned = HashMap::new();
    canned.insert(
        "oom_tool".to_string(),
        JobResult::Error {
            exit_code: 137,
            stderr_tail: "killed: OOMKilled (exceeded its memory limit)\n".to_string(),
        },
    );
    let jobs = Arc::new(FakeJobRunner::new(canned));

    // The model calls the tool, gets the OOM error back, and still produces
    // a normal final answer -- the turn must continue past a tool error
    // rather than aborting (spec §7.2 lists this as a tool-level error, not
    // a turn-level one).
    let llm = FakeLlm::scripted(vec![
        vec![
            StreamEvent::ToolCall {
                id: "call-oom".to_string(),
                name: "oom_tool".to_string(),
                arguments: serde_json::json!({}),
            },
            StreamEvent::End {
                stop_reason: "tool_use".to_string(),
            },
        ],
        vec![
            StreamEvent::TextDelta("sorry, that ran out of memory".to_string()),
            StreamEvent::End {
                stop_reason: "end_turn".to_string(),
            },
        ],
    ]);

    let sink = Arc::new(RecordingSink::default());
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
        policy: Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool.clone())),
        llm: Arc::new(llm),
        jobs,
        outbound: sink.clone(),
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
    };
    let ctx = TurnContext {
        started_via: None,
        kind: kubeclaw_coordinator::turn::TurnKind::Inbound,
        native_identity: None,
        native_message_id: None,
        origin: Default::default(),
        conversation: conv,
        principal: frank,
        channel_instance: "chan-f".to_string(),
        conversation_ref: "thread-1".to_string(),
        turn_id: TurnId("t-oom".to_string()),
    };

    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        run_turn(&deps, ctx, Some("run the oom tool".to_string()), Vec::new()),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn");

    // The claim under test: the turn continued to a normal completion, not
    // a turn-level error -- an OOM'd tool is a tool-level failure the model
    // recovers from, per spec §7.2.
    let (final_text, error) = sink
        .ended
        .lock()
        .unwrap()
        .clone()
        .expect("send_end was called");
    assert_eq!(final_text, "sorry, that ran out of memory");
    assert_eq!(
        error, None,
        "an OOM'd tool call must not turn into a turn-level error"
    );

    // The tool_result persisted for the model to have seen must be an
    // error naming the memory kill, not a generic/blank message.
    let history = kubeclaw_store::conversation::load_context(&pool, conv)
        .await
        .expect("history")
        .messages;
    let tool_message = history
        .iter()
        .find(|m| m.role == kubeclaw_store::conversation::Role::Tool)
        .expect("a tool_result message must be persisted for the OOM'd call");
    let block = &tool_message.content[0];
    assert_eq!(
        block["is_error"],
        serde_json::json!(true),
        "an OOM'd tool call's persisted tool_result must be marked isError"
    );
    let text = block["content"]
        .as_str()
        .expect("tool_result content must be a string");
    assert!(
        text.contains("OOMKilled") && text.to_lowercase().contains("memory"),
        "the tool_result the model saw must name the memory kill, got {text:?}"
    );
}

async fn insert_tool_with_credentials(pool: &PgPool, name: &str, credentials: &[&str]) {
    let creds: Vec<String> = credentials.iter().map(|s| s.to_string()).collect();
    sqlx::query(
        "INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace) \
         VALUES ($1, $2, $3, '{}'::jsonb, $4, '{}'::jsonb, 30, false)",
    )
    .bind(name)
    .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
    .bind(format!("test tool {name}"))
    .bind(&creds)
    .execute(pool)
    .await
    .expect("insert tool_manifest with credentials");
}

struct CredScenario {
    jobs_run: usize,
    tool_result_is_error: bool,
    tool_result_text: String,
    credential_denies: i64,
    credential_allows: i64,
}

/// Principal holds `tool:needs_cred`; the tool declares the credentials in
/// `declared`. Each name in `granted` is additionally granted as
/// `credential:<name>` (to the user AND the channel ceiling, the shape
/// `seed-e2e-fixture`'s `grant_resource` writes). Runs one turn that calls the
/// tool and reports what happened as a `MultiScenario`.
async fn run_credentials(declared: &[&str], granted: &[&str]) -> MultiScenario {
    let (pool, _container) = test_pool().await;
    let user = insert_user(&pool, "dora").await;
    insert_channel(&pool, "chan-d0").await;
    insert_tool_with_credentials(&pool, "needs_cred", declared).await;
    let mut resources = vec!["tool:needs_cred".to_string()];
    resources.extend(granted.iter().map(|c| format!("credential:{c}")));
    for r in &resources {
        grant_role(&pool, "user", &user.0.to_string(), "invoke", r).await;
        grant_role(&pool, "channel_instance", "chan-d0", "invoke", r).await;
    }
    let conv = load_or_create_conversation(&pool, "chan-d0", "thread-d0")
        .await
        .expect("load_or_create");

    let mut canned = HashMap::new();
    canned.insert(
        "needs_cred".to_string(),
        JobResult::Ok(
            serde_json::json!({"content": [{"type": "text", "text": "ran"}], "isError": false}),
        ),
    );
    let jobs = Arc::new(FakeJobRunner::new(canned));
    let llm = FakeLlm::scripted(vec![
        vec![
            StreamEvent::ToolCall {
                id: "call-1".to_string(),
                name: "needs_cred".to_string(),
                arguments: serde_json::json!({}),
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
        policy: Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool.clone())),
        llm: Arc::new(llm),
        jobs: jobs.clone(),
        outbound: Arc::new(RecordingSink::default()),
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
    };
    let ctx = TurnContext {
        started_via: None,
        kind: kubeclaw_coordinator::turn::TurnKind::Inbound,
        native_identity: None,
        native_message_id: None,
        origin: Default::default(),
        conversation: conv,
        principal: user,
        channel_instance: "chan-d0".to_string(),
        conversation_ref: "thread-d0".to_string(),
        turn_id: TurnId("t-d0".to_string()),
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        run_turn(&deps, ctx, Some("go".to_string()), Vec::new()),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn");

    let history = kubeclaw_store::conversation::load_context(&pool, conv)
        .await
        .unwrap()
        .messages;
    let tool_result = history
        .iter()
        .rev()
        .find(|m| matches!(m.role, kubeclaw_store::conversation::Role::Tool))
        .expect("a tool-result message was persisted");
    let block = tool_result.content.get(0).cloned().unwrap_or_default();
    let audit = sqlx::query_as::<_, (String, String)>(
        "SELECT resource, verdict FROM authz_audit WHERE principal = $1 \
         AND resource LIKE 'credential:%' ORDER BY resource, verdict",
    )
    .bind(user.0)
    .fetch_all(&pool)
    .await
    .unwrap();
    MultiScenario {
        jobs_run: jobs.received().len(),
        tool_result_is_error: block
            .get("is_error")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        tool_result_text: block.to_string(),
        audit,
    }
}

struct MultiScenario {
    jobs_run: usize,
    tool_result_is_error: bool,
    tool_result_text: String,
    /// (resource, verdict) for every `credential:*` authz_audit row.
    audit: Vec<(String, String)>,
}

async fn run_credential_scenario(grant_credential: bool) -> CredScenario {
    let granted: &[&str] = if grant_credential {
        &["echo-credentialed"]
    } else {
        &[]
    };
    let m = run_credentials(&["echo-credentialed"], granted).await;
    let n = |v: &str| m.audit.iter().filter(|(_, x)| x == v).count() as i64;
    CredScenario {
        jobs_run: m.jobs_run,
        tool_result_is_error: m.tool_result_is_error,
        credential_denies: n("deny"),
        credential_allows: n("allow"),
        tool_result_text: m.tool_result_text,
    }
}

/// D0 (spec §5). Arch §5.4: "the coordinator refuses to mint a token for a
/// credential the invoking principal does not hold". Mutation that must
/// make this fail: make `tools::authorize_credential` return `Ok(true)`.
#[tokio::test]
async fn a_tool_job_is_not_run_for_a_credential_the_principal_lacks_control_granted_runs() {
    // Negative: tool granted, credential NOT granted.
    let denied = run_credential_scenario(false).await;
    assert_eq!(
        denied.jobs_run, 0,
        "no Job may be created (so no broker token minted) for a credential the principal lacks"
    );
    assert!(
        denied.tool_result_is_error,
        "the call must fail closed with an isError result"
    );
    assert!(
        denied.tool_result_text.contains("echo-credentialed"),
        "the error must name the credential id: {}",
        denied.tool_result_text
    );
    assert_eq!(
        denied.credential_denies, 1,
        "the denied decision must be audited by authorize()"
    );

    // Positive control: identical scenario, credential ALSO granted.
    let granted = run_credential_scenario(true).await;
    assert_eq!(
        granted.jobs_run, 1,
        "with credential:echo-credentialed granted the Job must run"
    );
    assert!(!granted.tool_result_is_error);
    assert_eq!(granted.credential_allows, 1);
    assert_eq!(granted.credential_denies, 0);
}

/// D0 fix round: every declared credential is checked and audited, and the
/// error names exactly the denied ids. Mutations that must fail this test:
/// break after the first deny; check only `credentials[0]`.
#[tokio::test]
async fn every_declared_credential_is_checked_audited_and_the_denied_ones_named() {
    // Held: cred-a, cred-c. Missing: cred-b (middle one).
    let one_missing = run_credentials(&["cred-a", "cred-b", "cred-c"], &["cred-a", "cred-c"]).await;
    assert_eq!(one_missing.jobs_run, 0);
    assert!(one_missing.tool_result_is_error);
    assert!(
        one_missing.tool_result_text.contains("cred-b"),
        "{}",
        one_missing.tool_result_text
    );
    assert!(
        !one_missing.tool_result_text.contains("cred-a"),
        "{}",
        one_missing.tool_result_text
    );
    assert!(
        !one_missing.tool_result_text.contains("cred-c"),
        "{}",
        one_missing.tool_result_text
    );
    let row = |r: &str, v: &str| (format!("credential:{r}"), v.to_string());
    assert_eq!(
        one_missing.audit,
        vec![
            row("cred-a", "allow"),
            row("cred-b", "deny"),
            row("cred-c", "allow")
        ]
    );

    // Two missing (first and last), middle held: both named, held one not.
    let two_missing = run_credentials(&["cred-a", "cred-b", "cred-c"], &["cred-b"]).await;
    assert_eq!(two_missing.jobs_run, 0);
    assert!(two_missing.tool_result_is_error);
    assert!(
        two_missing.tool_result_text.contains("cred-a"),
        "{}",
        two_missing.tool_result_text
    );
    assert!(
        two_missing.tool_result_text.contains("cred-c"),
        "{}",
        two_missing.tool_result_text
    );
    assert!(
        !two_missing.tool_result_text.contains("cred-b"),
        "{}",
        two_missing.tool_result_text
    );
    assert_eq!(
        two_missing.audit,
        vec![
            row("cred-a", "deny"),
            row("cred-b", "allow"),
            row("cred-c", "deny")
        ]
    );

    // Positive control: all held -> Job runs, three allows.
    let all = run_credentials(
        &["cred-a", "cred-b", "cred-c"],
        &["cred-a", "cred-b", "cred-c"],
    )
    .await;
    assert_eq!(all.jobs_run, 1);
    assert!(!all.tool_result_is_error);
    assert_eq!(all.audit.len(), 3);
    assert!(all.audit.iter().all(|(_, v)| v == "allow"));

    // Minor: a duplicated declared id is audited once.
    let dup = run_credentials(&["cred-a", "cred-a"], &["cred-a"]).await;
    assert_eq!(dup.jobs_run, 1);
    assert_eq!(dup.audit, vec![row("cred-a", "allow")]);
}
