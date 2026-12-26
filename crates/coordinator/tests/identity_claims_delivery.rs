//! Principal claims on capability calls, hook calls and listing (spec §4.3), through the real
//! turn loop and `run_hooks` against real Postgres, with `FakeCapability` recording the tokens.
use kubeclaw_broker::{GroupClaim, IdentityClaims, KeyRing};
use kubeclaw_coordinator::capability::{CallResult, McpTool};
use kubeclaw_coordinator::ids::TurnId;
use kubeclaw_coordinator::jobs::FakeJobRunner;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::principal_claims::DEFAULT_IDENTITY_TOKEN_MAX_BYTES;
use kubeclaw_coordinator::turn::hooks::{run_hooks, HookKind};
use kubeclaw_coordinator::turn::{run_turn, OutboundSink, TurnContext, TurnDeps};
use kubeclaw_coordinator::{FakeCapability, RouteOutcome};
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::PrincipalId;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

use kubeclaw_test_support::fixtures::{
    add_member, grant_role, insert_channel, widen_unverified_ceiling,
};
mod common;
use common::shared_log_buf;

const IDP: &str = "oidc:https://idp.example:8443";

#[derive(Default)]
struct Sink {
    ended: Mutex<Option<(String, Option<String>)>>,
}
#[async_trait::async_trait]
impl OutboundSink for Sink {
    fn bind_turn(&self, _t: &str, _i: &str) {}
    async fn send_start(&self, _t: &str, _c: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_chunk(&self, _t: &str, _d: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_end(
        &self,
        _t: &str,
        text: &str,
        error: Option<String>,
        _rich: kubeclaw_coordinator::turn::OutboundRich,
    ) -> anyhow::Result<RouteOutcome> {
        *self.ended.lock().unwrap() = Some((text.to_string(), error));
        Ok(RouteOutcome::Delivered)
    }
}

struct World {
    pool: PgPool,
    ring: KeyRing,
    fake: Arc<FakeCapability>,
    _c: kubeclaw_test_support::Guard,
}

/// A user holding `capability:<cap>` on `chan` for every `caps` (and, for an UNVERIFIED channel,
/// the same resource in the global `unverified-ceiling`, so the call is permitted at all).
async fn user(
    pool: &PgPool,
    username: &str,
    email: Option<&str>,
    chan: &str,
    caps: &[&str],
    groups: &[(&str, &str)],
) -> PrincipalId {
    let id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, email, status) VALUES ($1, $2, 'active') RETURNING id"#,
    )
    .bind(username)
    .bind(email)
    .fetch_one(pool)
    .await
    .unwrap();
    for cap in caps {
        let resource = format!("capability:{cap}");
        grant_role(pool, "user", &id.to_string(), &resource).await;
        grant_role(pool, "channel_instance", chan, &resource).await;
        widen_unverified_ceiling(pool, &resource).await;
    }
    for (g, s) in groups {
        add_member(pool, id, g, s).await;
    }
    PrincipalId(id)
}

async fn register_capability(
    pool: &PgPool,
    name: &str,
    hooks: &[&str],
    claims: Option<serde_json::Value>,
) {
    let hooks: Vec<String> = hooks.iter().map(|s| s.to_string()).collect();
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses, identity_claims) VALUES ($1, $2, $3, '{}', $4, '{}'::jsonb, $5) ON CONFLICT (name) DO UPDATE SET identity_claims = EXCLUDED.identity_claims, hooks = EXCLUDED.hooks")
        .bind(name)
        .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
        .bind(format!("http://{name}:8080/mcp"))
        .bind(&hooks)
        .bind(&claims)
        .execute(pool)
        .await
        .unwrap();
}

fn text(t: &str) -> CallResult {
    CallResult {
        content: serde_json::json!([{"type": "text", "text": t}]),
        is_error: false, structured_content: None,
    }
}

async fn world(verification: &str) -> World {
    let (pool, c) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan-ic", verification).await;
    let mut results = HashMap::new();
    for tool in [
        "echo",
        "kubeclaw/on_turn_pre",
        "kubeclaw/on_turn_post",
        "kubeclaw/on_attachment",
    ] {
        results.insert(tool.to_string(), text("r"));
    }
    let fake = Arc::new(FakeCapability::new(
        vec![McpTool {
            name: "echo".into(),
            description: "d".into(),
            input_schema: serde_json::json!({"type": "object"}), title: None, output_schema: None, annotations: None,
        }],
        results,
    ));
    World {
        pool,
        ring: KeyRing::generate("k1"),
        fake,
        _c: c,
    }
}

fn deps(w: &World, script: Vec<Vec<StreamEvent>>, max_bytes: usize) -> TurnDeps {
    TurnDeps {
        services: Default::default(),
        usage: Default::default(),
        egress_tag_grace: Default::default(),
        background: std::sync::Arc::new(
            kubeclaw_coordinator::task::background::BackgroundJobs::new(
                kubeclaw_coordinator::config::BackgroundConfig::default(),
            ),
        ),
        pool: w.pool.clone(),
        policy: Arc::new(kubeclaw_policy::SqlPolicyEngine::new(w.pool.clone())),
        llm: Arc::new(FakeLlm::scripted(script)),
        jobs: Arc::new(FakeJobRunner::new(HashMap::new())),
        outbound: Arc::new(Sink::default()),
        builtins: vec![],
        capabilities: w.fake.clone(),
        keyring: Some(w.ring.clone()),
        capability_token_ttl: std::time::Duration::from_secs(60),
        identity_token_max_bytes: max_bytes,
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
    }
}

/// The model calls `<cap>__echo` for each capability in order, then ends.
fn call_script(caps: &[&str]) -> Vec<Vec<StreamEvent>> {
    let mut script: Vec<Vec<StreamEvent>> = caps
        .iter()
        .map(|c| {
            vec![
                StreamEvent::ToolCall {
                    id: format!("c-{c}"),
                    name: format!("{c}__echo"),
                    arguments: serde_json::json!({}),
                },
                StreamEvent::End {
                    stop_reason: "tool_use".into(),
                },
            ]
        })
        .collect();
    script.push(vec![
        StreamEvent::TextDelta("ok".into()),
        StreamEvent::End {
            stop_reason: "end_turn".into(),
        },
    ]);
    script
}

