use kubeclaw_broker::KeyRing;
use kubeclaw_coordinator::capability::{CallResult, CapabilityClient, McpTool};
use kubeclaw_coordinator::ids::TurnId;
use kubeclaw_coordinator::jobs::FakeJobRunner;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::turn::hooks::{run_hooks, HookKind};
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_coordinator::turn::{run_turn, OutboundSink, TurnContext, TurnDeps};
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

async fn insert_capability(pool: &PgPool, name: &str, hooks: &[&str], uses: serde_json::Value) {
    let hooks: Vec<String> = hooks.iter().map(|s| s.to_string()).collect();
    sqlx::query(
        "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses) \
         VALUES ($1, $2, $3, '{}', $4, $5)",
    )
    .bind(name)
    .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
    .bind(format!("http://{name}:8080/mcp"))
    .bind(&hooks)
    .bind(&uses)
    .execute(pool)
    .await
    .unwrap();
}

fn text_result(t: &str) -> CallResult {
    CallResult {
        content: serde_json::json!([{"type": "text", "text": t}]),
        is_error: false, structured_content: None,
    }
}

#[allow(dead_code)]
struct Rig {
    pool: PgPool,
    deps: TurnDeps,
    ctx: TurnContext,
    fake: Arc<FakeCapability>,
    ring: KeyRing,
    sink: Arc<RecordingSink>,
    _c: kubeclaw_test_support::Guard,
}

/// A user holding `capability:<name>` for every `names`, on a verified channel;
/// the LLM calls `<name>__echo` for each capability in order, then ends.
async fn rig(caps: &[(&str, &[&str], serde_json::Value)]) -> Rig {
    let (pool, c) = test_pool().await;
    let user = insert_user(&pool, "ursula").await;
    insert_channel(&pool, "chan-dd").await;
    let mut script = Vec::new();
    for (name, hooks, uses) in caps {
        insert_capability(&pool, name, hooks, uses.clone()).await;
        for subject in [
            ("user", user.0.to_string()),
            ("channel_instance", "chan-dd".to_string()),
        ] {
            grant_role(
                &pool,
                subject.0,
                &subject.1,
                "invoke",
                &format!("capability:{name}"),
            )
            .await;
        }
        script.push(vec![
            StreamEvent::ToolCall {
                id: format!("c-{name}"),
                name: format!("{name}__echo"),
                arguments: serde_json::json!({}),
            },
            StreamEvent::End {
                stop_reason: "tool_use".into(),
            },
        ]);
    }
    script.push(vec![
        StreamEvent::TextDelta("ok".into()),
        StreamEvent::End {
            stop_reason: "end_turn".into(),
        },
    ]);
    let mut results = HashMap::new();
    for tool in [
        "echo",
        "kubeclaw/on_turn_pre",
        "kubeclaw/on_turn_post",
        "kubeclaw/on_attachment",
    ] {
        results.insert(tool.to_string(), text_result("r"));
    }
    let fake = Arc::new(FakeCapability::new(
        vec![McpTool {
            name: "echo".into(),
            description: "d".into(),
            input_schema: serde_json::json!({"type": "object"}), title: None, output_schema: None, annotations: None,
        }],
        results,
    ));
    let ring = KeyRing::generate("k1");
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
        llm: Arc::new(FakeLlm::scripted(script)),
        jobs: Arc::new(FakeJobRunner::new(HashMap::new())),
        outbound: sink.clone(),
        builtins: vec![],
        capabilities: fake.clone(),
        keyring: Some(ring.clone()),
        capability_token_ttl: std::time::Duration::from_secs(60),
        identity_token_max_bytes:
            kubeclaw_coordinator::principal_claims::DEFAULT_IDENTITY_TOKEN_MAX_BYTES,
        model: "test-model".into(),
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
    let conv = load_or_create_conversation(&pool, "chan-dd", "thread-dd")
        .await
        .unwrap();
    let ctx = TurnContext {
        started_via: None,
        kind: kubeclaw_coordinator::turn::TurnKind::Inbound,
        native_identity: None,
        native_message_id: None,
        origin: Default::default(),
        conversation: conv,
        principal: user,
        channel_instance: "chan-dd".into(),
        conversation_ref: "thread-dd".into(),
        turn_id: TurnId("turn-dd".into()),
    };
    Rig {
        pool,
        deps,
        ctx,
        fake,
        ring,
        sink,
        _c: c,
    }
}

