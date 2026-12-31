//! Drift guard for O3 (docs/specs/2026-12-06-v2-api-consistency.md): the `invoke` resources the approval gate records on an approval
//! (`turn::required::required_resources`) must be exactly the ones the turn's real authorization path asks for that call.
//!
//! A RECORDING policy engine wraps the real one. For every call kind the world is run twice: once with a model that makes an unknown
//! call (the baseline: the listing, twice, and anything else the turn asks) and once with the call, approved through the registry. The
//! resources the second run asked more often than the baseline must equal the recorded list.
//!
//! Driven for real (gate + dispatch): a registry tool with credentials and volume classes, a capability tool with user credentials, a
//! sandbox with the network on and off and with volumes, and `run_agent` and `start_agent` with and without attachments, gated by a guard
//! hook that asks (an agent source is never gated by itself), so the start goes through the real gate. A builtin never reaches the gate without a guard asking, so it is covered by the
//! unit test in `turn/required.rs` (its list is the one tool resource).

mod common;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use common::{
    done, grant_both, insert_channel, insert_user, rich_deps, task_world, tool, turn_ctx,
};
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::turn::approval::{Decision, Surface};
use kubeclaw_coordinator::turn::control::{ManagedVolumes, TurnControl};
use kubeclaw_coordinator::turn::required::required_resources;
use kubeclaw_coordinator::turn::sandbox::SANDBOX_EXEC_TOOL;
use kubeclaw_coordinator::turn::tools::{AgentToolMode, ToolSource};
use kubeclaw_coordinator::{
    run_turn, CallResult, FakeCapability, OutboundSink, RouteOutcome, TurnDeps,
};
use kubeclaw_policy::{
    AuthzRequest, Decision as Verdict, PermissionSet, PolicyEngine, SqlPolicyEngine, Verb,
};
use kubeclaw_store::approval_request::{Check, Decider, LiveOutcome};
use kubeclaw_store::sandbox::SandboxManifest;
use kubeclaw_store::volume::{self as vol, VolumeClass, VolumeDecl};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;

const CHAN: &str = "chan-1";
const HANG: Duration = Duration::from_secs(30);
const IMAGE: &str =
    "registry.example/box@sha256:0000000000000000000000000000000000000000000000000000000000000000";

/// The real engine, remembering every `invoke` resource it was asked about.
struct Recording {
    inner: SqlPolicyEngine,
    asked: Mutex<Vec<String>>,
}

#[async_trait]
impl PolicyEngine for Recording {
    async fn authorize(&self, req: &AuthzRequest) -> anyhow::Result<Verdict> {
        if req.verb == Verb::Invoke {
            self.asked.lock().unwrap().push(req.resource.0.clone());
        }
        self.inner.authorize(req).await
    }
    async fn effective_grants(&self, p: PrincipalId) -> anyhow::Result<PermissionSet> {
        self.inner.effective_grants(p).await
    }
}

/// How many times each resource was asked.
type Asked = BTreeMap<String, usize>;

impl Recording {
    fn take(&self) -> Asked {
        let mut m = Asked::new();
        for r in std::mem::take(&mut *self.asked.lock().unwrap()) {
            *m.entry(r).or_default() += 1;
        }
        m
    }
}

/// The resources asked more often in `call` than in `baseline`: what the call itself authorized (the listing of the second model round
/// is the same in both runs, which is why the baseline makes an unknown call too).
fn beyond(baseline: &Asked, call: &Asked) -> BTreeSet<String> {
    call.iter()
        .filter(|(r, n)| **n > baseline.get(*r).copied().unwrap_or(0))
        .map(|(r, _)| r.clone())
        .collect()
}

struct Sink;

#[async_trait]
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
        _text: &str,
        _e: Option<String>,
        _r: kubeclaw_coordinator::turn::OutboundRich,
    ) -> anyhow::Result<RouteOutcome> {
        Ok(RouteOutcome::Delivered)
    }
    async fn send_ephemeral_reply(
        &self,
        _running: &str,
        _fresh: &str,
        _conv: &str,
        _text: &str,
    ) -> RouteOutcome {
        RouteOutcome::Delivered
    }
}

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    alice: PrincipalId,
    rec: Arc<Recording>,
    deps: Arc<TurnDeps>,
}

