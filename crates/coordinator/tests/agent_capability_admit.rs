//! Task 2 of docs/plans/2026-11-23-v2-gateway-agent-runs.md (spec G3, G4): the admission core's capability origin. The endpoint is
//! Task 4, so the origin is called directly. Every refusal test has an accepted twin that differs only in the property under test.

mod common;

use common::{grant_both, insert_channel, insert_user, rich_deps, turn_ctx, RecordingSink};
use kubeclaw_coordinator::capability::CallResult;
use kubeclaw_coordinator::jobs::FakeJobRunner;
use kubeclaw_coordinator::llm::FakeLlm;
use kubeclaw_coordinator::turn::agent::{self, CapabilityAdmit, ATTACHMENT_NOT_AVAILABLE, PROFILE_NOT_AVAILABLE};
use kubeclaw_coordinator::turn::control::{AgentRunLimits, TurnControl};
use kubeclaw_coordinator::turn::{TurnContext, TurnDeps};
use kubeclaw_coordinator::FakeCapability;
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

const CHAN: &str = "chan-a";
const VIA: &str = "capability:echo";

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    deps: TurnDeps,
    principal: PrincipalId,
    ctx: TurnContext,
    _live: kubeclaw_coordinator::turn::live::LiveTurnGuard,
}

/// A user on `chan-a` holding exactly the resources in `grants`, with a LIVE turn (one agent slot per turn).
async fn world(grants: &[&str]) -> W {
    world_with_tools(grants, vec![]).await
}

/// As `world`, with capability `echo` listing `tools` (so the principal sees `echo__<tool>`).
async fn world_with_tools(grants: &[&str], tools: Vec<kubeclaw_coordinator::McpTool>) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let principal = insert_user(&pool, "ann").await;
    insert_channel(&pool, CHAN).await;
    common::seed_capability(&pool, "echo", "http://echo.test/mcp", &[]).await;
    for r in grants {
        grant_both(&pool, &principal, CHAN, r).await;
    }
    let mut deps = rich_deps(pool.clone(), Arc::new(FakeLlm::scripted(vec![])), Arc::new(FakeCapability::new(tools, HashMap::<String, CallResult>::new())), Arc::new(RecordingSink::default()));
    deps.jobs = Arc::new(FakeJobRunner::new(HashMap::new()));
    deps.turn_control = Arc::new(TurnControl::new(Duration::from_secs(60)).with_agent_run_limits(AgentRunLimits { max_per_turn: 1, ..AgentRunLimits::default() }));
    let ctx = turn_ctx(&pool, principal, CHAN, "thread-1").await;
    let live = deps.live_turns.register(&ctx.turn_id.0, ctx.principal, 0, 4).unwrap();
    W { pool, _g: g, deps, principal, ctx, _live: live }
}

const ALL: [&str; 2] = ["tool:kubeclaw/run_agent", "agent:general"];

async fn admit(w: &W, args: Value) -> CapabilityAdmit {
    agent::admit_for_capability(&w.deps, &w.ctx, VIA, None, &args).await.expect("admit")
}

fn go() -> Value {
    json!({"profile": "general", "task": "go"})
}

async fn run_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM agent_run").fetch_one(pool).await.unwrap()
}

/// Nothing was spent: no row, and the turn's single slot is still free.
async fn assert_nothing_spent(w: &W) {
    assert_eq!(run_count(&w.pool).await, 0, "no run row");
    assert!(w.deps.live_turns.consume_agent_slot(&w.ctx.turn_id.0, 1), "the turn's slot is untouched");
}

/// The text of a `Refused` (a refusal the core made itself); any other variant fails the test.
fn refused_text(a: &CapabilityAdmit) -> String {
    let CapabilityAdmit::Refused((_, result, _, _)) = a else {
        panic!("expected Refused")
    };
    result["content"][0]["text"].as_str().unwrap().to_string()
}

/// The text of a `Denied` (the policy engine denied an authorization and wrote the deny row); any other variant fails the test.
fn denied_text(a: &CapabilityAdmit) -> String {
    let CapabilityAdmit::Denied((_, result, _, _)) = a else {
        panic!("expected Denied")
    };
    result["content"][0]["text"].as_str().unwrap().to_string()
}