/// (endpoint, tool, delegation) per recorded call_tool.
fn delegation_calls(fake: &FakeCapability) -> Vec<(String, String, Option<String>)> {
    fake.calls_with_delegation()
        .into_iter()
        .filter(|((_, _, tool), _)| !tool.is_empty())
        .map(|((ep, _, tool), d)| (ep, tool, d))
        .collect()
}

/// The call to capability `name` (for `hook`, or any tool call when `None`) carries a delegation
/// whose `via` is `capability:{name}`: a `uses` of only `what` is still non-empty.
fn assert_delegated(
    ring: &KeyRing,
    calls: &[(String, String, Option<String>)],
    name: &str,
    hook: Option<&str>,
    what: &str,
) {
    let call = calls
        .iter()
        .find(|(ep, t, _)| ep.contains(name) && hook.is_none_or(|h| t == h))
        .unwrap_or_else(|| panic!("{name} {hook:?} ran"));
    let tok = call
        .2
        .as_deref()
        .unwrap_or_else(|| panic!("{hook:?}: {what} uses is non-empty -> delegation present"));
    assert_eq!(
        ring.verify_delegation(tok).unwrap().via,
        format!("capability:{name}")
    );
}

#[tokio::test]
async fn a_tool_call_carries_a_delegation_only_when_the_capability_uses_something() {
    let r = rig(&[
        (
            "plain",
            &[],
            serde_json::json!({"llm": false, "capabilities": []}),
        ),
        (
            "rag",
            &[],
            serde_json::json!({"llm": true, "capabilities": []}),
        ),
        ("embedder", &[], serde_json::json!({"embeddings": true})),
        ("chatter", &[], serde_json::json!({"chat": true})),
    ])
    .await;
    run_turn(&r.deps, r.ctx, Some("go".into()), vec![])
        .await
        .unwrap();
    let calls = delegation_calls(&r.fake);
    let plain = calls
        .iter()
        .find(|(ep, _, _)| ep.contains("plain"))
        .expect("plain was called");
    let rag = calls
        .iter()
        .find(|(ep, _, _)| ep.contains("rag"))
        .expect("rag was called");
    assert_eq!(plain.2, None, "empty uses -> header absent");
    let tok = rag
        .2
        .as_deref()
        .expect("non-empty uses -> delegation present (positive control)");
    let c = r.ring.verify_delegation(tok).unwrap();
    assert_eq!(c.via, "capability:rag");
    assert_eq!(c.turn_id.as_deref(), Some("turn-dd"));
    assert_eq!(c.channel_instance.as_deref(), Some("chan-dd"));
    assert_eq!(c.conversation_ref.as_deref(), Some("thread-dd"));
    assert_eq!(c.depth, 1);
    for (name, what) in [("embedder", "embeddings-only"), ("chatter", "chat-only")] {
        assert_delegated(&r.ring, &calls, name, None, what);
    }
}