fn call_turn(name: &str, args: Value) -> Vec<StreamEvent> {
    vec![
        StreamEvent::ToolCall {
            id: "c1".into(),
            name: name.into(),
            arguments: args,
        },
        StreamEvent::End {
            stop_reason: "tool_use".into(),
        },
    ]
}

/// One scripted model for the baseline run (`done`) and one for the call run (the call, then `done`, and a spare answer for a subagent).
async fn world(
    setup: impl AsyncFnOnce(&PgPool, PrincipalId),
    call: Option<(&str, Value)>,
    run_replies: usize,
) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    setup(&pool, alice).await;
    let mut script = vec![call_turn("nop", json!({})), done()];
    if let Some((name, args)) = call {
        script.push(call_turn(name, args));
        script.extend((0..run_replies).map(|_| done()));
        script.push(done());
    }
    let llm = Arc::new(FakeLlm::scripted(script));
    let mut canned = HashMap::new();
    for t in ["reg", "sandbox-box"] {
        canned.insert(
            t.to_string(),
            JobResult::Ok(json!({"content": [{"type": "text", "text": "ok"}], "isError": false})),
        );
    }
    let cap = FakeCapability::new(
        vec![tool("lookup")],
        HashMap::from([(
            "lookup".to_string(),
            CallResult {
                content: json!([{"type": "text", "text": "ok"}]),
                is_error: false,
                structured_content: None,
            },
        )]),
    );
    let rec = Arc::new(Recording {
        inner: SqlPolicyEngine::new(pool.clone()),
        asked: Mutex::new(vec![]),
    });
    let mut d = rich_deps(pool.clone(), llm, Arc::new(cap), Arc::new(Sink));
    d.jobs = Arc::new(FakeJobRunner::new(canned));
    d.policy = rec.clone();
    d.turn_control = Arc::new(
        TurnControl::default()
            .with_sandbox_exec(true)
            .with_approval_timeout(Duration::from_secs(60))
            .with_volumes(ManagedVolumes {
                enabled: true,
                caps: kubeclaw_store::volume::Caps {
                    per_principal: 10,
                    principal_mib: 1_000_000,
                    total: 100,
                },
            }),
    );
    W {
        pool,
        _g: g,
        alice,
        rec,
        deps: Arc::new(d),
    }
}

async fn put_class(pool: &PgPool, name: &str) {
    let c = VolumeClass {
        name: name.into(),
        scope: "principal".into(),
        size_mib: Some(128),
        storage_class: None,
        idle_days: Some(30),
        claim: None,
        description: String::new(),
        retain_seconds: 0,
    };
    vol::put_class(pool, &c).await.unwrap();
}

async fn grant(pool: &PgPool, p: PrincipalId, resources: &[&str]) {
    for r in resources {
        grant_both(pool, &p, CHAN, r).await;
    }
}

async fn run_conv(w: &W, conv: &str) -> tokio::task::JoinHandle<anyhow::Result<RouteOutcome>> {
    let ctx = turn_ctx(&w.pool, w.alice, CHAN, conv).await;
    let deps = w.deps.clone();
    tokio::spawn(async move { run_turn(&deps, ctx, Some("go".into()), Vec::new()).await })
}

async fn finish(h: tokio::task::JoinHandle<anyhow::Result<RouteOutcome>>) {
    tokio::time::timeout(HANG, h)
        .await
        .expect("turn hung")
        .unwrap()
        .expect("run_turn");
}