async fn audit(w: &W, resource: &str) -> Vec<(String, Option<String>)> {
    sqlx::query_as("SELECT verdict, via FROM authz_audit WHERE principal = $1 AND resource = $2 ORDER BY id")
        .bind(w.principal.0)
        .bind(resource)
        .fetch_all(&w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn both_resources_are_authorized_with_via_and_the_run_records_the_starter() {
    let w = world(&ALL).await;
    let CapabilityAdmit::Admitted(adm, _end, _) = admit(&w, go()).await else { panic!("admitted") };
    // The admitted request then lists the principal's tools, whose own rows carry no `via`: only the rows with `via` are the delegation's.
    let with_via = |rows: Vec<(String, Option<String>)>| rows.into_iter().filter(|r| r.1.is_some()).collect::<Vec<_>>();
    assert_eq!(with_via(audit(&w, "tool:kubeclaw/run_agent").await), vec![("allow".to_string(), Some(VIA.to_string()))]);
    assert_eq!(with_via(audit(&w, "agent:general").await), vec![("allow".to_string(), Some(VIA.to_string()))]);
    assert!(with_via(audit(&w, "tool:kubeclaw/read_attachment").await).is_empty(), "no attachments, no read check");
    let (by, via, mode, tool_use): (String, Option<String>, String, String) =
        sqlx::query_as("SELECT started_by, started_via, mode, parent_tool_use_id FROM agent_run WHERE id = $1").bind(adm.run_id).fetch_one(&w.pool).await.unwrap();
    assert_eq!((by.as_str(), via.as_deref(), mode.as_str(), tool_use.as_str()), ("capability", Some(VIA), "foreground", ""));
}

#[tokio::test]
async fn a_denied_delegation_refuses_with_the_model_text_and_spends_nothing() {
    let w = world(&["agent:general"]).await;
    let a = admit(&w, go()).await;
    assert_eq!(denied_text(&a), PROFILE_NOT_AVAILABLE);
    assert_eq!(audit(&w, "tool:kubeclaw/run_agent").await, vec![("deny".to_string(), Some(VIA.to_string()))]);
    assert!(audit(&w, "agent:general").await.is_empty(), "the profile is not even asked after a denied delegation");
    assert_nothing_spent(&w).await;
}

#[tokio::test]
async fn a_denied_profile_refuses_with_the_model_text_and_spends_nothing() {
    let w = world(&["tool:kubeclaw/run_agent"]).await;
    let a = admit(&w, go()).await;
    assert_eq!(denied_text(&a), PROFILE_NOT_AVAILABLE);
    assert_eq!(audit(&w, "agent:general").await, vec![("deny".to_string(), Some(VIA.to_string()))]);
    assert_nothing_spent(&w).await;
}

#[tokio::test]
async fn attachments_without_the_read_grant_are_refused_and_with_it_are_resolved() {
    let w = world(&ALL).await;
    let args = json!({"profile": "general", "task": "go", "attachments": ["att_aaaaaaaaaaaa"]});
    let a = admit(&w, args.clone()).await;
    assert_eq!(denied_text(&a), ATTACHMENT_NOT_AVAILABLE);
    assert_eq!(audit(&w, "tool:kubeclaw/read_attachment").await, vec![("deny".to_string(), Some(VIA.to_string()))]);
    assert_nothing_spent(&w).await;
    // Twin: with the grant the check passes (audited allow with via) and the refusal now comes from the unknown handle; still nothing spent.
    let w = world(&["tool:kubeclaw/run_agent", "agent:general", "tool:kubeclaw/read_attachment"]).await;
    let a = admit(&w, args).await;
    assert_eq!(refused_text(&a), ATTACHMENT_NOT_AVAILABLE);
    assert_eq!(audit(&w, "tool:kubeclaw/read_attachment").await, vec![("allow".to_string(), Some(VIA.to_string()))]);
    assert_nothing_spent(&w).await;
}

#[tokio::test]
async fn a_second_run_hits_the_per_turn_limit_and_an_ended_turn_spends_nothing() {
    let w = world(&ALL).await;
    let CapabilityAdmit::Admitted(_adm, end, _) = admit(&w, go()).await else { panic!("admitted") };
    assert_eq!(refused_text(&admit(&w, go()).await), agent::TURN_LIMIT_REACHED, "max_per_turn = 1");
    // The end signal fires when the turn is deregistered.
    let mut end = end;
    drop(w._live);
    assert!(end.changed().await.is_err());
    let again = agent::admit_for_capability(&w.deps, &w.ctx, VIA, None, &go()).await.unwrap();
    assert!(matches!(again, CapabilityAdmit::TurnEnded), "a turn that ended is not a limit refusal");
}

async fn audit_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit").fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn a_malformed_via_is_an_internal_error_and_writes_nothing() {
    let w = world(&ALL).await;
    for bad in ["echo", "capability:", "capability:Echo", "capability:a__b", "tool:echo", ""] {
        let r = agent::admit_for_capability(&w.deps, &w.ctx, bad, None, &go()).await;
        assert!(r.is_err(), "{bad:?} is refused");
        assert_eq!(audit_count(&w.pool).await, 0, "no audit rows for {bad:?}");
        assert_eq!(run_count(&w.pool).await, 0, "no run row for {bad:?}");
    }
    assert_nothing_spent(&w).await;
    // Twin: a well-formed via admits.
    let w = world(&ALL).await;
    assert!(matches!(admit(&w, go()).await, CapabilityAdmit::Admitted(..)));
}

#[tokio::test]
async fn a_turn_that_was_never_registered_returns_turn_ended_after_the_audit_rows_and_consumes_nothing() {
    let w = world(&ALL).await;
    let ctx = turn_ctx(&w.pool, w.principal, CHAN, "thread-2").await; // a turn that was never registered with `live_turns`
    let a = agent::admit_for_capability(&w.deps, &ctx, VIA, None, &go()).await.unwrap();
    assert!(matches!(a, CapabilityAdmit::TurnEnded));
    assert_eq!(audit(&w, "tool:kubeclaw/run_agent").await.len(), 1, "authorization rows are written before the liveness check");
    assert_eq!(audit(&w, "agent:general").await.len(), 1);
    assert_nothing_spent(&w).await;
}

/// Number of audit rows a tool listing writes: one per capability (`capability:<name>`) and one per other tool, never the two
/// delegation resources. (A capability is audited at capability level, so a world with a seeded capability gets a `capability:echo` row
/// even with no tools.)
async fn listing_rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE (resource LIKE 'tool:%' OR resource LIKE 'capability:%') AND resource <> 'tool:kubeclaw/run_agent'")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_request_that_is_refused_before_the_slot_lists_no_tools() {
    // Twin: an admitted request DOES list (the per-tool rows exist), so the zero counts below mean something.
    let w = world(&ALL).await;
    assert!(matches!(admit(&w, go()).await, CapabilityAdmit::Admitted(..)));
    assert!(listing_rows(&w.pool).await > 0, "an admitted request lists the principal's tools");
    // At the slot limit (max_per_turn = 1): the second request lists nothing more.
    let before = listing_rows(&w.pool).await;
    assert_eq!(refused_text(&admit(&w, go()).await), agent::TURN_LIMIT_REACHED);
    assert_eq!(listing_rows(&w.pool).await, before, "a request at the slot limit performs no listing");
    // An unknown profile (authorized by name, then not found).
    let w = world(&["tool:kubeclaw/run_agent", "agent:nope"]).await;
    let a = admit(&w, json!({"profile": "nope", "task": "go"})).await;
    assert_eq!(refused_text(&a), PROFILE_NOT_AVAILABLE);
    assert_eq!(listing_rows(&w.pool).await, 0, "an unknown profile performs no listing");
    // A denied profile and a denied delegation.
    let w = world(&["tool:kubeclaw/run_agent"]).await;
    assert_eq!(denied_text(&admit(&w, go()).await), PROFILE_NOT_AVAILABLE);
    assert_eq!(listing_rows(&w.pool).await, 0, "a denied profile performs no listing");
    let w = world(&["agent:general"]).await;
    assert_eq!(denied_text(&admit(&w, go()).await), PROFILE_NOT_AVAILABLE);
    assert_eq!(listing_rows(&w.pool).await, 0, "a denied delegation performs no listing");
}