#[tokio::test]
async fn hooks_get_a_delegation_under_the_same_rule_as_tools() {
    let hooks: &[&str] = &["kubeclaw/on_turn_pre", "kubeclaw/on_turn_post"];
    let r = rig(&[
        ("plainh", hooks, serde_json::json!({})),
        ("rag", hooks, serde_json::json!({"llm": true})),
        ("embedder", hooks, serde_json::json!({"embeddings": true})),
        ("chatter", hooks, serde_json::json!({"chat": true})),
    ])
    .await;
    run_turn(&r.deps, r.ctx, Some("go".into()), vec![])
        .await
        .unwrap();
    let calls = delegation_calls(&r.fake);
    for hook in ["kubeclaw/on_turn_pre", "kubeclaw/on_turn_post"] {
        let plain = calls
            .iter()
            .find(|(ep, t, _)| ep.contains("plainh") && t == hook)
            .unwrap_or_else(|| panic!("plainh {hook} ran"));
        let rag = calls
            .iter()
            .find(|(ep, t, _)| ep.contains("rag") && t == hook)
            .unwrap_or_else(|| panic!("rag {hook} ran"));
        assert_eq!(plain.2, None, "{hook}: empty uses -> no delegation");
        assert!(
            rag.2.is_some(),
            "{hook}: non-empty uses -> delegation (positive control)"
        );
        for (name, what) in [("embedder", "embeddings-only"), ("chatter", "chat-only")] {
            assert_delegated(&r.ring, &calls, name, Some(hook), what);
        }
    }
}