async fn ctx(w: &World, user: PrincipalId, thread: &str, turn: &str) -> TurnContext {
    TurnContext {
        started_via: None,
        kind: kubeclaw_coordinator::turn::TurnKind::Inbound,
        native_identity: None,
        native_message_id: None,
        origin: Default::default(),
        conversation: load_or_create_conversation(&w.pool, "chan-ic", thread)
            .await
            .unwrap(),
        principal: user,
        channel_instance: "chan-ic".into(),
        conversation_ref: thread.into(),
        turn_id: TurnId(turn.into()),
    }
}

/// The verified identity claims of every `tools/call` of `tool` on capability `cap`.
/// The tool-result message the model received on its next request, as JSON text.
fn last_tool_result_text(llm: &FakeLlm) -> String {
    let reqs = llm.requests();
    let m = reqs
        .last()
        .expect("a follow-up LLM request")
        .messages
        .last()
        .unwrap();
    m.content.to_string()
}

fn call_claims(w: &World, cap: &str, tool: &str) -> Vec<IdentityClaims> {
    w.fake
        .calls()
        .into_iter()
        .filter(|(ep, _, t)| ep.contains(&format!("//{cap}:")) && t == tool)
        .map(|(_, token, _)| {
            w.ring
                .verifying_only()
                .verify_identity(&token, cap)
                .expect("verifies")
        })
        .collect()
}

fn g(name: &str, source: &str) -> GroupClaim {
    GroupClaim::new(name, source)
}

#[tokio::test]
async fn a_capability_call_receives_exactly_the_declared_claims() {
    let w = world("oidc_jwt").await;
    let u = user(
        &w.pool,
        "ursula",
        Some("ursula@example.com"),
        "chan-ic",
        &["echo"],
        &[
            ("authors", IDP),
            ("authz-local", "local"),
            ("secret-team", "local"),
        ],
    )
    .await;
    register_capability(
        &w.pool,
        "echo",
        &[],
        Some(serde_json::json!({"username": true, "groups": {"prefixes": ["auth"]}})),
    )
    .await;
    run_turn(
        &deps(&w, call_script(&["echo"]), DEFAULT_IDENTITY_TOKEN_MAX_BYTES),
        ctx(&w, u, "t1", "turn-1").await,
        Some("go".into()),
        vec![],
    )
    .await
    .unwrap();
    let claims = call_claims(&w, "echo", "echo");
    assert_eq!(claims.len(), 1);
    let c = &claims[0];
    assert_eq!(c.channel_verified, Some(true));
    assert_eq!(c.username.as_deref(), Some("ursula"));
    assert_eq!(c.email, None, "email was not declared, so it never appears");
    assert_eq!(
        c.groups,
        Some(vec![g("authors", IDP), g("authz-local", "local")]),
        "secret-team is filtered out by the prefix"
    );
    assert_eq!(c.principal, u.0.to_string());
}

/// Attested analogue of `an_undeclared_capability_gets_only_channel_verified`: an
/// `adapter_attested` channel delivers `channel_verified: false` plus `channel_trust: attested`.
#[tokio::test]
async fn an_undeclared_capability_on_an_attested_channel_gets_the_two_trust_claims() {
    let w = world("adapter_attested").await;
    let u = user(
        &w.pool,
        "ursula",
        Some("ursula@example.com"),
        "chan-ic",
        &["plain"],
        &[("authors", "local")],
    )
    .await;
    kubeclaw_test_support::fixtures::widen_attested_ceiling(&w.pool, "capability:plain").await;
    register_capability(&w.pool, "plain", &[], None).await;
    run_turn(
        &deps(
            &w,
            call_script(&["plain"]),
            DEFAULT_IDENTITY_TOKEN_MAX_BYTES,
        ),
        ctx(&w, u, "t1", "turn-1").await,
        Some("go".into()),
        vec![],
    )
    .await
    .unwrap();
    let claims = call_claims(&w, "plain", "echo");
    assert_eq!(
        claims.len(),
        1,
        "the call happened (attested-ceiling widened)"
    );
    let c = &claims[0];
    assert_eq!(
        (
            c.channel_verified,
            c.channel_trust.as_deref(),
            c.username.clone(),
            c.email.clone(),
            c.groups.clone()
        ),
        (Some(false), Some("attested"), None, None, None)
    );
}

#[tokio::test]
async fn an_undeclared_capability_gets_only_channel_verified() {
    let w = world("oidc_jwt").await;
    let u = user(
        &w.pool,
        "ursula",
        Some("ursula@example.com"),
        "chan-ic",
        &["plain"],
        &[("authors", "local")],
    )
    .await;
    register_capability(&w.pool, "plain", &[], None).await;
    run_turn(
        &deps(
            &w,
            call_script(&["plain"]),
            DEFAULT_IDENTITY_TOKEN_MAX_BYTES,
        ),
        ctx(&w, u, "t1", "turn-1").await,
        Some("go".into()),
        vec![],
    )
    .await
    .unwrap();
    let c = &call_claims(&w, "plain", "echo")[0];
    assert_eq!(
        (
            c.channel_verified,
            c.username.clone(),
            c.email.clone(),
            c.groups.clone()
        ),
        (Some(true), None, None, None)
    );
    // positive control: the SAME user, channel and capability, once the manifest DECLARES, is disclosed
    register_capability(
        &w.pool,
        "plain",
        &[],
        Some(serde_json::json!({"username": true, "groups": true})),
    )
    .await;
    run_turn(
        &deps(
            &w,
            call_script(&["plain"]),
            DEFAULT_IDENTITY_TOKEN_MAX_BYTES,
        ),
        ctx(&w, u, "t2", "turn-2").await,
        Some("go".into()),
        vec![],
    )
    .await
    .unwrap();
    let declared = &call_claims(&w, "plain", "echo")[1];
    assert_eq!(declared.username.as_deref(), Some("ursula"));
    assert_eq!(declared.groups, Some(vec![g("authors", "local")]));
}

