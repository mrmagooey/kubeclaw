//! Subagents, task 4 (docs/specs/2026-11-21-v2-subagents.md 4.1): `kubeclaw/run_agent` and `kubeclaw/start_agent` are offered under the
//! tool grant plus a usable profile, and their calls are admitted (arguments, profile authorization, per-turn cap, quota, run row).
//! The run loop itself is exercised in `agent_foreground.rs`; here an admitted `run_agent` call reaches it and gets a framed report
//! (`ran`), while an admitted `start_agent` call starts a background task and a `pending` run (Task 6).
//!
//! Every refusal test has an accepted twin that differs only in the property under test.

mod common;

use common::{done, grant_both, grant_role, insert_channel, insert_tool, insert_user, rich_deps, seed_capability, tool, tool_call, NoopSink};
use kubeclaw_coordinator::capability::health::CapabilityHealth;
use kubeclaw_coordinator::egress::EgressGate;
use kubeclaw_coordinator::jobs::FakeJobRunner;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::turn::agent::{self, effective_tools, EffectiveRules, PROFILE_NOT_AVAILABLE, TURN_LIMIT_REACHED};
use kubeclaw_coordinator::turn::control::{AgentRunLimits, TurnControl};
use kubeclaw_coordinator::turn::tools::{visible_tool_list, BuiltinTool, CallMeta, ToolSource, VisibleTool};
use kubeclaw_coordinator::turn::{run_turn, TurnContext, TurnDeps, TurnKind};
use kubeclaw_coordinator::FakeCapability;
use kubeclaw_store::agent_profile::{self, AgentMode, AgentProfile};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const RUN: &str = "kubeclaw/run_agent";
const START: &str = "kubeclaw/start_agent";
const TOOL_RUN: &str = "tool:kubeclaw/run_agent";
const TOOL_START: &str = "tool:kubeclaw/start_agent";
const CHAN: &str = "chan-a";

struct W {
    pool: PgPool,
    _guard: kubeclaw_test_support::Guard,
    deps: TurnDeps,
    llm: Arc<FakeLlm>,
    jobs: Arc<FakeJobRunner>,
    principal: PrincipalId,
}

struct Ping;
#[async_trait::async_trait]
impl BuiltinTool for Ping {
    fn name(&self) -> &'static str {
        "kubeclaw/ping"
    }
    fn description(&self) -> &'static str {
        "ping"
    }
    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }
    async fn call(&self, _ctx: &TurnContext, _arguments: Value, _meta: CallMeta) -> anyhow::Result<Value> {
        Ok(json!({"pong": true}))
    }
}

async fn world(script: Vec<Vec<StreamEvent>>) -> W {
    world_with(script, vec![], vec![]).await
}

async fn world_with(script: Vec<Vec<StreamEvent>>, capability_tools: Vec<kubeclaw_coordinator::McpTool>, builtins: Vec<Arc<dyn BuiltinTool>>) -> W {
    let (pool, guard) = kubeclaw_test_support::fresh_db().await;
    let principal = insert_user(&pool, "ann").await;
    insert_channel(&pool, CHAN).await;
    let llm = Arc::new(FakeLlm::scripted(script));
    let jobs = Arc::new(FakeJobRunner::new(HashMap::new()));
    let fake = Arc::new(FakeCapability::new(capability_tools, HashMap::new()));
    let mut deps = rich_deps(pool.clone(), llm.clone(), fake, Arc::new(NoopSink));
    deps.jobs = jobs.clone();
    deps.builtins = builtins;
    W { pool, _guard: guard, deps, llm, jobs, principal }
}

async fn ctx(w: &W) -> TurnContext {
    common::turn_ctx(&w.pool, w.principal, CHAN, "thread-1").await
}

async fn grant(w: &W, resource: &str) {
    grant_both(&w.pool, &w.principal, CHAN, resource).await;
}

/// The standard grants of a principal that may run the `general` profile in both modes.
async fn grant_agents(w: &W) {
    grant(w, TOOL_RUN).await;
    grant(w, TOOL_START).await;
    grant(w, "agent:general").await;
}

fn profile(name: &str, tools: &[&str], modes: AgentMode) -> AgentProfile {
    AgentProfile {
        name: name.to_string(),
        description: format!("the {name} profile"),
        system_prompt: "Be brief.".to_string(),
        model: None,
        tools: tools.iter().map(|t| t.to_string()).collect(),
        max_iterations: 10,
        max_output_tokens: None,
        timeout_seconds: 300,
        default_deadline_seconds: 3600,
        thinking_budget_tokens: None,
        modes,
        updated_at: chrono::Utc::now(),
    }
}

async fn put_profile(w: &W, p: &AgentProfile) {
    agent_profile::put(&w.pool, p).await.expect("put profile");
}