/// The turn stays live until `on_turn_post` returns, and is removed on every exit path.
struct LiveProbe {
    turns: Arc<LiveTurns>,
    post_saw_live: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl CapabilityClient for LiveProbe {
    async fn list_tools(&self, _e: &str, _t: &str) -> anyhow::Result<Vec<McpTool>> {
        Ok(vec![])
    }
    async fn call_tool(
        &self,
        _e: &str,
        _t: &str,
        tool: &str,
        _a: serde_json::Value,
        _d: Option<&str>,
        _c: &kubeclaw_coordinator::CallContext,
    ) -> anyhow::Result<CallResult> {
        if tool == "kubeclaw/on_turn_post" {
            self.post_saw_live.store(
                self.turns.is_live("turn-dd"),
                std::sync::atomic::Ordering::SeqCst,
            );
        }
        Ok(text_result("r"))
    }
}

#[tokio::test]
async fn the_turn_is_live_during_on_turn_post_and_gone_after_every_exit_path() {
    let mut r = rig(&[(
        "rag",
        &["kubeclaw/on_turn_post"],
        serde_json::json!({"llm": true}),
    )])
    .await;
    let probe = Arc::new(LiveProbe {
        turns: r.deps.live_turns.clone(),
        post_saw_live: Default::default(),
    });
    r.deps.capabilities = probe.clone();
    assert!(!r.deps.live_turns.is_live("turn-dd"));
    run_turn(&r.deps, r.ctx, Some("go".into()), vec![])
        .await
        .unwrap();
    assert!(
        probe
            .post_saw_live
            .load(std::sync::atomic::Ordering::SeqCst),
        "turn must be live while on_turn_post runs"
    );
    assert!(
        !r.deps.live_turns.is_live("turn-dd"),
        "removed after run_turn returns"
    );

    // Early-exit path: an LLM that fails still removes the id (positive control above proved registration).
    let mut r2 = rig(&[]).await;
    r2.deps.llm = Arc::new(FakeLlm::scripted(vec![])); // no scripted reply -> the LLM call errors
    let _ = run_turn(&r2.deps, r2.ctx, Some("go".into()), vec![]).await;
    assert!(!r2.deps.live_turns.is_live("turn-dd"));
}

#[tokio::test]
async fn on_attachment_gets_a_delegation_under_the_same_rule() {
    let hooks: &[&str] = &["kubeclaw/on_attachment"];
    let r = rig(&[
        ("plainh", hooks, serde_json::json!({})),
        ("rag", hooks, serde_json::json!({"llm": true})),
    ])
    .await;
    // A turn-mode delegation binds to a call of a live turn; production runs the hook inside `run_turn`, after the turn registers.
    let _live = r.deps.live_turns.register(&r.ctx.turn_id.0, r.ctx.principal, 0, 4).unwrap();
    run_hooks(
        &r.deps,
        &r.ctx,
        HookKind::OnAttachment,
        serde_json::json!({}),
    )
    .await
    .unwrap();
    let calls = delegation_calls(&r.fake);
    let plain = calls
        .iter()
        .find(|(ep, t, _)| ep.contains("plainh") && t == "kubeclaw/on_attachment")
        .expect("plainh ran");
    let rag = calls
        .iter()
        .find(|(ep, t, _)| ep.contains("rag") && t == "kubeclaw/on_attachment")
        .expect("rag ran");
    assert_eq!(plain.2, None);
    assert!(rag.2.is_some(), "non-empty uses -> header present");
}

/// An empty conversation_ref makes the delegation shape check fail at mint.
/// Each path keeps its existing failure posture instead of aborting the turn.
#[tokio::test]
async fn a_delegation_mint_failure_follows_each_paths_failure_posture() {
    // (a) on_turn_pre is fail-open: the bad row is skipped, the healthy hook
    // still runs, the turn completes.
    let pre: &[&str] = &["kubeclaw/on_turn_pre"];
    let mut r = rig(&[
        ("badh", pre, serde_json::json!({"llm": true})),
        ("goodh", pre, serde_json::json!({})),
    ])
    .await;
    r.ctx.conversation_ref = String::new();
    run_turn(&r.deps, r.ctx, Some("go".into()), vec![])
        .await
        .unwrap();
    let calls = delegation_calls(&r.fake);
    assert!(
        calls
            .iter()
            .any(|(ep, t, _)| ep.contains("goodh") && t == "kubeclaw/on_turn_pre"),
        "healthy hook still runs (positive control)"
    );
    assert!(
        !calls
            .iter()
            .any(|(ep, t, _)| ep.contains("badh") && t == "kubeclaw/on_turn_pre"),
        "the row whose delegation could not be minted is skipped"
    );
    let ended = r.sink.ended.lock().unwrap().clone().expect("turn ended");
    assert_eq!(ended.1, None, "the turn completed without an error");

    // (b) on_attachment is fail-closed: same capability, same bad ctx -> Err;
    // with a valid ctx it succeeds (positive control).
    let att: &[&str] = &["kubeclaw/on_attachment"];
    let r = rig(&[("bada", att, serde_json::json!({"llm": true}))]).await;
    let _live = r.deps.live_turns.register(&r.ctx.turn_id.0, r.ctx.principal, 0, 4).unwrap();
    run_hooks(
        &r.deps,
        &r.ctx,
        HookKind::OnAttachment,
        serde_json::json!({}),
    )
    .await
    .expect("valid ctx -> ok");
    let bad_ctx = TurnContext {
        started_via: None,
        kind: kubeclaw_coordinator::turn::TurnKind::Inbound,
        native_identity: None,
        native_message_id: None,
        origin: Default::default(),
        conversation: r.ctx.conversation,
        principal: r.ctx.principal,
        channel_instance: r.ctx.channel_instance.clone(),
        conversation_ref: String::new(),
        turn_id: TurnId("turn-bad".into()),
    };
    let _live_bad = r.deps.live_turns.register(&bad_ctx.turn_id.0, bad_ctx.principal, 0, 4).unwrap();
    let err = run_hooks(
        &r.deps,
        &bad_ctx,
        HookKind::OnAttachment,
        serde_json::json!({}),
    )
    .await
    .expect_err("fail-closed hook must fail when its delegation cannot be minted");
    assert!(err.to_string().contains("delegation"), "{err}");
}

#[tokio::test]
async fn a_tool_call_whose_delegation_cannot_be_minted_is_a_model_visible_error() {
    for (conv_ref, expect_call) in [("thread-dd", true), ("", false)] {
        let mut r = rig(&[("rag", &[], serde_json::json!({"llm": true}))]).await;
        r.ctx.conversation_ref = conv_ref.into();
        let llm = Arc::new(FakeLlm::scripted(vec![
            vec![
                StreamEvent::ToolCall {
                    id: "c1".into(),
                    name: "rag__echo".into(),
                    arguments: serde_json::json!({}),
                },
                StreamEvent::End {
                    stop_reason: "tool_use".into(),
                },
            ],
            vec![
                StreamEvent::TextDelta("ok".into()),
                StreamEvent::End {
                    stop_reason: "end_turn".into(),
                },
            ],
        ]));
        r.deps.llm = llm.clone();
        run_turn(&r.deps, r.ctx, Some("go".into()), vec![])
            .await
            .unwrap();
        let called = delegation_calls(&r.fake)
            .iter()
            .any(|(_, t, _)| t == "echo");
        assert_eq!(called, expect_call, "conv_ref={conv_ref:?}");
        let ended = r.sink.ended.lock().unwrap().clone().expect("turn ended");
        assert_eq!(ended.1, None, "the turn completes");
        assert_eq!(ended.0, "ok", "the model got a reply");
        let second = format!("{:?}", llm.requests()[1]);
        assert_eq!(
            second.contains("delegation unavailable"),
            !expect_call,
            "the model sees the isError only when minting failed: {second}"
        );
    }
}

/// A user granted `tool:<name>` for every `tools` entry (name, `uses` JSON),
/// on a verified channel; the LLM calls each tool in one batch, then ends.
/// Returns the rig plus the typed `FakeJobRunner` handle.
async fn tool_rig(tools: &[(&str, serde_json::Value)]) -> (Rig, Arc<FakeJobRunner>) {
    let mut r = rig(&[]).await;
    let mut canned = HashMap::new();
    let mut calls = Vec::new();
    for (name, uses) in tools {
        sqlx::query(
            "INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace, uses) \
             VALUES ($1, $2, 'd', '{}'::jsonb, '{}', '{}'::jsonb, 40, false, $3)",
        )
        .bind(name)
        .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
        .bind(uses)
        .execute(&r.pool)
        .await
        .unwrap();
        for s in [
            ("user", r.ctx.principal.0.to_string()),
            ("channel_instance", "chan-dd".to_string()),
        ] {
            grant_role(&r.pool, s.0, &s.1, "invoke", &format!("tool:{name}")).await;
        }
        canned.insert(
            name.to_string(),
            kubeclaw_coordinator::jobs::JobResult::Ok(
                serde_json::json!({"content": [], "isError": false}),
            ),
        );
        calls.push(StreamEvent::ToolCall {
            id: format!("id-{name}"),
            name: name.to_string(),
            arguments: serde_json::json!({}),
        });
    }
    calls.push(StreamEvent::End {
        stop_reason: "tool_use".into(),
    });
    let jobs = Arc::new(FakeJobRunner::new(canned));
    r.deps.jobs = jobs.clone();
    r.deps.llm = Arc::new(FakeLlm::scripted(vec![
        calls,
        vec![
            StreamEvent::TextDelta("ok".into()),
            StreamEvent::End {
                stop_reason: "end_turn".into(),
            },
        ],
    ]));
    (r, jobs)
}

#[tokio::test]
async fn a_tool_job_is_handed_a_delegation_only_when_its_uses_is_non_empty() {
    let (r, jobs) = tool_rig(&[
        ("plain_tool", serde_json::json!({})),
        ("llm_tool", serde_json::json!({"llm": true})),
        ("emb_tool", serde_json::json!({"embeddings": true})),
        ("chat_tool", serde_json::json!({"chat": true})),
    ])
    .await;
    run_turn(&r.deps, r.ctx, Some("go".into()), vec![])
        .await
        .unwrap();
    assert_eq!(
        jobs.delegations_for("plain_tool"),
        vec![None],
        "empty uses -> no delegation"
    );
    let d = jobs.delegations_for("llm_tool");
    let tok = d[0]
        .as_deref()
        .expect("uses.llm -> delegation (positive control)");
    let c = r.ring.verify_delegation(tok).unwrap();
    assert!(
        jobs.delegations_for("emb_tool")[0].is_some(),
        "embeddings-only uses -> delegation"
    );
    assert!(
        jobs.delegations_for("chat_tool")[0].is_some(),
        "chat-only uses -> delegation"
    );
    assert_eq!(c.via, "tool:llm_tool");
    assert_eq!(c.turn_id.as_deref(), Some("turn-dd"));
    assert_eq!(c.depth, 1);
    // TTL = timeout_seconds (40) + TIMEOUT_SLACK (15): read `exp` from the payload.
    use base64::Engine;
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(tok.split('.').nth(1).unwrap())
        .unwrap();
    let exp = serde_json::from_slice::<serde_json::Value>(&payload).unwrap()["exp"]
        .as_i64()
        .unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let ttl = exp - now;
    assert!(
        (50..=55).contains(&ttl),
        "ttl covers the Job's full lifetime (40s + 15s slack), got {ttl}"
    );
}

#[tokio::test]
async fn a_tool_job_whose_delegation_cannot_be_minted_is_a_model_visible_error() {
    for (conv_ref, expect_run) in [("thread-dd", true), ("", false)] {
        let (mut r, jobs) = tool_rig(&[("llm_tool", serde_json::json!({"llm": true}))]).await;
        r.ctx.conversation_ref = conv_ref.into();
        let llm = Arc::new(FakeLlm::scripted(vec![
            vec![
                StreamEvent::ToolCall {
                    id: "c1".into(),
                    name: "llm_tool".into(),
                    arguments: serde_json::json!({}),
                },
                StreamEvent::End {
                    stop_reason: "tool_use".into(),
                },
            ],
            vec![
                StreamEvent::TextDelta("ok".into()),
                StreamEvent::End {
                    stop_reason: "end_turn".into(),
                },
            ],
        ]));
        r.deps.llm = llm.clone();
        run_turn(&r.deps, r.ctx, Some("go".into()), vec![])
            .await
            .unwrap();
        assert_eq!(
            !jobs.delegations_for("llm_tool").is_empty(),
            expect_run,
            "conv_ref={conv_ref:?}"
        );
        let ended = r.sink.ended.lock().unwrap().clone().expect("turn ended");
        assert_eq!(ended.1, None, "the turn completes");
        assert_eq!(ended.0, "ok");
        let second = format!("{:?}", llm.requests()[1]);
        assert_eq!(
            second.contains("delegation unavailable"),
            !expect_run,
            "{second}"
        );
    }
}

/// An identity token that cannot be minted (`Duration::MAX` overflows the expiry)
/// must not abort the turn: each path keeps its own posture. The delegation TTL is
/// a separate constant, so only the identity mint is broken here.
#[tokio::test]
async fn an_identity_mint_failure_follows_each_paths_failure_posture() {
    let pre: &[&str] = &["kubeclaw/on_turn_pre"];
    // Positive control: the same rig with a sane TTL calls the hook.
    let r = rig(&[("goodh", pre, serde_json::json!({}))]).await;
    run_turn(&r.deps, r.ctx, Some("go".into()), vec![])
        .await
        .unwrap();
    assert!(
        delegation_calls(&r.fake)
            .iter()
            .any(|(ep, t, _)| ep.contains("goodh") && t == "kubeclaw/on_turn_pre"),
        "control: the hook runs when identity can be minted"
    );

    // (a) on_turn_pre is fail-open: the turn completes, the hook is skipped.
    let mut r = rig(&[("badh", pre, serde_json::json!({}))]).await;
    r.deps.capability_token_ttl = std::time::Duration::MAX;
    run_turn(&r.deps, r.ctx, Some("go".into()), vec![])
        .await
        .unwrap();
    assert!(
        !delegation_calls(&r.fake)
            .iter()
            .any(|(ep, _, _)| ep.contains("badh")),
        "no capability is dialled without an identity token"
    );
    let ended = r.sink.ended.lock().unwrap().clone().expect("turn ended");
    assert_eq!(ended.1, None, "the turn completed without an error");

    // (b) on_attachment is fail-closed.
    let att: &[&str] = &["kubeclaw/on_attachment"];
    let mut r = rig(&[("bada", att, serde_json::json!({}))]).await;
    run_hooks(
        &r.deps,
        &r.ctx,
        HookKind::OnAttachment,
        serde_json::json!({}),
    )
    .await
    .expect("control: valid ttl -> ok");
    r.deps.capability_token_ttl = std::time::Duration::MAX;
    let err = run_hooks(
        &r.deps,
        &r.ctx,
        HookKind::OnAttachment,
        serde_json::json!({}),
    )
    .await
    .expect_err("fail-closed hook must fail when its identity cannot be minted");
    assert!(err.to_string().contains("identity"), "{err}");
}

/// A duplicate turn id is REFUSED: the turn ends with the fixed error, does no
/// LLM/hook/capability work and mints nothing, and the first registration (and its
/// budget counter) is untouched.
#[tokio::test]
async fn a_duplicate_turn_id_is_refused_without_doing_any_work() {
    use kubeclaw_coordinator::turn::live::BudgetOutcome;
    let pre: &[&str] = &["kubeclaw/on_turn_pre", "kubeclaw/on_turn_post"];
    let r = rig(&[("rag", pre, serde_json::json!({"llm": true}))]).await;
    let again = TurnContext {
        started_via: None,
        kind: kubeclaw_coordinator::turn::TurnKind::Inbound,
        native_identity: None,
        native_message_id: None,
        origin: Default::default(),
        conversation: r.ctx.conversation,
        principal: r.ctx.principal,
        channel_instance: r.ctx.channel_instance.clone(),
        conversation_ref: r.ctx.conversation_ref.clone(),
        turn_id: TurnId("turn-dd".into()),
    };
    // Positive control: a fresh id runs normally (LLM used, hooks dialled, ends ok).
    run_turn(&r.deps, r.ctx, Some("go".into()), vec![])
        .await
        .unwrap();
    assert!(!r.deps.live_turns.is_live("turn-dd"));
    assert!(
        !r.fake.calls_with_delegation().is_empty(),
        "control: capability work happened"
    );
    let ended = r.sink.ended.lock().unwrap().clone().expect("turn ended");
    assert_eq!(ended.1, None, "control: ended without error");

    let calls_before = r.fake.calls_with_delegation().len();
    let llm = Arc::new(FakeLlm::scripted(vec![]));
    let mut deps = r.deps;
    deps.llm = llm.clone();
    let _first = deps.live_turns.register("turn-dd", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    assert_eq!(
        deps.live_turns.consume_budget("turn-dd", 5),
        BudgetOutcome::Allowed { used: 1 }
    );
    run_turn(&deps, again, Some("go".into()), vec![])
        .await
        .unwrap();
    let ended = r.sink.ended.lock().unwrap().clone().expect("turn ended");
    assert_eq!(
        ended.1.as_deref(),
        Some(kubeclaw_coordinator::turn::TURN_ERROR_MESSAGE),
        "the channel gets the fixed terminal error"
    );
    assert!(llm.requests().is_empty(), "the LLM was never called");
    assert_eq!(
        r.fake.calls_with_delegation().len(),
        calls_before,
        "no hook or capability was dialled (so nothing was minted)"
    );
    assert!(deps.live_turns.is_live("turn-dd"), "first entry untouched");
    assert_eq!(
        deps.live_turns.consume_budget("turn-dd", 5),
        BudgetOutcome::Allowed { used: 2 },
        "the first turn's budget counter was not reset or spent"
    );
}