/// D4 (mutation 1, integration half): through the whole turn path.
#[tokio::test]
async fn an_unverified_channel_capability_call_receives_only_the_flag() {
    let w = world("none").await;
    let u = user(
        &w.pool,
        "ursula",
        Some("ursula@example.com"),
        "chan-ic",
        &["echo"],
        &[("authors", "local")],
    )
    .await;
    register_capability(
        &w.pool,
        "echo",
        &[],
        Some(serde_json::json!({"username": true, "email": true, "groups": true})),
    )
    .await;
    run_turn(
        &deps(&w, call_script(&["echo"]), DEFAULT_IDENTITY_TOKEN_MAX_BYTES),
        ctx(&w, u, "t1", "turn-1").await,
        Some("go".into()),
        vec![],
    )
    .await
    .unwrap();
    let claims = call_claims(&w, "echo", "echo");
    assert_eq!(
        claims.len(),
        1,
        "the call itself happened (the unverified-ceiling was widened)"
    );
    let c = &claims[0];
    assert_eq!(
        (
            c.channel_verified,
            c.username.clone(),
            c.email.clone(),
            c.groups.clone()
        ),
        (Some(false), None, None, None)
    );
    // positive control: the identical rig on a VERIFIED channel discloses the declaration
    let w2 = world("oidc_jwt").await;
    let u2 = user(
        &w2.pool,
        "ursula",
        Some("ursula@example.com"),
        "chan-ic",
        &["echo"],
        &[("authors", "local")],
    )
    .await;
    register_capability(
        &w2.pool,
        "echo",
        &[],
        Some(serde_json::json!({"username": true, "email": true, "groups": true})),
    )
    .await;
    run_turn(
        &deps(
            &w2,
            call_script(&["echo"]),
            DEFAULT_IDENTITY_TOKEN_MAX_BYTES,
        ),
        ctx(&w2, u2, "t1", "turn-1").await,
        Some("go".into()),
        vec![],
    )
    .await
    .unwrap();
    let c2 = &call_claims(&w2, "echo", "echo")[0];
    assert_eq!(c2.username.as_deref(), Some("ursula"));
    assert_eq!(c2.groups, Some(vec![g("authors", "local")]));
}

/// D7 (mutation 4): tool-LISTING tokens carry no claims, not even `channel_verified`.
#[tokio::test]
async fn listing_tokens_carry_no_claims_but_the_call_token_does() {
    let w = world("oidc_jwt").await;
    let u = user(
        &w.pool,
        "ursula",
        Some("ursula@example.com"),
        "chan-ic",
        &["echo"],
        &[("authors", "local")],
    )
    .await;
    register_capability(
        &w.pool,
        "echo",
        &[],
        Some(serde_json::json!({"username": true, "groups": true})),
    )
    .await;
    run_turn(
        &deps(&w, call_script(&["echo"]), DEFAULT_IDENTITY_TOKEN_MAX_BYTES),
        ctx(&w, u, "t1", "turn-1").await,
        Some("go".into()),
        vec![],
    )
    .await
    .unwrap();
    let listing: Vec<IdentityClaims> = w
        .fake
        .calls()
        .into_iter()
        .filter(|(_, _, t)| t.is_empty())
        .map(|(_, token, _)| {
            w.ring
                .verifying_only()
                .verify_identity(&token, "echo")
                .unwrap()
        })
        .collect();
    assert!(
        !listing.is_empty(),
        "the turn listed the capability's tools"
    );
    for c in &listing {
        assert_eq!(
            (
                c.channel_verified,
                c.username.clone(),
                c.email.clone(),
                c.groups.clone()
            ),
            (None, None, None, None),
            "{c:?}"
        );
        assert_eq!(
            c.principal,
            u.0.to_string(),
            "listing still identifies the principal"
        );
    }
    let call = &call_claims(&w, "echo", "echo")[0];
    assert!(
        call.username.is_some() && call.groups.is_some(),
        "positive control: the call token carries the claims"
    );
}

#[tokio::test]
async fn hook_calls_carry_claims_per_the_hook_capabilitys_declaration() {
    let w = world("oidc_jwt").await;
    let u = user(
        &w.pool,
        "ursula",
        Some("ursula@example.com"),
        "chan-ic",
        &["hooky", "quiet"],
        &[("authors", IDP), ("ops", "local")],
    )
    .await;
    register_capability(
        &w.pool,
        "hooky",
        &["kubeclaw/on_turn_pre"],
        Some(serde_json::json!({"email": true, "groups": {"sources": ["oidc:*"]}})),
    )
    .await;
    register_capability(&w.pool, "quiet", &["kubeclaw/on_turn_pre"], None).await;
    let d = deps(&w, vec![], DEFAULT_IDENTITY_TOKEN_MAX_BYTES);
    let out = run_hooks(
        &d,
        &ctx(&w, u, "t1", "turn-1").await,
        HookKind::OnTurnPre,
        serde_json::json!({}),
    )
    .await
    .unwrap();
    assert_eq!(out.len(), 2, "both hooks ran");
    let hooky = &call_claims(&w, "hooky", "kubeclaw/on_turn_pre")[0];
    assert_eq!(hooky.email, Some(Some("ursula@example.com".to_string())));
    assert_eq!(
        hooky.groups,
        Some(vec![g("authors", IDP)]),
        "source filter applies to hooks too"
    );
    assert_eq!(hooky.username, None);
    let quiet = &call_claims(&w, "quiet", "kubeclaw/on_turn_pre")[0];
    assert_eq!(
        (
            quiet.channel_verified,
            quiet.email.clone(),
            quiet.groups.clone()
        ),
        (Some(true), None, None)
    );
}