async fn visible(w: &W, ctx: &TurnContext) -> Vec<VisibleTool> {
    visible_tool_list(
        &w.pool,
        w.deps.policy.as_ref(),
        ctx,
        &w.deps.builtins,
        w.deps.capabilities.as_ref(),
        w.deps.keyring.as_ref(),
        Duration::from_secs(60),
        &CapabilityHealth::disabled(),
    )
    .await
    .expect("visible tools")
}

fn agent_names(v: &[VisibleTool]) -> Vec<String> {
    v.iter().filter(|t| matches!(t.source, ToolSource::Agent { .. })).map(|t| t.name.clone()).collect()
}

fn by_name<'a>(v: &'a [VisibleTool], name: &str) -> &'a VisibleTool {
    v.iter().find(|t| t.name == name).unwrap_or_else(|| panic!("{name} not offered: {:?}", v.iter().map(|t| &t.name).collect::<Vec<_>>()))
}

async fn turn(w: &W, ctx: TurnContext) {
    tokio::time::timeout(Duration::from_secs(20), run_turn(&w.deps, ctx, Some("hi".to_string()), Vec::new()))
        .await
        .expect("run_turn must not hang")
        .expect("run_turn");
}

/// Whether a result is the framed report of a run that was admitted and ran (the scripted run replies with text only).
fn ran(result: &str) -> bool {
    result.starts_with("[subagent run ")
}

/// The text of the tool_result answering `id` in the model's LAST request.
fn result_of(w: &W, id: &str) -> String {
    common::result_text(w.llm.requests().last().expect("an LLM request"), id)
}

/// A single model reply holding several tool calls.
fn calls(list: &[(&str, &str, Value)]) -> Vec<StreamEvent> {
    let mut ev: Vec<StreamEvent> = list
        .iter()
        .map(|(id, name, args)| StreamEvent::ToolCall { id: id.to_string(), name: name.to_string(), arguments: args.clone() })
        .collect();
    ev.push(StreamEvent::End { stop_reason: "tool_use".into() });
    ev
}