async fn stored_tools(w: &W, run_id: uuid::Uuid) -> Vec<String> {
    let v: Value = sqlx::query_scalar("SELECT effective_tools FROM agent_run WHERE id = $1").bind(run_id).fetch_one(&w.pool).await.unwrap();
    let mut names: Vec<String> = serde_json::from_value(v).unwrap();
    names.sort();
    names
}

#[tokio::test]
async fn ceiling_narrows_effective_tools_stored_on_the_row() {
    let grants = ["tool:kubeclaw/run_agent", "agent:general", "capability:echo"];
    let tools = || vec![common::tool("only"), common::tool("other")];
    let ceiling = vec!["echo__only".to_string()];
    let w = world_with_tools(&grants, tools()).await;
    let a = agent::admit_for_capability(&w.deps, &w.ctx, VIA, Some(&ceiling), &go()).await.unwrap();
    let CapabilityAdmit::Admitted(adm, _end, _) = a else { panic!("admitted") };
    assert_eq!(stored_tools(&w, adm.run_id).await, vec!["echo__only"], "the intersection is stored");
    // Twin: no ceiling stores today's list.
    let w = world_with_tools(&grants, tools()).await;
    let CapabilityAdmit::Admitted(adm, _end, _) = admit(&w, go()).await else { panic!("admitted") };
    assert_eq!(stored_tools(&w, adm.run_id).await, vec!["echo__only", "echo__other"]);
}

#[tokio::test]
async fn foreground_capability_start_ignores_the_opt_in() {
    // The foreground origin has no opt-in input: even with a manifest entry `approvals: true` the stored flag is false.
    let w = world(&ALL).await;
    sqlx::query("UPDATE capability_manifest SET uses = $1 WHERE name = 'echo'")
        .bind(json!({"agents": [{"profile": "general", "approvals": true}]}))
        .execute(&w.pool)
        .await
        .unwrap();
    let CapabilityAdmit::Admitted(adm, _end, _) = admit(&w, go()).await else { panic!("admitted") };
    let reachable: bool = sqlx::query_scalar("SELECT approval_reachable FROM agent_run WHERE id = $1").bind(adm.run_id).fetch_one(&w.pool).await.unwrap();
    assert!(!reachable);
}