/// Review Focus 2: an over-budget user fails one call while another user succeeds on the same capability.
#[tokio::test]
async fn an_over_budget_user_fails_one_call_while_another_user_succeeds() {
    let w = world("oidc_jwt").await;
    let big_groups: Vec<(String, String)> = (0..40)
        .map(|i| {
            (
                format!("department-{i:03}-engineering"),
                "local".to_string(),
            )
        })
        .collect();
    let refs: Vec<(&str, &str)> = big_groups
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    let big = user(&w.pool, "big", None, "chan-ic", &["echo"], &refs).await;
    let small = user(
        &w.pool,
        "small",
        None,
        "chan-ic",
        &["echo"],
        &[("authors", "local")],
    )
    .await;
    register_capability(
        &w.pool,
        "echo",
        &[],
        Some(serde_json::json!({"username": true, "groups": true})),
    )
    .await;
    // Self-measuring: the budget is EXACTLY the small user's own call token under a roomy budget.
    run_turn(
        &deps(&w, call_script(&["echo"]), 1 << 20),
        ctx(&w, small, "ts0", "turn-s0").await,
        Some("go".into()),
        vec![],
    )
    .await
    .unwrap();
    let budget = w
        .fake
        .calls()
        .into_iter()
        .find(|(_, _, t)| t == "echo")
        .unwrap()
        .1
        .len();
    assert_eq!(
        call_claims(&w, "echo", "echo").len(),
        1,
        "the measuring call"
    );
    let sink_big = Arc::new(Sink::default());
    let llm_big = Arc::new(FakeLlm::scripted(call_script(&["echo"])));
    let mut d = deps(&w, call_script(&["echo"]), budget);
    d.llm = llm_big.clone();
    d.outbound = sink_big.clone();
    run_turn(
        &d,
        ctx(&w, big, "tb", "turn-big").await,
        Some("go".into()),
        vec![],
    )
    .await
    .unwrap();
    assert_eq!(
        call_claims(&w, "echo", "echo").len(),
        1,
        "the over-budget call must never reach the capability"
    );
    let (text, error) = sink_big.ended.lock().unwrap().clone().unwrap();
    assert!(
        error.is_none(),
        "one failed call must not fail the turn: {error:?}"
    );
    assert!(text.contains("ok"), "the turn still completes: {text}");
    let seen = last_tool_result_text(&llm_big);
    assert!(
        seen.contains(
            "\"capability tool echo__echo could not be called: identity_claims_too_large\""
        ),
        "{seen}"
    );
    assert!(
        !seen.contains("department-") && !seen.contains("big"),
        "no claim value may reach the model: {seen}"
    );
    // positive control: the small user, at exactly the same budget (the boundary), still succeeds
    run_turn(
        &deps(&w, call_script(&["echo"]), budget),
        ctx(&w, small, "ts", "turn-small").await,
        Some("go".into()),
        vec![],
    )
    .await
    .unwrap();
    assert_eq!(
        call_claims(&w, "echo", "echo").len(),
        2,
        "the other user's call went through"
    );
}

/// Review Focus 3: a hook mint failure follows the hook kind's own posture.
#[tokio::test]
async fn a_hook_mint_failure_follows_the_hook_kinds_posture() {
    let w = world("oidc_jwt").await;
    let groups: Vec<(String, String)> = (0..40)
        .map(|i| {
            (
                format!("department-{i:03}-engineering"),
                "local".to_string(),
            )
        })
        .collect();
    let refs: Vec<(&str, &str)> = groups
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    let u = user(
        &w.pool,
        "big",
        None,
        "chan-ic",
        &["greedy", "modest", "strict"],
        &refs,
    )
    .await;
    let all = serde_json::json!({"groups": true});
    register_capability(
        &w.pool,
        "greedy",
        &["kubeclaw/on_turn_pre"],
        Some(all.clone()),
    )
    .await;
    register_capability(&w.pool, "modest", &["kubeclaw/on_turn_pre"], None).await;
    register_capability(&w.pool, "strict", &["kubeclaw/on_attachment"], Some(all)).await;
    // Self-measuring: the budget is EXACTLY the claim-light `modest` hook token under a roomy budget.
    let roomy = deps(&w, vec![], 1 << 20);
    run_hooks(
        &roomy,
        &ctx(&w, u, "t0", "turn-0").await,
        HookKind::OnTurnPre,
        serde_json::json!({}),
    )
    .await
    .unwrap();
    let budget = w
        .fake
        .calls()
        .into_iter()
        .find(|(ep, _, t)| ep.contains("//modest:") && t == "kubeclaw/on_turn_pre")
        .unwrap()
        .1
        .len();
    let d = deps(&w, vec![], budget);
    // fail-open: `greedy` is skipped, `modest` still runs (at the boundary), the phase returns Ok
    let out = run_hooks(
        &d,
        &ctx(&w, u, "t1", "turn-1").await,
        HookKind::OnTurnPre,
        serde_json::json!({}),
    )
    .await
    .unwrap();
    assert_eq!(out.len(), 1, "only the within-budget hook contributed");
    assert_eq!(
        call_claims(&w, "greedy", "kubeclaw/on_turn_pre").len(),
        1,
        "never dialled again (only the measuring call)"
    );
    assert_eq!(call_claims(&w, "modest", "kubeclaw/on_turn_pre").len(), 2);
    // fail-closed: the same over-budget mint aborts on_attachment
    let err = run_hooks(
        &d,
        &ctx(&w, u, "t1", "turn-1").await,
        HookKind::OnAttachment,
        serde_json::json!({}),
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("identity_claims_too_large"),
        "{err}"
    );
    // positive control: with the roomy budget the strict hook runs
    assert!(run_hooks(
        &roomy,
        &ctx(&w, u, "t1", "turn-1").await,
        HookKind::OnAttachment,
        serde_json::json!({})
    )
    .await
    .is_ok());
}