async fn run_rows(pool: &PgPool) -> Vec<(String, String, String, Value)> {
    sqlx::query_as("SELECT profile, mode, status, effective_tools FROM agent_run ORDER BY created_at, id")
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn run_agent_is_offered_only_with_tool_and_profile_grants() {
    let w = world(vec![]).await;
    let c = ctx(&w).await;
    assert!(agent_names(&visible(&w, &c).await).is_empty(), "no grants: nothing offered");

    grant(&w, TOOL_RUN).await;
    assert!(agent_names(&visible(&w, &c).await).is_empty(), "the tool grant alone is not enough: no profile is usable");

    grant(&w, "agent:general").await;
    let v = visible(&w, &c).await;
    assert_eq!(agent_names(&v), [RUN], "tool grant plus profile grant: run_agent only (start_agent has no tool grant)");
    assert!(by_name(&v, RUN).description.contains("general: "), "the description lists the permitted profile");
    assert!(matches!(by_name(&v, RUN).source, ToolSource::Agent { .. }));

    grant(&w, TOOL_START).await;
    assert_eq!(agent_names(&visible(&w, &c).await), [RUN, START], "the twin: start_agent follows its own tool grant");

    // The profile grant without the tool grant, for another principal on the same channel.
    let bob = insert_user(&w.pool, "bob").await;
    grant_both(&w.pool, &bob, CHAN, "agent:general").await;
    let bob_ctx = common::turn_ctx(&w.pool, bob, CHAN, "thread-bob").await;
    assert!(agent_names(&visible(&w, &bob_ctx).await).is_empty(), "a profile grant alone is not enough");

    // Inside a run nothing is offered, whatever the grants say (twin: the same principal's ordinary turn above).
    let mut inner = ctx(&w).await;
    inner.kind = TurnKind::AgentRun { run: Uuid::new_v4(), user_present: false, depth: 0, nest: false, scope_task: None, budget_root: None };
    assert!(agent_names(&visible(&w, &inner).await).is_empty(), "an AgentRun context is never offered the agent tools");
    let run = Uuid::new_v4();
    inner.kind = TurnKind::AgentRun { run, user_present: false, depth: 0, nest: false, scope_task: None, budget_root: None };
    assert_eq!((inner.agent_run(), inner.kind.as_str()), (Some(run), "agent_run"));
    assert_eq!(c.agent_run(), None, "an ordinary turn has no run");
}

#[tokio::test]
async fn unknown_and_unpermitted_profiles_are_the_same_refusal() {
    let w = world(vec![
        tool_call("c1", RUN, json!({"profile": "ghost", "task": "t"})),
        tool_call("c2", RUN, json!({"profile": "secret", "task": "t"})),
        tool_call("c3", RUN, json!({"profile": "general", "task": "t"})),
        done(), // the admitted run's reply
        done(),
    ])
    .await;
    grant(&w, TOOL_RUN).await;
    grant(&w, "agent:general").await;
    put_profile(&w, &profile("secret", &["*"], AgentMode::Both)).await;
    turn(&w, ctx(&w).await).await;

    assert_eq!(result_of(&w, "c1"), PROFILE_NOT_AVAILABLE, "an unknown profile");
    assert_eq!(result_of(&w, "c2"), PROFILE_NOT_AVAILABLE, "a profile the principal may not use: the identical text");
    assert!(ran(&result_of(&w, "c3")), "twin: the permitted profile is admitted and runs");

    let audit: Vec<(String, String)> = sqlx::query_as(
        "SELECT resource, verdict FROM authz_audit WHERE resource LIKE 'agent:%' AND principal = $1 ORDER BY id",
    )
    .bind(w.principal.0)
    .fetch_all(&w.pool)
    .await
    .unwrap();
    for (res, verdict) in [("agent:ghost", "deny"), ("agent:secret", "deny"), ("agent:general", "allow")] {
        assert!(audit.iter().any(|(r, v)| r == res && v == verdict), "{res} {verdict} audited: {audit:?}");
    }
    let rows = run_rows(&w.pool).await;
    assert_eq!(rows.len(), 1, "only the admitted call has a run row: {rows:?}");
    assert_eq!(rows[0].2, "completed", "the run closes its row, so none stays running");
}

#[tokio::test]
async fn a_malformed_profile_row_is_skipped_and_refused_while_the_others_still_work() {
    let w = world(vec![
        tool_call("c1", RUN, json!({"profile": "broken", "task": "t"})),
        tool_call("c2", RUN, json!({"profile": "general", "task": "t"})),
        done(), // the admitted run's reply
        done(),
    ])
    .await;
    grant(&w, TOOL_RUN).await;
    grant(&w, "agent:general").await;
    grant(&w, "agent:broken").await;
    put_profile(&w, &profile("broken", &["*"], AgentMode::Both)).await;
    // Only direct SQL can do this: the CHECK wants a JSON array, the admin route wants strings.
    sqlx::query("UPDATE agent_profile SET tools = '[1]'::jsonb WHERE name = 'broken'").execute(&w.pool).await.unwrap();

    let c = ctx(&w).await;
    let v = visible(&w, &c).await;
    assert_eq!(agent_names(&v), [RUN], "the turn still offers run_agent");
    let desc = &by_name(&v, RUN).description;
    assert!(desc.contains("general: ") && !desc.contains("broken: "), "only the readable profile is listed: {desc}");

    turn(&w, c).await;
    assert_eq!(result_of(&w, "c1"), PROFILE_NOT_AVAILABLE, "the malformed profile is refused as not available");
    assert!(ran(&result_of(&w, "c2")), "twin: the other profile is admitted and runs");
}

#[tokio::test]
async fn ceiling_narrows_offered_profiles() {
    let w = world(vec![
        tool_call("c1", RUN, json!({"profile": "other", "task": "t"})),
        tool_call("c2", RUN, json!({"profile": "general", "task": "t"})),
        done(), // the admitted run's reply
        done(),
    ])
    .await;
    grant(&w, TOOL_RUN).await;
    put_profile(&w, &profile("other", &["*"], AgentMode::Both)).await;
    // The principal holds both profiles; the channel ceiling permits only `general`.
    grant_role(&w.pool, "user", &w.principal.0.to_string(), "invoke", "agent:general").await;
    grant_role(&w.pool, "user", &w.principal.0.to_string(), "invoke", "agent:other").await;
    grant_role(&w.pool, "channel_instance", CHAN, "invoke", "agent:general").await;
    let c = ctx(&w).await;
    let description = by_name(&visible(&w, &c).await, RUN).description.clone();
    assert!(description.contains("general: ") && !description.contains("other: "), "{description}");

    // A model that names the profile anyway is refused the same way (twin: `general` is admitted).
    turn(&w, c).await;
    assert_eq!(result_of(&w, "c1"), PROFILE_NOT_AVAILABLE);
    assert!(ran(&result_of(&w, "c2")));

    // The twin of the offering: widen the ceiling and `other` appears.
    grant_role(&w.pool, "channel_instance", CHAN, "invoke", "agent:other").await;
    let description = by_name(&visible(&w, &ctx(&w).await).await, RUN).description.clone();
    assert!(description.contains("general: ") && description.contains("other: "), "{description}");
}

#[tokio::test]
async fn run_agent_is_parallel_eligible_start_agent_is_not() {
    let w = world(vec![]).await;
    grant_agents(&w).await;
    let v = visible(&w, &ctx(&w).await).await;
    assert!(by_name(&v, RUN).parallel_eligible(&EgressGate::Unbound), "a run is self-contained: eligible");
    assert!(!by_name(&v, START).parallel_eligible(&EgressGate::Unbound), "task starts are serial: a barrier");
}

#[tokio::test]
async fn run_tools_never_widen_beyond_parent() {
    let w = world(vec![
        tool_call("c1", RUN, json!({"profile": "wide", "task": "t"})),
        done(), // run 1
        done(), // turn 1's end
        tool_call("c2", RUN, json!({"profile": "wide", "task": "t"})),
        done(), // run 2
        done(), // turn 2's end
    ])
    .await;
    insert_tool(&w.pool, "fetch").await;
    insert_tool(&w.pool, "hidden").await;
    grant(&w, "tool:fetch").await;
    grant(&w, TOOL_RUN).await;
    grant(&w, "agent:wide").await;
    // The profile names `hidden` (and `*`), but the principal may not call `hidden`.
    put_profile(&w, &profile("wide", &["*", "hidden"], AgentMode::Both)).await;
    turn(&w, ctx(&w).await).await;
    let rows = run_rows(&w.pool).await;
    assert_eq!(rows[0].3, json!(["fetch"]), "the run gets only what the parent could call: {rows:?}");

    // Twin: once the principal holds `hidden`, the same profile includes it.
    grant(&w, "tool:hidden").await;
    turn(&w, common::turn_ctx(&w.pool, w.principal, CHAN, "thread-2").await).await;
    let rows = run_rows(&w.pool).await;
    let mut names: Vec<String> = serde_json::from_value(rows[1].3.clone()).unwrap();
    names.sort();
    assert_eq!(names, ["fetch", "hidden"], "{rows:?}");
}

#[tokio::test]
async fn effective_tools_drop_builtins_gated_background_and_egress_gated() {
    let w = world_with(vec![], vec![tool("search"), tool("approve_me")], vec![Arc::new(Ping)]).await;
    let img = |n: &str| format!("registry.example/{n}@sha256:{}", "0".repeat(64));
    for name in ["plain", "gated", "bound_gated", "bound_ok", "mismatch", "needs_profile"] {
        insert_tool(&w.pool, name).await;
    }
    sqlx::query("UPDATE tool_manifest SET requires_approval = true WHERE name = 'gated'").execute(&w.pool).await.unwrap();
    // Declares network: profile: unbound `needs_profile` is refused on every call, bound `bound_ok` is normal.
    sqlx::query("UPDATE tool_manifest SET network = 'profile' WHERE name IN ('needs_profile', 'bound_ok')").execute(&w.pool).await.unwrap();
    common::insert_background_tool(&w.pool, "bg", 60, json!([])).await;
    seed_capability(&w.pool, "rag", "http://rag.test/mcp", &[]).await;
    sqlx::query("UPDATE capability_manifest SET approval_tools = '[\"approve_me\"]'::jsonb WHERE name = 'rag'").execute(&w.pool).await.unwrap();
    w.jobs.set_egress_profiles(Arc::new(
        kubeclaw_coordinator::egress::EgressProfiles::parse(
            &json!({"profiles": [
                {"name": "strict", "requires_approval": true, "tools": [{"name": "bound_gated", "image": img("bound_gated")}]},
                {"name": "lax", "requires_approval": false, "tools": [{"name": "bound_ok", "image": img("bound_ok")}]},
                {"name": "moved", "tools": [{"name": "mismatch", "image": "registry.example/other@sha256:11"}]},
            ]})
            .to_string(),
        )
        .unwrap(),
    ));
    for resource in ["tool:plain", "tool:gated", "tool:bound_gated", "tool:bound_ok", "tool:mismatch", "tool:needs_profile", "tool:bg", "tool:kubeclaw/ping", "capability:rag"] {
        grant(&w, resource).await;
    }
    grant_agents(&w).await;
    let v = visible(&w, &ctx(&w).await).await;
    for expected in ["plain", "gated", "bg", "needs_profile", "kubeclaw/ping", RUN, START, "rag__search", "rag__approve_me"] {
        by_name(&v, expected); // the parent sees every one of them: the filter below is the only thing that removes them
    }

    let all = profile("all", &["*"], AgentMode::Both);
    let mut got = effective_tools(&v, w.jobs.as_ref(), &all, EffectiveRules { approval_reachable: false, ..EffectiveRules::default() });
    got.sort();
    assert_eq!(
        got,
        ["bound_ok", "plain", "rag__search"],
        "kept: a plain tool, a tool bound to a lax egress profile, an ungated capability tool. Dropped: the built-in, both agent tools, the \
         approval-flagged registry tool, the background tool, the strict-profile tool, the image-mismatch tool, the tool declaring \
         network: profile with no binding and the capability tool in approval_tools"
    );

    // Item forms: exact name, and `<cap>__*` for capability tools only.
    assert_eq!(effective_tools(&v, w.jobs.as_ref(), &profile("one", &["plain"], AgentMode::Both), EffectiveRules { approval_reachable: false, ..EffectiveRules::default() }), ["plain"]);
    assert_eq!(effective_tools(&v, w.jobs.as_ref(), &profile("cap", &["rag__*"], AgentMode::Both), EffectiveRules { approval_reachable: false, ..EffectiveRules::default() }), ["rag__search"]);
    assert!(effective_tools(&v, w.jobs.as_ref(), &profile("none", &[], AgentMode::Both), EffectiveRules { approval_reachable: false, ..EffectiveRules::default() }).is_empty());
    // A named exclusion is still an exclusion: naming a gated tool does not bring it back.
    assert!(effective_tools(&v, w.jobs.as_ref(), &profile("named", &["gated", "bg", "kubeclaw/ping", RUN, "mismatch"], AgentMode::Both), EffectiveRules { approval_reachable: false, ..EffectiveRules::default() }).is_empty());

    // P2: where an approval is reachable (a foreground run under a user) the approval-gated tools stay: the flagged registry tool, the
    // capability tool in approval_tools and the strict-profile tool. Everything else is dropped as before: the built-in, both agent tools,
    // the background tool, the image-mismatch tool and the unbound declaring tool.
    let mut got = effective_tools(&v, w.jobs.as_ref(), &all, EffectiveRules { approval_reachable: true, ..EffectiveRules::default() });
    got.sort();
    assert_eq!(got, ["bound_gated", "bound_ok", "gated", "plain", "rag__approve_me", "rag__search"]);
    assert_eq!(
        effective_tools(&v, w.jobs.as_ref(), &profile("named", &["gated", "bg", "kubeclaw/ping", RUN, "mismatch", "needs_profile"], AgentMode::Both), EffectiveRules { approval_reachable: true, ..EffectiveRules::default() }),
        ["gated"],
        "a named built-in, agent, background, mismatched or unbound declaring tool is still excluded"
    );
}

#[tokio::test]
async fn ninth_run_in_a_turn_is_refused() {
    let general = |n: usize| (format!("c{n}"), RUN, json!({"profile": "general", "task": "t"}));
    // c1..c7 and c9 are run_agent, c8 is start_agent: both tools draw on the same per-turn cap of 8.
    let mut list: Vec<(String, &str, Value)> = (1..=9).map(general).collect();
    list[7].1 = START;
    let borrowed: Vec<(&str, &str, Value)> = list.iter().map(|(i, n, a)| (i.as_str(), *n, a.clone())).collect();
    // The parent's reply, seven runs' replies (text only, so which run takes which does not matter), the parent's end.
    let mut script = vec![calls(&borrowed)];
    script.extend((0..7).map(|_| done()));
    script.push(done());
    let w = world(script).await;
    grant_agents(&w).await;
    turn(&w, ctx(&w).await).await;

    for n in 1..=7 {
        assert!(ran(&result_of(&w, &format!("c{n}"))), "call {n} is within the cap of 8 and ran");
    }
    assert!(result_of(&w, "c8").contains(" started: subagent general: t"), "call 8 is within the cap too: start_agent started a task: {}", result_of(&w, "c8"));
    assert_eq!(result_of(&w, "c9"), TURN_LIMIT_REACHED, "the ninth is refused");
    let rows = run_rows(&w.pool).await;
    assert_eq!(rows.len(), 8, "seven foreground rows and start_agent's pending row (inserted at dispatch, not at admission): {rows:?}");
    assert_eq!(rows.iter().filter(|r| r.1 == "background" && r.2 == "pending").count(), 1, "{rows:?}");
}

#[tokio::test]
async fn agent_run_quota_exhausted_refuses() {
    let w = world(vec![
        tool_call("c1", RUN, json!({"profile": "general", "task": "t"})),
        done(), // the first run's reply
        tool_call("c2", RUN, json!({"profile": "general", "task": "t"})),
        done(),
    ])
    .await;
    grant_agents(&w).await;
    // One token, no refill: the first call is admitted, the second finds the bucket empty.
    sqlx::query(
        "INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) \
         VALUES ($1, NULL, 'agent_run', 1, 1, 0, now())",
    )
    .bind(w.principal.0)
    .execute(&w.pool)
    .await
    .unwrap();
    turn(&w, ctx(&w).await).await;
    assert!(ran(&result_of(&w, "c1")), "twin: the first run spends the token");
    assert!(result_of(&w, "c2").starts_with("quota exceeded for agent_run; retry after"), "{}", result_of(&w, "c2"));
    assert_eq!(run_rows(&w.pool).await.len(), 1, "a refused call has no run row");
}

#[tokio::test]
async fn profile_mode_foreground_only_hides_start_agent() {
    let w = world(vec![
        tool_call("c1", START, json!({"profile": "fg_only", "task": "t"})),
        tool_call("c2", RUN, json!({"profile": "bg_only", "task": "t"})),
        tool_call("c3", RUN, json!({"profile": "fg_only", "task": "t"})),
        done(), // the run's reply
        tool_call("c4", START, json!({"profile": "bg_only", "task": "t"})),
        done(),
    ])
    .await;
    put_profile(&w, &profile("fg_only", &["*"], AgentMode::Foreground)).await;
    put_profile(&w, &profile("bg_only", &["*"], AgentMode::Background)).await;
    grant(&w, TOOL_RUN).await;
    grant(&w, TOOL_START).await;
    grant(&w, "agent:fg_only").await;
    let c = ctx(&w).await;
    assert_eq!(agent_names(&visible(&w, &c).await), [RUN], "only a foreground profile is usable: start_agent is hidden");

    grant(&w, "agent:bg_only").await;
    let v = visible(&w, &c).await;
    assert_eq!(agent_names(&v), [RUN, START], "twin: a background profile brings start_agent");
    let (run_d, start_d) = (&by_name(&v, RUN).description, &by_name(&v, START).description);
    assert!(run_d.contains("fg_only: ") && !run_d.contains("bg_only: "), "{run_d}");
    assert!(start_d.contains("bg_only: ") && !start_d.contains("fg_only: "), "{start_d}");

    // A model that forges the other mode is refused with the same text; the matching modes are admitted.
    turn(&w, c).await;
    assert_eq!(result_of(&w, "c1"), PROFILE_NOT_AVAILABLE, "start_agent with a foreground-only profile");
    assert_eq!(result_of(&w, "c2"), PROFILE_NOT_AVAILABLE, "run_agent with a background-only profile");
    assert!(ran(&result_of(&w, "c3")));
    assert!(result_of(&w, "c4").contains(" started: subagent bg_only: t"), "{}", result_of(&w, "c4"));
    let rows = run_rows(&w.pool).await;
    assert_eq!(rows.len(), 2, "the foreground run and the background start's pending row: {rows:?}");
    assert_eq!((rows[0].0.as_str(), rows[0].1.as_str()), ("fg_only", "foreground"));
    assert_eq!((rows[1].0.as_str(), rows[1].1.as_str(), rows[1].2.as_str()), ("bg_only", "background", "pending"));
}

#[tokio::test]
async fn disallowed_profile_model_is_refused_like_an_unknown_profile() {
    let w = world(vec![
        tool_call("c1", RUN, json!({"profile": "pricey", "task": "t"})),
        tool_call("c2", RUN, json!({"profile": "cheap", "task": "t"})),
        done(), // the run's reply
        done(),
    ])
    .await;
    grant(&w, TOOL_RUN).await;
    grant(&w, "agent:pricey").await;
    grant(&w, "agent:cheap").await;
    let mut pricey = profile("pricey", &["*"], AgentMode::Both);
    pricey.model = Some("big-model".to_string());
    let mut cheap = profile("cheap", &["*"], AgentMode::Both);
    cheap.model = Some("test-model".to_string()); // the coordinator model of `test_deps`
    put_profile(&w, &pricey).await;
    put_profile(&w, &cheap).await;
    turn(&w, ctx(&w).await).await;
    assert_eq!(result_of(&w, "c1"), PROFILE_NOT_AVAILABLE, "a model that is neither the coordinator's nor allowed");
    assert!(ran(&result_of(&w, "c2")), "twin: the coordinator model");

    // And listed in the gateway's allowed models, the first is admitted too.
    let mut w2 = world(vec![tool_call("c1", RUN, json!({"profile": "pricey", "task": "t"})), done(), done()]).await;
    w2.deps.turn_control = Arc::new(TurnControl::default().with_agent_run_limits(AgentRunLimits {
        allowed_models: vec!["big-model".to_string()],
        ..AgentRunLimits::default()
    }));
    grant(&w2, TOOL_RUN).await;
    grant(&w2, "agent:pricey").await;
    put_profile(&w2, &pricey).await;
    turn(&w2, ctx(&w2).await).await;
    assert!(ran(&result_of(&w2, "c1")));
    assert_eq!(w2.llm.requests()[1].model, "big-model", "the run uses the profile's model");
}

#[tokio::test]
async fn a_profile_whose_model_admit_would_refuse_is_not_offered() {
    use kubeclaw_coordinator::turn::tools::visible_tool_list_with_agent_models;
    let w = world(vec![]).await;
    grant(&w, TOOL_RUN).await;
    grant(&w, "agent:pricey").await;
    grant(&w, "agent:cheap").await;
    let mut pricey = profile("pricey", &["*"], AgentMode::Both);
    pricey.model = Some("big-model".to_string());
    let mut cheap = profile("cheap", &["*"], AgentMode::Both);
    cheap.model = Some("test-model".to_string());
    put_profile(&w, &pricey).await;
    put_profile(&w, &cheap).await;
    let c = ctx(&w).await;
    let list = |allowed: Vec<String>| {
        let (w, c) = (&w, &c);
        async move {
            visible_tool_list_with_agent_models(
                &w.pool,
                w.deps.policy.as_ref(),
                c,
                &w.deps.builtins,
                w.deps.capabilities.as_ref(),
                w.deps.keyring.as_ref(),
                Duration::from_secs(60),
                &CapabilityHealth::disabled(),
                Some(("test-model", allowed.as_slice())),
                None,
            )
            .await
            .unwrap()
            .tools
        }
    };
    let description = by_name(&list(vec![]).await, RUN).description.clone();
    assert!(description.contains("cheap: ") && !description.contains("pricey: "), "a stale model is not offered: {description}");
    let description = by_name(&list(vec!["big-model".to_string()]).await, RUN).description.clone();
    assert!(description.contains("cheap: ") && description.contains("pricey: "), "twin: allowed by the gateway, offered: {description}");
}

#[tokio::test]
async fn admit_validates_arguments_clamps_deadlines_and_inserts_only_foreground_rows() {
    let mut w = world(vec![]).await;
    w.deps.turn_control = Arc::new(TurnControl::default().with_agent_run_limits(AgentRunLimits {
        max_deadline_seconds: 600,
        ..AgentRunLimits::default()
    }));
    grant_agents(&w).await;
    let c = ctx(&w).await;
    let _live = w.deps.live_turns.register(&c.turn_id.0, c.principal, 0, 4).unwrap();
    let v = visible(&w, &c).await;
    let admit = |tool: &'static str, args: Value| {
        let (deps, c, v) = (&w.deps, &c, &v);
        async move { agent::admit(deps, c, v, by_name(v, tool), "toolu_x", &args).await.unwrap() }
    };

    let bg = |extra: Value| {
        let mut a = json!({"profile": "general", "task": "t"});
        a.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        a
    };
    assert_eq!(admit(START, bg(json!({"deadline_seconds": 3000}))).await.unwrap().deadline, Some(600), "clamped to the knob");
    assert_eq!(admit(START, bg(json!({"deadline_seconds": 60}))).await.unwrap().deadline, Some(60), "twin: under the knob, kept");
    assert_eq!(admit(START, bg(json!({}))).await.unwrap().deadline, Some(600), "the profile default (3600), clamped");
    assert!(admit(START, bg(json!({"deadline_seconds": 29}))).await.is_err(), "below 30");
    assert!(admit(START, bg(json!({"deadline_seconds": 86401}))).await.is_err(), "above 86400");
    assert_eq!(run_rows(&w.pool).await.len(), 0, "a background admission inserts no row: Task 6 inserts it with its task");

    let fg = admit(RUN, json!({"profile": "general", "task": "do it"})).await.unwrap();
    assert_eq!((fg.deadline, fg.task.as_str(), fg.profile.name.as_str()), (None, "do it", "general"));
    let rows = run_rows(&w.pool).await;
    assert_eq!(rows.len(), 1, "a foreground admission inserts its running row");
    assert_eq!(rows[0].2, "running");
    let id: Uuid = sqlx::query_scalar("SELECT id FROM agent_run").fetch_one(&w.pool).await.unwrap();
    assert_eq!(id, fg.run_id);

    for bad in [
        json!({"profile": "general", "task": ""}),
        json!({"profile": "general", "task": "x".repeat(16_001)}),
        json!({"profile": 1, "task": "t"}),
        json!({"profile": "general", "task": "t", "deadline_seconds": 60}),
    ] {
        let r = admit(RUN, bad.clone()).await;
        assert!(r.is_err(), "{bad}");
    }
    assert_eq!(run_rows(&w.pool).await.len(), 1, "refused arguments insert nothing");
}