/// The baseline run, then the call run approved through the registry. Returns `(baseline, asked beyond it, recorded list)`.
async fn gated(w: &W) -> (Asked, Asked, BTreeSet<String>) {
    finish(run_conv(w, "c0").await).await;
    let baseline = w.rec.take();
    let h = run_conv(w, "c1").await;
    let approvals = w.deps.turn_control.approvals();
    let view = tokio::time::timeout(HANG, async {
        loop {
            if let Some(v) = approvals.pending_all().first() {
                return v.clone();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the call was never gated");
    let recorded = approvals
        .required_of(view.id)
        .expect("the gate recorded no resources");
    let decided = common::decide_row(
        &w.deps,
        view.id,
        Decider::Owner(w.alice.0),
        Check::Api {
            principal: w.alice.0,
        },
        &view.arguments_sha256,
        Decision::Approve,
        Surface::Api,
    )
    .await;
    assert!(matches!(decided, LiveOutcome::Decided(_)), "{decided:?}");
    finish(h).await;
    (baseline, w.rec.take(), recorded.into_iter().collect())
}

/// What the call asked beyond the baseline equals what the gate recorded.
fn assert_same(
    kind: &str,
    primary: &str,
    baseline: &Asked,
    asked: &Asked,
    recorded: &BTreeSet<String>,
) {
    let call = beyond(baseline, asked);
    assert!(
        call.contains(primary),
        "{kind}: the primary resource {primary} was not asked by the call: {asked:?}"
    );
    assert_eq!(&call, recorded, "{kind}: the recorded list drifted from the authorizations the call made (asked {asked:?}, baseline {baseline:?})");
}

#[tokio::test]
async fn a_registry_tool_records_what_its_dispatch_authorizes() {
    let w = world(
        async |pool, alice| {
            put_class(pool, "vc_b").await;
            put_class(pool, "vc_a").await;
            sqlx::query(
                "INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace, volumes, requires_approval) \
                 VALUES ('reg', $1, 'd', '{}'::jsonb, '{smtp,api,smtp}', '{}'::jsonb, 30, false, $2, true)",
            )
            .bind(format!("registry.example/reg@sha256:{}", "0".repeat(64)))
            .bind(json!([{"class": "vc_b", "path": "/b"}, {"class": "vc_a", "path": "/a"}, {"class": "vc_b", "path": "/b2"}]))
            .execute(pool)
            .await
            .unwrap();
            grant(pool, alice, &["tool:reg", "credential:smtp", "credential:api", "volume:vc_a", "volume:vc_b"]).await;
        },
        Some(("reg", json!({}))),
        0,
    )
    .await;
    let (baseline, asked, recorded) = gated(&w).await;
    assert_eq!(recorded.len(), 5, "{recorded:?}");
    assert_same("registry tool", "tool:reg", &baseline, &asked, &recorded);
}

#[tokio::test]
async fn a_capability_tool_records_what_its_dispatch_authorizes() {
    let w = world(
        async |pool, alice| {
            common::seed_capability(pool, "mail", "http://mail.test/mcp", &[]).await;
            sqlx::query("UPDATE capability_manifest SET approval_tools = '[\"lookup\"]'::jsonb, user_credentials = '{github,jira,github}' WHERE name = 'mail'")
                .execute(pool)
                .await
                .unwrap();
            grant(pool, alice, &["capability:mail", "credential:github", "credential:jira"]).await;
        },
        Some(("mail__lookup", json!({}))),
        0,
    )
    .await;
    let (baseline, asked, recorded) = gated(&w).await;
    assert_same(
        "capability tool",
        "capability:mail/lookup",
        &baseline,
        &asked,
        &recorded,
    );
    assert!(
        recorded.contains("credential:github") && recorded.contains("credential:jira"),
        "{recorded:?}"
    );
}

async fn sandbox_world(network: &str, credentials: &[&str], classes: &[&str]) -> W {
    let (network, credentials, classes) = (
        network.to_string(),
        credentials
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>(),
        classes.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
    );
    world(
        async |pool, alice| {
            for c in &classes {
                put_class(pool, c).await;
            }
            let volumes: Vec<VolumeDecl> = classes.iter().map(|c| VolumeDecl { class: c.clone(), path: format!("/v/{c}"), read_only: None }).collect();
            kubeclaw_store::sandbox::put(
                pool,
                &SandboxManifest {
                    name: "box".into(),
                    image: IMAGE.into(),
                    description: "the box sandbox".into(),
                    commands: json!({"mode": "allowlist", "allow": ["/bin/echo"]}),
                    network: network.clone(),
                    credentials: credentials.clone(),
                    runtime_class: None,
                    limits: json!({"timeout_seconds": 60, "cpu": "1", "memory": "512Mi", "output_max_bytes": 262_144, "work_mib": 256}),
                    approval: "always".into(),
                    warm: None,
                    run_as: None,
                    volumes,
                    export: true,
                },
            )
            .await
            .unwrap();
            let mut res = vec!["sandbox:box".to_string()];
            res.extend(credentials.iter().map(|c| format!("credential:{c}")));
            res.extend(classes.iter().map(|c| format!("volume:{c}")));
            for r in res {
                grant_both(pool, &alice, CHAN, &r).await;
            }
        },
        Some((SANDBOX_EXEC_TOOL, json!({"sandbox": "box", "argv": ["/bin/echo", "hi"]}))),
        0,
    )
    .await
}

#[tokio::test]
async fn a_sandbox_with_the_network_off_records_its_volumes_and_no_credentials() {
    let w = sandbox_world("none", &[], &["vs_b", "vs_a"]).await;
    let (baseline, asked, recorded) = gated(&w).await;
    assert_eq!(
        recorded,
        ["sandbox:box", "volume:vs_a", "volume:vs_b"]
            .map(String::from)
            .into_iter()
            .collect()
    );
    assert_same(
        "sandbox, network none",
        "sandbox:box",
        &baseline,
        &asked,
        &recorded,
    );
}

#[tokio::test]
async fn a_sandbox_with_the_network_on_records_its_credentials_and_volumes() {
    let w = sandbox_world("broker", &["smtp", "api"], &["vs_c"]).await;
    let (baseline, asked, recorded) = gated(&w).await;
    assert_eq!(
        recorded,
        [
            "sandbox:box",
            "credential:api",
            "credential:smtp",
            "volume:vs_c"
        ]
        .map(String::from)
        .into_iter()
        .collect()
    );
    assert_same(
        "sandbox, network on",
        "sandbox:box",
        &baseline,
        &asked,
        &recorded,
    );
}

const GUARD_URL: &str = "http://guard.test/mcp";
const CALL_HOOK: &str = "kubeclaw.on_tool_call";
/// The tool_use id of the agent start; the guard asks for this one only (the baseline's unknown call has another id).
const START_ID: &str = "g1";

/// An agent start reaches the approval gate only when a guard hook `ask`s for it (`gated` is false for an agent source, the profile
/// authorization being its own gate). This world has such a guard, so the start goes through the REAL gate and dispatch: the gate's
/// recorded list, the pure function over the same source, and the authorizations the start asked are three views of one list.
async fn agent_world(tool_name: &str, with_attachment: bool) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    common::seed_capability(&pool, "guard", GUARD_URL, &[CALL_HOOK]).await;
    for r in [
        "tool:kubeclaw/start_agent",
        "tool:kubeclaw/run_agent",
        "tool:kubeclaw/read_attachment",
        "agent:general",
        "capability:guard",
    ] {
        grant_both(&pool, &t.principal, CHAN, r).await;
    }
    if with_attachment {
        let sha = "a".repeat(64);
        kubeclaw_store::attachment::insert_blob(&pool, CHAN, &sha, "text/plain", 2, b"hi")
            .await
            .unwrap();
        let blocks = json!([{"type": "kubeclaw_attachment", "sha256": sha, "mime": "text/plain", "size": 2, "name": "a.txt"}]);
        let conv = kubeclaw_store::conversation::load_or_create_conversation(&pool, CHAN, "c1")
            .await
            .unwrap();
        kubeclaw_store::conversation::append_user_message_with_attachments(
            &pool,
            conv,
            &blocks,
            CHAN,
            &[sha],
            None,
        )
        .await
        .unwrap();
    }
    let args = if with_attachment {
        json!({"profile": "general", "task": "go", "attachments": [format!("att_{}", "a".repeat(12))]})
    } else {
        json!({"profile": "general", "task": "go"})
    };
    let mut start = call_turn(tool_name, args);
    if let StreamEvent::ToolCall { id, .. } = &mut start[0] {
        *id = START_ID.into();
    }
    let llm = Arc::new(FakeLlm::scripted(vec![
        call_turn("nop", json!({})),
        done(),
        start,
        done(),
        done(),
        done(),
    ]));
    let rec = Arc::new(Recording {
        inner: SqlPolicyEngine::new(pool.clone()),
        asked: Mutex::new(vec![]),
    });
    let cap = FakeCapability::new(vec![], HashMap::<String, CallResult>::new())
        .with_endpoint_answer(
            GUARD_URL,
            CALL_HOOK,
            CallResult {
                content: json!([]),
                is_error: false,
                structured_content: None,
            },
            Some(json!({"kubeclaw/verdict": "ask"})),
        )
        .with_verdict_only_for(&[START_ID]);
    let mut d = rich_deps(pool.clone(), llm, Arc::new(cap), Arc::new(Sink));
    d.jobs = Arc::new(FakeJobRunner::new(HashMap::new()));
    d.background = Arc::new(kubeclaw_coordinator::task::background::BackgroundJobs::new(
        Default::default(),
    ));
    d.turn_control = Arc::new(TurnControl::new(Duration::from_secs(60)));
    d.policy = rec.clone();
    W {
        pool,
        _g: g,
        alice: t.principal,
        rec,
        deps: Arc::new(d),
    }
}

/// What the start asked beyond the baseline, minus the subagent's own tool listing (`tool:<name>` of every tool the profile may use) and
/// the guard's own scope grant (`capability:guard`: it decides whether the guard applies to the owner, so it only restricts the call
/// and is deliberately not part of the list, `turn/required.rs`). Everything else counts: an extra credential, volume, sandbox, agent or
/// capability-tool ask would be seen.
fn start_asked(baseline: &Asked, asked: &Asked, tool_name: &str) -> BTreeSet<String> {
    let own = [
        format!("tool:{tool_name}"),
        "tool:kubeclaw/read_attachment".to_string(),
    ];
    beyond(baseline, asked)
        .into_iter()
        .filter(|r| (!r.starts_with("tool:") || own.contains(r)) && r != "capability:guard")
        .collect()
}

async fn agent_kind(tool_name: &str, mode: AgentToolMode, with_attachment: bool) {
    let w = agent_world(tool_name, with_attachment).await;
    let (baseline, asked, recorded) = gated(&w).await;
    let pure: BTreeSet<String> = required_resources(
        &ToolSource::Agent { mode },
        tool_name,
        Some("general"),
        with_attachment,
    )
    .unwrap()
    .into_iter()
    .collect();
    let ctx = format!("{tool_name} attachments={with_attachment}: asked {asked:?}");
    assert_eq!(
        recorded, pure,
        "the gate's list is not the pure function: {ctx}"
    );
    assert_eq!(
        start_asked(&baseline, &asked, tool_name),
        recorded,
        "the recorded list drifted from the start's authorizations: {ctx}"
    );
}

#[tokio::test]
async fn a_run_agent_start_records_its_profile_and_without_attachments_no_read_grant() {
    agent_kind("kubeclaw/run_agent", AgentToolMode::Foreground, false).await;
}

#[tokio::test]
async fn a_run_agent_start_with_attachments_records_the_read_attachment_grant() {
    agent_kind("kubeclaw/run_agent", AgentToolMode::Foreground, true).await;
}

#[tokio::test]
async fn a_start_agent_start_records_its_profile_and_without_attachments_no_read_grant() {
    agent_kind("kubeclaw/start_agent", AgentToolMode::Background, false).await;
}

#[tokio::test]
async fn a_start_agent_start_with_attachments_records_the_read_attachment_grant() {
    agent_kind("kubeclaw/start_agent", AgentToolMode::Background, true).await;
}