/// Spec §12 C1: an unresolvable channel instance fails the hook mint closed (no claim-free
/// fallback); the hook kind's own posture then decides: fail-open skips, fail-closed aborts.
#[tokio::test]
async fn an_unresolvable_channel_follows_the_hook_kinds_posture_and_never_mints_claim_free() {
    let w = world("oidc_jwt").await;
    let u = user(
        &w.pool,
        "ursula",
        Some("ursula@example.com"),
        "chan-ic",
        &["pre", "att"],
        &[],
    )
    .await;
    let decl = Some(serde_json::json!({"email": true}));
    register_capability(&w.pool, "pre", &["kubeclaw/on_turn_pre"], decl.clone()).await;
    register_capability(&w.pool, "att", &["kubeclaw/on_attachment"], decl).await;
    let d = deps(&w, vec![], DEFAULT_IDENTITY_TOKEN_MAX_BYTES);
    let c = ctx(&w, u, "t1", "turn-1").await;
    // positive control: channel present -> both hooks run and receive claims
    assert_eq!(
        run_hooks(&d, &c, HookKind::OnTurnPre, serde_json::json!({}))
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        run_hooks(&d, &c, HookKind::OnAttachment, serde_json::json!({}))
            .await
            .is_ok()
    );
    assert_eq!(
        call_claims(&w, "pre", "kubeclaw/on_turn_pre")[0].email,
        Some(Some("ursula@example.com".to_string()))
    );
    assert_eq!(call_claims(&w, "att", "kubeclaw/on_attachment").len(), 1);
    let before = w.fake.calls().len();

    // the channel instance is deleted mid-turn; its role grants (keyed by id, no FK) remain, so
    // the hooks are still authorized and only the mint's channel lookup fails
    sqlx::query("DELETE FROM channel_instance WHERE id = 'chan-ic'")
        .execute(&w.pool)
        .await
        .unwrap();
    let gone = &c;
    // fail-open kind: skipped, the turn completes, nothing dialled
    let out = run_hooks(&d, gone, HookKind::OnTurnPre, serde_json::json!({}))
        .await
        .unwrap();
    assert!(out.is_empty(), "the fail-open hook was skipped");
    // fail-closed kind: aborts
    let err = run_hooks(&d, gone, HookKind::OnAttachment, serde_json::json!({}))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("minting identity failed"), "{err}");
    assert_eq!(
        w.fake.calls().len(),
        before,
        "no claim-free token was minted and dialled"
    );
}

/// Review Focus 4: a new declaration and a new membership apply to the NEXT turn.
#[tokio::test]
async fn a_new_declaration_and_new_membership_apply_to_the_next_turn() {
    let w = world("oidc_jwt").await;
    let u = user(
        &w.pool,
        "ursula",
        Some("ursula@example.com"),
        "chan-ic",
        &["echo"],
        &[("authors", "local")],
    )
    .await;
    register_capability(
        &w.pool,
        "echo",
        &[],
        Some(serde_json::json!({"username": true})),
    )
    .await;
    run_turn(
        &deps(&w, call_script(&["echo"]), DEFAULT_IDENTITY_TOKEN_MAX_BYTES),
        ctx(&w, u, "t1", "turn-1").await,
        Some("go".into()),
        vec![],
    )
    .await
    .unwrap();
    let first = &call_claims(&w, "echo", "echo")[0];
    assert_eq!(
        (first.username.is_some(), first.groups.clone()),
        (true, None)
    );
    // widen the declaration and add a membership between turns
    register_capability(
        &w.pool,
        "echo",
        &[],
        Some(serde_json::json!({"username": true, "groups": true})),
    )
    .await;
    add_member(&w.pool, u.0, "ops", "local").await;
    run_turn(
        &deps(&w, call_script(&["echo"]), DEFAULT_IDENTITY_TOKEN_MAX_BYTES),
        ctx(&w, u, "t2", "turn-2").await,
        Some("go".into()),
        vec![],
    )
    .await
    .unwrap();
    let second = &call_claims(&w, "echo", "echo")[1];
    assert_eq!(
        second.groups,
        Some(vec![g("authors", "local"), g("ops", "local")]),
        "no cross-turn cache"
    );
    // narrowing applies on the next turn too
    register_capability(&w.pool, "echo", &[], None).await;
    run_turn(
        &deps(&w, call_script(&["echo"]), DEFAULT_IDENTITY_TOKEN_MAX_BYTES),
        ctx(&w, u, "t3", "turn-3").await,
        Some("go".into()),
        vec![],
    )
    .await
    .unwrap();
    let third = &call_claims(&w, "echo", "echo")[2];
    assert_eq!(
        (
            third.username.clone(),
            third.groups.clone(),
            third.channel_verified
        ),
        (None, None, Some(true))
    );
}

/// §4.7 / D12: the claim NAMES are logged, never values, never the token.
#[tokio::test]
async fn the_disclosed_claim_names_are_logged_and_no_value_is() {
    let buf = shared_log_buf();
    let w = world("oidc_jwt").await;
    let u = user(
        &w.pool,
        "very-secret-username",
        Some("leaky@example.com"),
        "chan-ic",
        &["logcap"],
        &[("hush-group", "local")],
    )
    .await;
    register_capability(
        &w.pool,
        "logcap",
        &[],
        Some(serde_json::json!({"username": true, "email": true, "groups": true})),
    )
    .await;
    run_turn(
        &deps(
            &w,
            call_script(&["logcap"]),
            DEFAULT_IDENTITY_TOKEN_MAX_BYTES,
        ),
        ctx(&w, u, "t1", "turn-1").await,
        Some("go".into()),
        vec![],
    )
    .await
    .unwrap();
    let log = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
    assert!(
        log.lines().any(|l| l.contains("workload=capability:logcap")
            && l.contains(
                "identity_claims=[\"channel_verified\", \"channel_trust\", \"username\", \"email\", \"groups\"]"
            )),
        "the workload and the claim NAMES are logged: {log}"
    );
    for secret in ["very-secret-username", "leaky@example.com", "hush-group"] {
        assert!(
            !log.contains(secret),
            "claim VALUE {secret:?} leaked into the log"
        );
    }
    let token = w
        .fake
        .calls()
        .into_iter()
        .find(|(_, _, t)| t == "echo")
        .unwrap()
        .1;
    assert!(
        !log.contains(&token),
        "the token itself must never be logged"
    );
}

async fn register_tool(pool: &PgPool, name: &str, timeout: i32, claims: Option<serde_json::Value>) {
    sqlx::query("INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace, uses, identity_claims) VALUES ($1, $2, 'd', '{}'::jsonb, '{}', '{}'::jsonb, $3, false, '{}'::jsonb, $4) ON CONFLICT (name) DO UPDATE SET identity_claims = EXCLUDED.identity_claims")
        .bind(name)
        .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
        .bind(timeout)
        .bind(&claims)
        .execute(pool)
        .await
        .unwrap();
}

async fn grant_tool(pool: &PgPool, user: PrincipalId, chan: &str, tool: &str) {
    for (kind, id) in [
        ("user", user.0.to_string()),
        ("channel_instance", chan.to_string()),
    ] {
        grant_role(pool, kind, &id, &format!("tool:{tool}")).await;
    }
}