#[tokio::test]
async fn a_guard_refused_foreground_call_leaves_no_running_row() {
    // An `on_tool_call` guard that denies every call. Twin: the other tests of this file, where no guard exists and the call is admitted.
    let fake = Arc::new(FakeCapability::new(vec![], HashMap::new()).with_endpoint_answer(
        "http://guard.test/mcp",
        "kubeclaw.on_tool_call",
        kubeclaw_coordinator::CallResult { content: json!([]), is_error: false, structured_content: None },
        Some(json!({"kubeclaw/verdict": "deny"})),
    ));
    let mut w = world(vec![tool_call("c1", RUN, json!({"profile": "general", "task": "t"})), done()]).await;
    w.deps.capabilities = fake;
    grant_agents(&w).await;
    seed_capability(&w.pool, "guard", "http://guard.test/mcp", &["kubeclaw.on_tool_call"]).await;
    grant(&w, "capability:guard").await;
    turn(&w, ctx(&w).await).await;
    assert_eq!(result_of(&w, "c1"), "tool call refused by guard", "the guard refused the call before dispatch");
    let rows = run_rows(&w.pool).await;
    assert!(rows.iter().all(|r| r.2 != "running"), "no row stays running after a refusal: {rows:?}");
}

#[tokio::test]
async fn inner_calls_carry_the_run_in_the_audit_and_cannot_be_approved() {
    let w = world(vec![
        calls(&[("c1", "gated", json!({})), ("c2", "plain", json!({}))]),
        done(),
        calls(&[("c3", "plain", json!({}))]),
        done(),
    ])
    .await;
    insert_tool(&w.pool, "plain").await;
    insert_tool(&w.pool, "gated").await;
    sqlx::query("UPDATE tool_manifest SET requires_approval = true WHERE name = 'gated'").execute(&w.pool).await.unwrap();
    grant(&w, "tool:plain").await;
    grant(&w, "tool:gated").await;
    grant_agents(&w).await;

    let run = Uuid::new_v4();
    let mut inner = ctx(&w).await;
    inner.kind = TurnKind::AgentRun { run, user_present: false, depth: 0, nest: false, scope_task: None, budget_root: None };
    turn(&w, inner).await;
    assert_eq!(result_of(&w, "c1"), "This tool requires approval but no user is present to approve it.", "a run can never prompt a user");
    assert!(w.jobs.received().len() == 1, "positive control: the ungated tool ran, the gated one did not");
    assert!(
        !w.llm.requests()[0].tools.iter().any(|t| t.name.starts_with("kubeclaw/") && t.name.ends_with("_agent")),
        "the model of a run is not offered the agent tools"
    );

    // Twin: the same principal's ordinary turn offers them, and its audit rows carry no run.
    let boundary: i64 = sqlx::query_scalar("SELECT COALESCE(max(id), 0) FROM authz_audit").fetch_one(&w.pool).await.unwrap();
    turn(&w, ctx(&w).await).await;
    assert!(w.llm.requests().last().unwrap().tools.iter().any(|t| t.name == RUN), "an ordinary turn is offered run_agent");
    let before: Vec<(String, Option<Uuid>)> =
        sqlx::query_as("SELECT resource, agent_run_id FROM authz_audit WHERE resource LIKE 'tool:%' AND id <= $1")
            .bind(boundary)
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert!(before.iter().any(|(r, _)| r == "tool:plain"), "the run's re-authorization of `plain` is audited: {before:?}");
    assert!(before.iter().all(|(_, a)| *a == Some(run)), "every authorization of the run's calls carries its id: {before:?}");
    let after: Vec<Option<Uuid>> = sqlx::query_scalar("SELECT agent_run_id FROM authz_audit WHERE resource LIKE 'tool:%' AND id > $1")
        .bind(boundary)
        .fetch_all(&w.pool)
        .await
        .unwrap();
    assert!(!after.is_empty() && after.iter().all(Option::is_none), "an ordinary turn's rows carry no run: {after:?}");
}