fn tool_script(tools: &[&str]) -> Vec<Vec<StreamEvent>> {
    let mut script: Vec<Vec<StreamEvent>> = tools
        .iter()
        .map(|t| {
            vec![
                StreamEvent::ToolCall {
                    id: format!("c-{t}"),
                    name: t.to_string(),
                    arguments: serde_json::json!({}),
                },
                StreamEvent::End {
                    stop_reason: "tool_use".into(),
                },
            ]
        })
        .collect();
    script.push(vec![
        StreamEvent::TextDelta("ok".into()),
        StreamEvent::End {
            stop_reason: "end_turn".into(),
        },
    ]);
    script
}

fn exp_of(token: &str) -> i64 {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    let payload = URL_SAFE_NO_PAD
        .decode(token.split('.').nth(1).unwrap())
        .unwrap();
    serde_json::from_slice::<serde_json::Value>(&payload).unwrap()["exp"]
        .as_i64()
        .unwrap()
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn ok_job() -> kubeclaw_coordinator::jobs::JobResult {
    kubeclaw_coordinator::jobs::JobResult::Ok(serde_json::json!({"content": [], "isError": false}))
}

#[tokio::test]
async fn a_tool_job_is_handed_an_identity_only_when_it_declares_claims() {
    let w = world("oidc_jwt").await;
    let u = user(
        &w.pool,
        "ursula",
        Some("ursula@example.com"),
        "chan-ic",
        &[],
        &[("authors", IDP)],
    )
    .await;
    register_tool(&w.pool, "plain_tool", 40, None).await;
    register_tool(
        &w.pool,
        "claim_tool",
        40,
        Some(serde_json::json!({"email": true, "groups": {"sources": ["oidc:*"]}})),
    )
    .await;
    grant_tool(&w.pool, u, "chan-ic", "plain_tool").await;
    grant_tool(&w.pool, u, "chan-ic", "claim_tool").await;
    let mut canned = HashMap::new();
    canned.insert("plain_tool".to_string(), ok_job());
    canned.insert("claim_tool".to_string(), ok_job());
    let jobs = Arc::new(FakeJobRunner::new(canned));
    let mut d = deps(
        &w,
        tool_script(&["plain_tool", "claim_tool"]),
        DEFAULT_IDENTITY_TOKEN_MAX_BYTES,
    );
    d.jobs = jobs.clone();
    run_turn(
        &d,
        ctx(&w, u, "t1", "turn-1").await,
        Some("go".into()),
        vec![],
    )
    .await
    .unwrap();
    assert_eq!(
        jobs.identities_for("plain_tool"),
        vec![None],
        "no declaration -> no identity"
    );
    let ids = jobs.identities_for("claim_tool");
    let tok = ids[0]
        .as_deref()
        .expect("declared -> an identity (positive control)");
    let c = w
        .ring
        .verifying_only()
        .verify_identity(tok, "tool:claim_tool")
        .expect("aud is tool:<name>");
    assert_eq!(c.principal, u.0.to_string());
    assert_eq!(c.channel_verified, Some(true));
    assert_eq!(c.email, Some(Some("ursula@example.com".to_string())));
    assert_eq!(c.groups, Some(vec![g("authors", IDP)]));
    assert_eq!(c.username, None, "username was not declared");
    // exp = timeout_seconds (40) + 15 s, the broker-token formula
    let remaining = exp_of(tok) - now_secs();
    assert!(
        (53..=56).contains(&remaining),
        "exp must be timeout + 15 s from now, got {remaining}s"
    );
    // it must not verify for another audience
    assert!(w
        .ring
        .verifying_only()
        .verify_identity(tok, "plain_tool")
        .is_err());
}

#[tokio::test]
async fn an_unverified_channel_tool_job_identity_carries_only_the_flag() {
    let w = world("none").await;
    let u = user(
        &w.pool,
        "ursula",
        Some("ursula@example.com"),
        "chan-ic",
        &[],
        &[("authors", "local")],
    )
    .await;
    register_tool(
        &w.pool,
        "claim_tool",
        40,
        Some(serde_json::json!({"username": true, "email": true, "groups": true})),
    )
    .await;
    grant_tool(&w.pool, u, "chan-ic", "claim_tool").await;
    widen_unverified_ceiling(&w.pool, "tool:claim_tool").await;
    let mut canned = HashMap::new();
    canned.insert("claim_tool".to_string(), ok_job());
    let jobs = Arc::new(FakeJobRunner::new(canned));
    let mut d = deps(
        &w,
        tool_script(&["claim_tool"]),
        DEFAULT_IDENTITY_TOKEN_MAX_BYTES,
    );
    d.jobs = jobs.clone();
    run_turn(
        &d,
        ctx(&w, u, "t1", "turn-1").await,
        Some("go".into()),
        vec![],
    )
    .await
    .unwrap();
    let tok = jobs.identities_for("claim_tool")[0]
        .clone()
        .expect("the Job ran with an identity");
    let c = w
        .ring
        .verifying_only()
        .verify_identity(&tok, "tool:claim_tool")
        .unwrap();
    assert_eq!(
        (c.channel_verified, c.username, c.email, c.groups),
        (Some(false), None, None, None)
    );
    // positive control: the SAME user and tool once the channel is verified is disclosed the declaration
    sqlx::query(
        "UPDATE channel_manifest SET verification = 'oidc_jwt' WHERE type = 'chan-ic-type'",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    let mut d2 = deps(
        &w,
        tool_script(&["claim_tool"]),
        DEFAULT_IDENTITY_TOKEN_MAX_BYTES,
    );
    d2.jobs = jobs.clone();
    run_turn(
        &d2,
        ctx(&w, u, "t2", "turn-2").await,
        Some("go".into()),
        vec![],
    )
    .await
    .unwrap();
    let tok2 = jobs.identities_for("claim_tool")[1]
        .clone()
        .expect("second Job");
    let c2 = w
        .ring
        .verifying_only()
        .verify_identity(&tok2, "tool:claim_tool")
        .unwrap();
    assert_eq!(c2.channel_verified, Some(true));
    assert_eq!(c2.username.as_deref(), Some("ursula"));
    assert_eq!(c2.groups, Some(vec![g("authors", "local")]));
}

/// Spec §3.4: over budget -> the Job is NOT created and the tool result is the error.
#[tokio::test]
async fn an_over_budget_tool_job_is_not_created_and_the_result_carries_the_code() {
    let w = world("oidc_jwt").await;
    let groups: Vec<(String, String)> = (0..40)
        .map(|i| {
            (
                format!("department-{i:03}-engineering"),
                "local".to_string(),
            )
        })
        .collect();
    let refs: Vec<(&str, &str)> = groups
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    let big = user(&w.pool, "big", None, "chan-ic", &[], &refs).await;
    let small = user(
        &w.pool,
        "small",
        None,
        "chan-ic",
        &[],
        &[("authors", "local")],
    )
    .await;
    register_tool(
        &w.pool,
        "claim_tool",
        40,
        Some(serde_json::json!({"groups": true})),
    )
    .await;
    for u in [big, small] {
        grant_tool(&w.pool, u, "chan-ic", "claim_tool").await;
    }
    let mut canned = HashMap::new();
    canned.insert("claim_tool".to_string(), ok_job());
    let jobs = Arc::new(FakeJobRunner::new(canned));
    // Self-measuring: the budget is EXACTLY the small user's own Job identity under a roomy budget.
    let mut measure = deps(&w, tool_script(&["claim_tool"]), 1 << 20);
    measure.jobs = jobs.clone();
    run_turn(
        &measure,
        ctx(&w, small, "ts0", "turn-s0").await,
        Some("go".into()),
        vec![],
    )
    .await
    .unwrap();
    let budget = jobs.identities_for("claim_tool")[0]
        .clone()
        .expect("measuring Job")
        .len();
    let sink = Arc::new(Sink::default());
    let mut d = deps(&w, tool_script(&["claim_tool"]), budget);
    let llm_big = Arc::new(FakeLlm::scripted(tool_script(&["claim_tool"])));
    d.llm = llm_big.clone();
    d.jobs = jobs.clone();
    d.outbound = sink.clone();
    run_turn(
        &d,
        ctx(&w, big, "tb", "turn-big").await,
        Some("go".into()),
        vec![],
    )
    .await
    .unwrap();
    assert_eq!(
        jobs.received().len(),
        1,
        "no Job may be created for an over-budget identity (only the measuring Job exists)"
    );
    assert_eq!(
        sink.ended.lock().unwrap().clone().unwrap().1,
        None,
        "one failed call does not fail the turn"
    );
    let seen = last_tool_result_text(&llm_big);
    assert!(
        seen.contains("\"tool claim_tool could not be run: identity_claims_too_large\""),
        "{seen}"
    );
    assert!(
        !seen.contains("department-") && !seen.contains("big"),
        "no claim value may reach the model: {seen}"
    );
    // positive control: the small user's Job IS created at exactly the same budget (the boundary)
    let mut d2 = deps(&w, tool_script(&["claim_tool"]), budget);
    d2.jobs = jobs.clone();
    run_turn(
        &d2,
        ctx(&w, small, "ts", "turn-small").await,
        Some("go".into()),
        vec![],
    )
    .await
    .unwrap();
    assert_eq!(jobs.identities_for("claim_tool").len(), 2);
}

/// Review Focus 5 / spec §12 C1: a tool and a capability sharing a name must NOT share an audience.
#[tokio::test]
async fn a_tool_job_identity_audience_is_prefixed_so_a_same_named_capability_rejects_it() {
    let w = world("oidc_jwt").await;
    let u = user(&w.pool, "ursula", None, "chan-ic", &[], &[]).await;
    register_tool(
        &w.pool,
        "echo",
        40,
        Some(serde_json::json!({"username": true})),
    )
    .await;
    register_capability(
        &w.pool,
        "echo",
        &[],
        Some(serde_json::json!({"groups": true})),
    )
    .await;
    grant_tool(&w.pool, u, "chan-ic", "echo").await;
    let mut canned = HashMap::new();
    canned.insert("echo".to_string(), ok_job());
    let jobs = Arc::new(FakeJobRunner::new(canned));
    let mut d = deps(&w, tool_script(&["echo"]), DEFAULT_IDENTITY_TOKEN_MAX_BYTES);
    d.jobs = jobs.clone();
    run_turn(
        &d,
        ctx(&w, u, "t1", "turn-1").await,
        Some("go".into()),
        vec![],
    )
    .await
    .unwrap();
    let tok = jobs.identities_for("echo")[0].clone().unwrap();
    let c = w
        .ring
        .verifying_only()
        .verify_identity(&tok, "tool:echo")
        .expect("aud == tool:echo (positive control)");
    assert_eq!(c.username.as_deref(), Some("ursula"));
    assert_eq!(
        c.groups, None,
        "it carries the TOOL's declaration, not the same-named capability's"
    );
    // Cross-kind replay is PREVENTED: the same-named capability `echo` rejects the file token.
    assert!(w
        .ring
        .verifying_only()
        .verify_identity(&tok, "echo")
        .is_err());
}

// ---------- conversation_kind through the real turn loop ----------

async fn set_kind(w: &World, conv: kubeclaw_store::conversation::ConversationId, raw: i32) {
    kubeclaw_store::conversation::record_kind(&w.pool, conv, raw).await.unwrap();
}

#[tokio::test]
async fn a_memory_style_capability_sees_direct_in_a_dm_and_group_in_a_group() {
    let w = world("oidc_jwt").await;
    let u = user(&w.pool, "ursula", None, "chan-ic", &["mem"], &[]).await;
    register_capability(&w.pool, "mem", &[], Some(serde_json::json!({"conversation_kind": true}))).await;
    for (thread, raw, turn) in [("dm-1", 1, "turn-dm"), ("room-1", 2, "turn-room")] {
        let c = ctx(&w, u, thread, turn).await;
        set_kind(&w, c.conversation, raw).await;
        run_turn(&deps(&w, call_script(&["mem"]), DEFAULT_IDENTITY_TOKEN_MAX_BYTES), c, Some("go".into()), vec![]).await.unwrap();
    }
    let kinds: Vec<Option<String>> = call_claims(&w, "mem", "echo").into_iter().map(|c| c.conversation_kind).collect();
    assert_eq!(kinds, vec![Some("direct".to_string()), Some("group".to_string())]);
    // a kind-only declaration discloses nothing about the user
    let c = &call_claims(&w, "mem", "echo")[0];
    assert_eq!((c.username.clone(), c.email.clone(), c.groups.clone()), (None, None, None));
}

#[tokio::test]
async fn an_undeclared_capability_receives_no_conversation_kind() {
    let w = world("oidc_jwt").await;
    let u = user(&w.pool, "ursula", None, "chan-ic", &["plain"], &[]).await;
    register_capability(&w.pool, "plain", &[], None).await;
    let c = ctx(&w, u, "dm-1", "turn-1").await;
    set_kind(&w, c.conversation, 1).await;
    run_turn(&deps(&w, call_script(&["plain"]), DEFAULT_IDENTITY_TOKEN_MAX_BYTES), c, Some("go".into()), vec![]).await.unwrap();
    assert_eq!(call_claims(&w, "plain", "echo")[0].conversation_kind, None, "opt-in: nothing declared, nothing sent");
}

/// Scheduled and task-result turns of a conversation read the STORED kind: a group stays "group", and a DM now reads "direct"
/// (before this change the capability could not know either way).
#[tokio::test]
async fn a_scheduled_turn_reads_the_stored_kind_of_its_conversation() {
    let w = world("oidc_jwt").await;
    let u = user(&w.pool, "ursula", None, "chan-ic", &["mem"], &[]).await;
    register_capability(&w.pool, "mem", &[], Some(serde_json::json!({"conversation_kind": true}))).await;
    for (thread, raw, turn) in [("sched-group", 2, "turn-g"), ("sched-dm", 1, "turn-d")] {
        let mut c = ctx(&w, u, thread, turn).await;
        c.kind = kubeclaw_coordinator::turn::TurnKind::Scheduled;
        set_kind(&w, c.conversation, raw).await;
        run_turn(&deps(&w, call_script(&["mem"]), DEFAULT_IDENTITY_TOKEN_MAX_BYTES), c, Some("go".into()), vec![]).await.unwrap();
    }
    let kinds: Vec<Option<String>> = call_claims(&w, "mem", "echo").into_iter().map(|c| c.conversation_kind).collect();
    assert_eq!(kinds, vec![Some("group".to_string()), Some("direct".to_string())]);
}

#[tokio::test]
async fn a_hook_and_a_tool_job_carry_the_claim_when_declared() {
    let w = world("oidc_jwt").await;
    let u = user(&w.pool, "ursula", None, "chan-ic", &["hooky"], &[]).await;
    register_capability(&w.pool, "hooky", &["kubeclaw/on_turn_pre"], Some(serde_json::json!({"conversation_kind": true}))).await;
    register_tool(&w.pool, "kind_tool", 40, Some(serde_json::json!({"conversation_kind": true}))).await;
    register_tool(&w.pool, "plain_tool", 40, None).await;
    grant_tool(&w.pool, u, "chan-ic", "kind_tool").await;
    grant_tool(&w.pool, u, "chan-ic", "plain_tool").await;
    let c = ctx(&w, u, "dm-1", "turn-1").await;
    set_kind(&w, c.conversation, 1).await;
    // the hook (a different TurnContext on the same conversation)
    let hook_ctx = ctx(&w, u, "dm-1", "turn-hook").await;
    run_hooks(
        &deps(&w, vec![], DEFAULT_IDENTITY_TOKEN_MAX_BYTES),
        &hook_ctx,
        HookKind::OnTurnPre,
        serde_json::json!({}),
    )
    .await
    .unwrap();
    assert_eq!(call_claims(&w, "hooky", "kubeclaw/on_turn_pre")[0].conversation_kind.as_deref(), Some("direct"));
    // the tool Job: a kind-ONLY declaration is non-empty, so the Job is handed an identity (positive control: plain_tool gets none)
    let mut canned = HashMap::new();
    canned.insert("kind_tool".to_string(), ok_job());
    canned.insert("plain_tool".to_string(), ok_job());
    let jobs = Arc::new(FakeJobRunner::new(canned));
    let mut d = deps(&w, tool_script(&["kind_tool", "plain_tool"]), DEFAULT_IDENTITY_TOKEN_MAX_BYTES);
    d.jobs = jobs.clone();
    run_turn(&d, c, Some("go".into()), vec![]).await.unwrap();
    assert_eq!(jobs.identities_for("plain_tool"), vec![None]);
    let tok = jobs.identities_for("kind_tool")[0].clone().expect("a kind-only declaration mints for a tool Job");
    let claims = w.ring.verifying_only().verify_identity(&tok, "tool:kind_tool").unwrap();
    assert_eq!(claims.conversation_kind.as_deref(), Some("direct"));
    assert_eq!((claims.username, claims.email, claims.groups), (None, None, None));
}

/// D7 again: tool-LISTING tokens carry no claims, `conversation_kind` included.
#[tokio::test]
async fn listing_tokens_carry_no_conversation_kind_but_the_call_token_does() {
    let w = world("oidc_jwt").await;
    let u = user(&w.pool, "ursula", None, "chan-ic", &["mem"], &[]).await;
    register_capability(&w.pool, "mem", &[], Some(serde_json::json!({"conversation_kind": true}))).await;
    let c = ctx(&w, u, "dm-1", "turn-1").await;
    set_kind(&w, c.conversation, 1).await;
    run_turn(&deps(&w, call_script(&["mem"]), DEFAULT_IDENTITY_TOKEN_MAX_BYTES), c, Some("go".into()), vec![]).await.unwrap();
    let listing: Vec<IdentityClaims> = w
        .fake
        .calls()
        .into_iter()
        .filter(|(_, _, t)| t.is_empty())
        .map(|(_, token, _)| w.ring.verifying_only().verify_identity(&token, "mem").unwrap())
        .collect();
    assert!(!listing.is_empty(), "the turn listed the capability's tools");
    assert!(listing.iter().all(|c| c.conversation_kind.is_none()), "{listing:?}");
    assert_eq!(call_claims(&w, "mem", "echo")[0].conversation_kind.as_deref(), Some("direct"), "positive control");
}