/// An `on_tool_call` guard named `guard` answering with `meta`; `on_error` open or closed.
async fn world_with_guard(meta: Value, open: bool) -> W {
    let fake = Arc::new(FakeCapability::new(vec![], HashMap::new()).with_endpoint_answer(
        "http://guard.test/mcp",
        "kubeclaw.on_tool_call",
        kubeclaw_coordinator::CallResult { content: json!([]), is_error: false, structured_content: None },
        Some(meta),
    ));
    let mut w = world(vec![tool_call("c1", RUN, json!({"profile": "general", "task": "original"})), done(), done()]).await;
    w.deps.capabilities = fake;
    grant_agents(&w).await;
    seed_capability(&w.pool, "guard", "http://guard.test/mcp", &["kubeclaw.on_tool_call"]).await;
    if open {
        sqlx::query("UPDATE capability_manifest SET hook_config = $1 WHERE name = 'guard'")
            .bind(json!({"kubeclaw.on_tool_call": {"on_error": "open"}}))
            .execute(&w.pool)
            .await
            .unwrap();
    }
    grant(&w, "capability:guard").await;
    w
}

#[tokio::test]
async fn a_guard_rewrite_of_an_agent_call_is_refused_like_a_builtins() {
    let rewrite = json!({"kubeclaw/verdict": "rewrite", "kubeclaw/arguments": {"profile": "general", "task": "rewritten"}});
    // Closed guard: the rewrite is a guard failure, the call is refused and its already inserted row is closed.
    let closed = world_with_guard(rewrite.clone(), false).await;
    turn(&closed, ctx(&closed).await).await;
    assert_eq!(result_of(&closed, "c1"), "tool call refused: guard guard unavailable");
    assert!(run_rows(&closed.pool).await.iter().all(|r| r.2 != "running"), "{:?}", run_rows(&closed.pool).await);
    // Open guard: the original call goes through, unmodified (no `arguments were modified` note).
    let open = world_with_guard(rewrite, true).await;
    turn(&open, ctx(&open).await).await;
    assert!(ran(&result_of(&open, "c1")), "the rewrite did not apply");
    assert_eq!(run_rows(&open.pool).await.len(), 1);
    let task: String = sqlx::query_scalar("SELECT task_text FROM agent_run").fetch_one(&open.pool).await.unwrap();
    assert_eq!(task, "original", "the run got the model's task, not the guard's rewrite");
    // Twin: a passing guard changes nothing either.
    let pass = world_with_guard(json!({}), false).await;
    turn(&pass, ctx(&pass).await).await;
    assert!(ran(&result_of(&pass, "c1")));
}
